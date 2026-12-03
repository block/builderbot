//! Full-featured ACP driver for session management and streaming.
//!
//! This module provides the complete ACP integration including:
//! - Session initialization and resumption
//! - Streaming text and tool calls
//! - Permission handling
//! - Remote workspace support via Blox
//! - Cancellation support

use std::cell::{Cell, RefCell};
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use agent_client_protocol::{
    schema::{
        v1::{
            AgentCapabilities, AgentNotification, AuthMethod, AuthenticateRequest,
            CancelNotification, ClientCapabilities, ContentBlock as AcpContentBlock, ContentChunk,
            ErrorCode, ExtNotification, ImageContent, Implementation, InitializeRequest,
            InitializeResponse, LoadSessionRequest, McpCapabilities, McpServer, Meta,
            NewSessionRequest, PermissionOption as SchemaPermissionOption, PermissionOptionId,
            PermissionOptionKind as SchemaPermissionOptionKind, PromptRequest, PromptResponse,
            RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
            SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption,
            SessionConfigOptionCategory, SessionConfigSelectOptions, SessionInfoUpdate,
            SessionModeId, SessionModeState, SessionNotification, SessionUpdate,
            SetSessionConfigOptionRequest, SetSessionModeRequest, StopReason, TextContent,
            ToolCallContent,
        },
        ProtocolVersion,
    },
    Agent, ByteStreams, Client, ConnectionTo, JsonRpcMessage, JsonRpcRequest, UntypedMessage,
};
use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
use nix::sys::signal::{self, Signal};
#[cfg(unix)]
use nix::unistd::Pid;

use crate::agent_reaper::AgentGroup;
use crate::types::blox_acp_command;

mod attach;
mod blox_process;
mod catch_up;
mod connection_io;
mod recorded_turn;
mod remote_liveness;
mod remote_process;
mod remote_routing;
mod response_completion;
pub(crate) mod sched_state;
mod setup_gate;
mod setup_timing;
mod transport_loss;

pub use attach::{AttachOutcome, AttachedSession, CancelOutcome, TurnResult};
pub(crate) use blox_process::BloxProcess;
#[cfg(test)]
pub(crate) use blox_process::RemoteProcessProbe;
pub use blox_process::{RemoteProcess, RemoteProcessStatus};
pub use catch_up::LatestPrompt;
use connection_io::{normalized_stdout, observe_agent_process, spawn_stderr_reader, staged_client};
pub use recorded_turn::{recording_shows_held_work, RecordedTurn};

use transport_loss::{
    formatted_error_is_transport_closed, kill_without_interrupt, ProxyStop, TransportMonitor,
    TransportSignal, TRANSPORT_LOSS_REPLY_GRACE,
};
pub use transport_loss::{
    is_transport_loss_error, DetachHandle, TransportLoss, TransportLossPhase,
};

use remote_routing::RemoteLoss;
pub use setup_gate::SetupGate;
use setup_gate::SetupSlot;
use setup_timing::{timed, SetupStep, SetupTimeline};

static PERMISSION_REQUEST_COUNTER: AtomicU64 = AtomicU64::new(1);

// =============================================================================
// Public traits and types
// =============================================================================

/// Protocol-agnostic message writer — streams agent output.
///
/// This trait allows different storage backends (database, in-memory, etc.)
/// to receive streaming agent output without coupling to the ACP protocol.
///
/// A call returning means the write is recorded, not that it is stored: a
/// writer may store in the background, and a reader that needs what was
/// recorded waits with [`wait_until_stored`](Self::wait_until_stored) first.
/// The connection waits once, as it ends, and not before it answers a
/// [`TurnControlHandle`] request: a caller told there that its message was
/// delivered waits on its own store before it reads the message's row.
#[async_trait]
pub trait MessageWriter: Send + Sync {
    /// Append a text chunk to the current assistant message.
    async fn append_text(&self, text: &str);

    /// Flush all buffered text and close the current message block.
    async fn finalize(&self);

    /// Wait until everything recorded so far has been stored, for a writer
    /// that stores in the background. Called as a connection ends, after the
    /// last [`finalize`](Self::finalize), so whoever sees the connection end
    /// can read the whole transcript. The default has nothing to wait for.
    async fn wait_until_stored(&self) {}

    /// Whether the caller's current response is a finished artifact that should
    /// release a background hold. Called only at a successful response boundary;
    /// implementations must flush buffered output before inspecting it and must
    /// not match historical responses. This does not cancel the session.
    async fn should_finish_after_response(&self) -> bool {
        false
    }

    /// Persist a user message the connection delivered itself: one that
    /// reached the agent mid-session through a [`TurnControlHandle`] (steered
    /// into the live turn, or sent as the prompt that follows an interrupt)
    /// rather than through a caller that wrote its own row before calling
    /// [`SessionConnection::prompt`].
    ///
    /// Called on the connection task right after the open assistant message
    /// is finalized and before anything the agent says in reply can be
    /// appended, so the transcript reads assistant → user → assistant.
    /// `attachment_ids` are the caller's own ids for the attachments behind
    /// `images` (opaque here: this crate sends bytes, not ids), handed back
    /// so the row can reference the stored attachments. The default records
    /// nothing.
    async fn record_user_message(
        &self,
        _text: &str,
        _images: &[PromptImage],
        _attachment_ids: &[String],
    ) {
    }

    /// The text of a prompt as the agent is about to receive it: the
    /// request's text blocks in order, which are the prompt followed by what
    /// the connection adds for attachments (a label ahead of each labelled
    /// image, or one notice for images an agent without image support does
    /// not get). Called on the connection task just before `session/prompt`
    /// is sent, for every prompt turn of the connection: the caller's, and
    /// the one that follows an interrupt.
    ///
    /// For a writer that weighs what the agent says against what it was sent
    /// (a session title that only repeats its input, say): which blocks go
    /// out depends on the agent's capabilities, so only the connection knows
    /// them. A message steered into a live turn is not reported. The default
    /// ignores it.
    async fn on_prompt_sent(&self, _text_blocks: &[&str]) {}

    /// Record a tool call with its ID, title, and optional raw input parameters.
    async fn record_tool_call(
        &self,
        tool_call_id: &str,
        title: &str,
        raw_input: Option<&serde_json::Value>,
    );

    /// Reopen the assistant message the latest tool call(s) interrupted, so
    /// the next [`MessageWriter::append_text`] extends it rather than starting
    /// a new block.
    ///
    /// Called just before appending a chunk that carries the same ACP message
    /// id as the text streamed before the tool call: the call landed
    /// mid-message (a background subagent's, typically) rather than ending it.
    /// Writers that close the message at every tool call can ignore this.
    async fn resume_interrupted_text(&self) {}

    /// Update a previously recorded tool call's title and/or raw input.
    ///
    /// When `title` is `None`, the implementation should preserve the
    /// existing title while updating only `raw_input`.
    async fn update_tool_call_title(
        &self,
        tool_call_id: &str,
        title: Option<&str>,
        raw_input: Option<&serde_json::Value>,
    );

    /// Record the result/output of a tool call.
    async fn record_tool_result(&self, tool_call_id: &str, content: &str);

    /// Called when session info is updated (title, timestamps, etc.).
    ///
    /// Delivered via `SessionUpdate::SessionInfoUpdate` notifications during a
    /// session, or extracted from setup responses.
    async fn on_session_info_update(&self, _info: &SessionInfoUpdate) {}

    /// Called when mode state is received from session setup responses.
    ///
    /// `SessionModeState` is delivered in `NewSessionResponse` and
    /// `LoadSessionResponse`. Mid-session mode/model changes are surfaced through
    /// `on_config_option_update` via `ConfigOptionUpdate` with category `Model`.
    async fn on_model_state_update(&self, _state: &SessionModeState) {}

    /// Called when session configuration options change.
    async fn on_config_option_update(&self, _options: &[SessionConfigOption]) {}

    /// Announce that a stored selection was applied as a different value
    /// because the agent no longer offers the pinned one — a model generation
    /// renamed underneath the pin, say. Implementations that surface a
    /// transcript put `notice` in it verbatim.
    ///
    /// Defaulted to a no-op: one-shot callers parse the writer's buffer as
    /// JSON, so they must not receive prose they did not ask for.
    async fn on_config_option_fallback(&self, _notice: &str) {}

    /// Called after ACP initialization has negotiated agent capabilities.
    async fn on_initialize(&self, _metadata: &AcpInitializeMetadata) {}

    /// Attach rich ACP tool-call metadata to an existing tool-call row.
    async fn record_tool_call_metadata(&self, _metadata: AcpToolCallMetadata) {}

    /// Persist an ACP event that does not map cleanly to a visible transcript row.
    async fn record_acp_event_metadata(&self, _metadata: AcpEventMetadata) {}

    /// Ask the client UI to resolve an ACP permission request.
    ///
    /// Implementations that cannot prompt should automatically approve the
    /// request unless the prompt turn has been cancelled.
    async fn request_permission(
        &self,
        request: AcpPermissionRequest,
        cancel_token: CancellationToken,
    ) -> AcpPermissionDecision {
        if cancel_token.is_cancelled() {
            AcpPermissionDecision::Cancelled
        } else {
            autoapprove_permission_decision(&request)
        }
    }
}

fn permission_option_is_approval(option: &AcpPermissionOption) -> bool {
    match option.kind.approval_status() {
        Some(is_approval) => is_approval,
        None => legacy_permission_option_is_approval(option),
    }
}

fn legacy_permission_option_is_approval(option: &AcpPermissionOption) -> bool {
    let option_id = option.option_id.to_ascii_lowercase();
    let name = option.name.to_ascii_lowercase();

    option_id.starts_with("allow")
        || option_id.starts_with("approve")
        || name.contains("allow")
        || name.contains("approve")
}

/// The safe answer to a permission request this client cannot correlate to
/// state it knows, or one it must resolve without asking: the request's
/// rejection option, or `Cancelled` when it offers none.
///
/// Never blocks and never approves — an id we can't account for
/// ([claude-agent-acp#851]) must not be able to authorize a tool call.
///
/// [claude-agent-acp#851]: https://github.com/agentclientprotocol/claude-agent-acp/issues/851
fn defensive_permission_decision(request: &AcpPermissionRequest) -> AcpPermissionDecision {
    request
        .options
        .iter()
        .find(|option| {
            matches!(
                option.kind,
                AcpPermissionOptionKind::RejectOnce | AcpPermissionOptionKind::RejectAlways
            )
        })
        .map(|option| AcpPermissionDecision::Selected {
            option_id: option.option_id.clone(),
        })
        .unwrap_or(AcpPermissionDecision::Cancelled)
}

/// How long an out-of-turn permission request waits for its own `tool_call`
/// update to land before the missing announcement is treated as the #851
/// desync. The two frames are sent back-to-back by the agent, so this only
/// has to cover dispatch reordering — not human latency.
const PERMISSION_ANNOUNCEMENT_GRACE: Duration = Duration::from_millis(500);

pub fn autoapprove_permission_decision(request: &AcpPermissionRequest) -> AcpPermissionDecision {
    request
        .options
        .iter()
        .find(|option| permission_option_is_approval(option))
        .or_else(|| request.options.first())
        .map(|option| AcpPermissionDecision::Selected {
            option_id: option.option_id.clone(),
        })
        .unwrap_or(AcpPermissionDecision::Selected {
            option_id: "approve".to_string(),
        })
}

#[derive(Debug, Clone, Default)]
pub struct AcpInitializeMetadata {
    pub protocol_version: String,
    pub agent_capabilities: Option<serde_json::Value>,
    pub auth_methods: Option<serde_json::Value>,
    pub agent_info: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Default)]
pub struct AcpToolCallMetadata {
    pub event_kind: Option<String>,
    pub message_id: Option<String>,
    pub tool_call_id: Option<String>,
    pub tool_kind: Option<String>,
    pub tool_status: Option<String>,
    pub raw_input: Option<serde_json::Value>,
    pub raw_output: Option<serde_json::Value>,
    pub content: Option<serde_json::Value>,
    pub locations: Option<serde_json::Value>,
    /// Attribution for records that did not come from a live user turn — see
    /// [`background_continuation_origin`]. `None` is a live turn.
    pub origin: Option<String>,
}

impl AcpToolCallMetadata {
    fn has_update_fields(&self) -> bool {
        self.tool_kind.is_some()
            || self.tool_status.is_some()
            || self.raw_input.is_some()
            || self.raw_output.is_some()
            || self.content.is_some()
            || self.locations.is_some()
    }
}

#[derive(Debug, Clone, Default)]
pub struct AcpEventMetadata {
    pub event_kind: Option<String>,
    pub message_id: Option<String>,
    pub content: Option<serde_json::Value>,
    pub usage: Option<serde_json::Value>,
    /// Attribution for records that did not come from a live user turn — see
    /// [`background_continuation_origin`]. `None` is a live turn.
    pub origin: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AcpPermissionRequest {
    pub request_id: String,
    pub session_id: String,
    pub tool_call_id: String,
    pub tool_title: Option<String>,
    pub tool_kind: Option<String>,
    pub tool_status: Option<String>,
    pub raw_input: Option<serde_json::Value>,
    pub raw_output: Option<serde_json::Value>,
    pub content: Option<serde_json::Value>,
    pub locations: Option<serde_json::Value>,
    pub options: Vec<AcpPermissionOption>,
    pub raw_request: Option<serde_json::Value>,
    /// Attribution when the request arrived *outside* a live user turn — see
    /// [`background_continuation_origin`]. Clients must present such a request
    /// as a background continuation's, not the already-finished turn's. `None`
    /// is a live turn.
    pub origin: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AcpPermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: AcpPermissionOptionKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpPermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    Unknown,
}

impl AcpPermissionOptionKind {
    fn approval_status(self) -> Option<bool> {
        match self {
            Self::AllowOnce | Self::AllowAlways => Some(true),
            Self::RejectOnce | Self::RejectAlways => Some(false),
            Self::Unknown => None,
        }
    }
}

impl From<SchemaPermissionOptionKind> for AcpPermissionOptionKind {
    fn from(kind: SchemaPermissionOptionKind) -> Self {
        match kind {
            SchemaPermissionOptionKind::AllowOnce => Self::AllowOnce,
            SchemaPermissionOptionKind::AllowAlways => Self::AllowAlways,
            SchemaPermissionOptionKind::RejectOnce => Self::RejectOnce,
            SchemaPermissionOptionKind::RejectAlways => Self::RejectAlways,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpPermissionDecision {
    Selected { option_id: String },
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpSessionConfigOptionSelection {
    pub category: SessionConfigOptionCategory,
    pub config_id: String,
    pub value_id: String,
}

/// Provider-specific opt-in to authenticate with a known ACP method.
///
/// Generic ACP setup never derives this from advertised method IDs, display
/// names, or ordering. Callers may populate it only after their integration has
/// explicit knowledge that the method is safe and currently usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAuthenticationSelection {
    pub method_id: String,
}

impl AcpAuthenticationSelection {
    pub fn new(method_id: impl Into<String>) -> Self {
        Self {
            method_id: method_id.into(),
        }
    }
}

/// What kind of credential an advertised ACP auth method needs, which is what
/// decides whether this client can act on it at all.
///
/// Deliberately not `Serialize`: nothing is threaded to the session layer yet,
/// and a derive would advertise a wire shape no consumer has agreed to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpAuthenticationMethodCategory {
    AgentManaged,
    Terminal,
    Unsupported,
}

impl AcpAuthenticationMethodCategory {
    fn label(self) -> &'static str {
        match self {
            Self::AgentManaged => "agent-managed",
            Self::Terminal => "terminal",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAuthenticationMethod {
    pub id: String,
    pub display_name: String,
    pub description: Option<String>,
    pub category: AcpAuthenticationMethodCategory,
    pub can_handle: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpAuthenticationRequired {
    pub methods: Vec<AcpAuthenticationMethod>,
    pub attempted_method_id: Option<String>,
    /// What the agent itself said on its `-32000`, beyond the stock text; see
    /// [`Self::with_agent_detail`].
    pub agent_detail: Option<String>,
}

impl AcpAuthenticationRequired {
    fn from_auth_methods(auth_methods: &[AuthMethod]) -> Self {
        Self {
            methods: auth_methods.iter().map(auth_method_details).collect(),
            attempted_method_id: None,
            agent_detail: None,
        }
    }

    fn after_authentication_attempt(mut self, method_id: impl Into<String>) -> Self {
        self.attempted_method_id = Some(method_id.into());
        self
    }

    /// Keep whatever the agent added to the `-32000` that made this error final.
    ///
    /// Most bridges send the schema's bare `auth_required` — stock "Authentication
    /// required" and no data — and for those [`Self::describe`] is unchanged. pi-acp
    /// answers `session/new` with "Configure an API key or log in with an OAuth
    /// provider.", which names the remedy, so a `message` or string `data` that says
    /// more than the stock text is appended to the sentence the user reads.
    /// Replaces any earlier detail: after an authenticate-and-retry the error that
    /// matters is the second one.
    fn with_agent_detail(mut self, error: &agent_client_protocol::Error) -> Self {
        self.agent_detail = agent_auth_required_detail(error);
        self
    }

    /// The sentence the user reads. This string lands in `session.errorMessage`
    /// and is rendered verbatim in Staged's session alert, so the method
    /// inventory behind the decision is not part of it. Pure: the call site
    /// that decides the error is final also calls [`Self::log_methods`], so the
    /// inventory is recorded exactly once however often this is formatted.
    ///
    /// Always opens with "ACP authentication is required", whatever the agent
    /// added: the frontend recognises the error, and offers Log in, by that word.
    fn describe(&self, operation: &str) -> String {
        let mut text = match self.attempted_method_id.as_deref() {
            Some(method_id) => format!(
                "ACP authentication is required to {operation}. Signing in with '{method_id}' did not clear it — sign this agent in again, then retry."
            ),
            None => format!(
                "ACP authentication is required to {operation}. Sign this agent in, then retry."
            ),
        };
        if let Some(detail) = &self.agent_detail {
            text.push_str(" The agent said: ");
            text.push_str(detail);
        }
        text
    }

    /// Record the full advertised-method inventory, which is the diagnostic that
    /// explains why the driver refused to pick one for the user.
    fn log_methods(&self, context: &str) {
        log::debug!(
            "ACP authentication {context}; not retrying automatically without an explicit supported authentication method. Advertised methods: {}",
            self.method_inventory()
        );
    }

    fn method_inventory(&self) -> String {
        if self.methods.is_empty() {
            return "no advertised authentication methods".to_string();
        }
        self.methods
            .iter()
            .map(|method| {
                let support = if method.can_handle {
                    "client-supported"
                } else {
                    "unsupported by this client"
                };
                let description = method
                    .description
                    .as_deref()
                    .filter(|description| !description.trim().is_empty())
                    .map(|description| format!(", description: {description}"))
                    .unwrap_or_default();
                format!(
                    "{} (id: {}, category: {}, {support}{description})",
                    method.display_name,
                    method.id,
                    method.category.label(),
                )
            })
            .collect::<Vec<_>>()
            .join("; ")
    }
}

fn auth_method_details(method: &AuthMethod) -> AcpAuthenticationMethod {
    let category = auth_method_category(method);
    AcpAuthenticationMethod {
        id: method.id().to_string(),
        display_name: method.name().to_string(),
        description: method.description().map(str::to_string),
        category,
        can_handle: auth_method_can_be_handled(category),
    }
}

fn auth_method_category(method: &AuthMethod) -> AcpAuthenticationMethodCategory {
    match method {
        AuthMethod::Agent(_) => AcpAuthenticationMethodCategory::AgentManaged,
        AuthMethod::Terminal(_) => AcpAuthenticationMethodCategory::Terminal,
        _ => AcpAuthenticationMethodCategory::Unsupported,
    }
}

fn auth_method_can_be_handled(category: AcpAuthenticationMethodCategory) -> bool {
    match category {
        // Staged can pass an explicitly selected agent-managed method ID to
        // `authenticate`, but the generic driver still must not choose one by
        // guessing from provider-defined IDs, names, or list order.
        AcpAuthenticationMethodCategory::AgentManaged => true,
        // Terminal authentication requires a complete interactive terminal
        // flow. Until that exists, never send it through `authenticate`.
        AcpAuthenticationMethodCategory::Terminal => false,
        AcpAuthenticationMethodCategory::Unsupported => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayBoundary {
    pub role: String,
    pub content: String,
    pub acp_message_id: Option<String>,
    pub acp_tool_call_id: Option<String>,
    /// A tool call row's last ACP status (`pending`, `in_progress`,
    /// `completed`, `failed`), as the transcript holds it. An attach's
    /// catch-up reads it to tell a call that was still running at the
    /// disconnect, whose replayed updates are new, from one whose final
    /// state the transcript already holds.
    pub acp_tool_status: Option<String>,
}

impl ReplayBoundary {
    pub fn legacy(role: String, content: String) -> Self {
        Self {
            role,
            content,
            acp_message_id: None,
            acp_tool_call_id: None,
            acp_tool_status: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRunOutcome {
    Completed,
    Cancelled,
}

impl AgentRunOutcome {
    fn from_stop_reason(stop_reason: StopReason) -> Self {
        match stop_reason {
            StopReason::Cancelled => Self::Cancelled,
            StopReason::EndTurn
            | StopReason::MaxTokens
            | StopReason::MaxTurnRequests
            | StopReason::Refusal => Self::Completed,
            _ => Self::Completed,
        }
    }
}

/// Attribution stamped on every record produced while the connection is
/// holding open for background work ([`SessionLifetime::BackgroundHolding`])
/// instead of serving a live user turn.
///
/// Recorded on [`AcpEventMetadata::origin`], [`AcpToolCallMetadata::origin`]
/// and [`AcpPermissionRequest::origin`] so a continuation is never presented
/// as part of the turn that preceded it (or the one that follows it).
pub const BACKGROUND_CONTINUATION_ORIGIN: &str = "background-continuation";

/// Origin tag for a background continuation, refined with the Claude bridge's
/// own `origin.kind` when a raw `_claude/sdkMessage` frame revealed it (e.g.
/// `background-continuation:task-notification` for an autonomous cycle woken
/// by a settled background task).
///
/// The bare [`BACKGROUND_CONTINUATION_ORIGIN`] is the phase-only attribution:
/// the update arrived out-of-turn, but nothing on the wire named the cycle.
pub fn background_continuation_origin(origin_kind: Option<&str>) -> String {
    match origin_kind {
        Some(kind) => format!("{BACKGROUND_CONTINUATION_ORIGIN}:{kind}"),
        None => BACKGROUND_CONTINUATION_ORIGIN.to_string(),
    }
}

/// Longest task-name segment [`labeled_background_continuation_origin`] will
/// put in an origin tag.
///
/// The name is the agent's, not ours: for a background shell the bridge falls
/// back to the spawn's description, which is the *command* — arbitrarily long
/// and often multi-line. This value is persisted as an attribution column, so
/// it gets bounded rather than embedding a whole script in every row a
/// continuation writes.
const ORIGIN_TASK_NAME_MAX_CHARS: usize = 64;

/// Reduce a task name to a single-line, length-bounded label safe to persist
/// inside an origin tag.
///
/// Runs of whitespace — including the newlines and indentation a multi-line
/// shell command carries — collapse to single spaces, and the result is
/// truncated on a char boundary with a trailing ellipsis so a clipped label
/// reads as clipped. `None` when nothing is left: an all-whitespace name
/// labels nothing, so the tag stays at its unlabeled form.
///
/// Only whitespace is touched. A colon is not whitespace, so it survives into
/// the label and the tag around it is *not* safe to `split(':')` — see
/// [`labeled_background_continuation_origin`]. Neither are other non-printing
/// bytes: the ANSI escapes in a command reach the label intact, which is
/// harmless for storage but has to be escaped by anything that renders the
/// value raw.
fn origin_task_name_label(name: &str) -> Option<String> {
    let collapsed: String = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let mut label: String = collapsed.chars().take(ORIGIN_TASK_NAME_MAX_CHARS).collect();
    if collapsed.chars().count() > ORIGIN_TASK_NAME_MAX_CHARS {
        label.push('…');
    }
    Some(label)
}

/// [`background_continuation_origin`], additionally labeled with the name of
/// the task that woke the cycle when the connection knows it — typed
/// asyncTasks announce every spawn with a `name`, and the task most recently
/// settled during a hold is what a `task-notification` wake reports on. The
/// label only ever extends that one kind: no other cycle kind is woken by a
/// settled task, and consumers of the persisted tag match on the
/// [`BACKGROUND_CONTINUATION_ORIGIN`] prefix, so the suffix stays additive.
///
/// The name is sanitized and bounded first — see [`origin_task_name_label`].
///
/// # Reading the tag back
///
/// The three segments are separated by `:`, but the label is *not* a
/// colon-free field: a task name is the agent's, and for a background shell it
/// is the command, so `sleep 5; echo a:b` yields
/// `background-continuation:task-notification:sleep 5; echo a:b`. A consumer
/// must prefix-match on [`BACKGROUND_CONTINUATION_ORIGIN`], or limit the split
/// (`splitn(3, ':')`) to keep the label whole — `split(':')` and index is
/// wrong for exactly the names most worth reading.
///
/// The recovered label is also lossy by construction: whitespace-collapsed,
/// and clipped to [`ORIGIN_TASK_NAME_MAX_CHARS`] with a trailing `…`. It reads
/// as a human hint, not as a key to match a task by.
pub fn labeled_background_continuation_origin(
    origin_kind: Option<&str>,
    woke_task_name: Option<&str>,
) -> String {
    match (origin_kind, woke_task_name.and_then(origin_task_name_label)) {
        (Some(TASK_NOTIFICATION_ORIGIN), Some(label)) => {
            format!("{BACKGROUND_CONTINUATION_ORIGIN}:{TASK_NOTIFICATION_ORIGIN}:{label}")
        }
        _ => background_continuation_origin(origin_kind),
    }
}

/// What to do with a `session/request_permission` that arrives while the
/// connection is holding for background work — i.e. a request belonging to a
/// background continuation rather than to any live user turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutOfTurnPermissionPolicy {
    /// Present it like any other permission request, attributed to the
    /// background continuation, and wait for the client's decision.
    #[default]
    Prompt,
    /// Resolve it immediately by selecting the request's approval option,
    /// without prompting.
    AutoAllow,
    /// Resolve it immediately by selecting the request's rejection option
    /// (falling back to `Cancelled` when it offers none), without prompting.
    ///
    /// The safe setting for an unattended session: nothing can wedge waiting
    /// on a decision no one is there to make.
    AutoDeny,
}

/// The default [`BackgroundHoldConfig::hold_ceiling`]: 4 hours.
pub(crate) const DEFAULT_HOLD_CEILING: Duration = Duration::from_secs(4 * 60 * 60);

/// Configuration for the post-turn background hold.
///
/// When set on a driver (see [`AcpDriver::with_background_hold`]), a
/// [`SessionConnection`] does not tear the agent down the moment a prompt
/// resolves. It holds the connection open — so out-of-turn `session/update`s
/// from background shells keep flowing — until the live background-task set
/// drains (plus a debounce) or one of the hard stop conditions fires. `None`
/// (the default) preserves the legacy teardown-immediately behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundHoldConfig {
    /// How long any *one* background task may keep the session open past its
    /// own start — and, for a hold that never sees a task at all, how long
    /// the taskless stretch may last.
    ///
    /// Background shells can hang forever, so an unbounded wait is never
    /// safe; on expiry the session tears down flagged
    /// [`SessionSettleReason::HeldUntilCap`]. The budget is per task rather
    /// than per hold because a hold is not one task: an out-of-turn
    /// continuation chain spawns more work as it goes, and anchoring a single
    /// budget at turn end would hand a task spawned late in the chain only
    /// whatever was left of it. Each task instead starts its own clock when
    /// the hold first sees it live, and the hold runs until the last live
    /// task's clock expires — bounded overall by
    /// [`BackgroundHoldConfig::hold_ceiling`].
    ///
    /// Note that this is emphatically not "extend the cap on any activity":
    /// progress from a task that has been hung since the hold began does not
    /// re-stamp its own deadline. A task settling does re-stamp the hold's
    /// floor, though, because that terminal edge is what wakes the
    /// continuation that may spawn the next task in the chain.
    ///
    /// Defaults to 30 minutes — three times the Bash tool's own max timeout,
    /// so a blocking shell, the completion wake it triggers, and the
    /// continuation that wake runs have room to finish, while a hung one still
    /// can't hold the session open forever.
    pub hold_cap: Duration,
    /// Absolute bound on the whole post-turn hold, measured from hold entry.
    ///
    /// [`BackgroundHoldConfig::hold_cap`] alone is per task, so an agent that
    /// spawns one task just before each previous budget runs out could hold a
    /// session open indefinitely. This is the backstop that says the
    /// *session* has had enough, however much work it is still reporting; on
    /// expiry the session tears down flagged
    /// [`SessionSettleReason::HeldUntilCap`], exactly like the per-task cap.
    /// Defaults to 4 hours: long enough that no honest chain of background
    /// shells reaches it, short enough that a self-renewing one still
    /// terminates the same day.
    ///
    /// Set shorter than `hold_cap` it simply wins — the ceiling bounds
    /// everything, including the taskless stretch.
    pub hold_ceiling: Duration,
    /// Quiet window that must elapse — no notifications at all — with the
    /// task set empty before the session is declared quiescent, once a
    /// background task has been seen on the connection.
    ///
    /// This is only ever a secondary confirmation on an already-drained task
    /// set, never the sole teardown gate: a background shell can be silent
    /// for minutes, so time-since-last-update alone says nothing.
    pub debounce: Duration,
    /// The shorter quiet window used when the connection never saw a
    /// background task at all.
    ///
    /// A turn that started no background work has nothing to drain — the
    /// full [`BackgroundHoldConfig::debounce`] would be a flat tax on every
    /// such turn (terminal status, commit detection, note generation all wait
    /// on it). What remains worth absorbing is frame-ordering slop around the
    /// prompt resolving, which ~a second covers.
    pub taskless_debounce: Duration,
    /// Quiet window after which a busy idle-latch reading goes stale and
    /// stops blocking quiescence.
    ///
    /// A `Busy` reading blocks quiescence — it is the direct signal that a
    /// continuation cycle is running after the task set has emptied — but its
    /// release rides a single trailing `idle` frame: lose that frame and the
    /// latch would read busy forever, condemning every later hold on the
    /// connection to the full [`BackgroundHoldConfig::hold_cap`]. So a busy
    /// reading only blocks while the connection shows signs of life: once
    /// this much time passes with no notifications at all, the reading is
    /// stale — a live continuation streams *something* (message chunks, tool
    /// calls, state transitions) well within this window — and quiescence
    /// proceeds on the ordinary debounce terms. Never shortens the active
    /// debounce (the longer of the two windows applies), and the cap still
    /// bounds everything.
    pub idle_latch_staleness: Duration,
    /// How permission requests that arrive during the hold are resolved.
    ///
    /// Only reachable with a hold configured: without one the agent is gone
    /// before it could ask anything out-of-turn.
    pub out_of_turn_permissions: OutOfTurnPermissionPolicy,
}

impl Default for BackgroundHoldConfig {
    fn default() -> Self {
        Self {
            hold_cap: Duration::from_secs(1800),
            hold_ceiling: DEFAULT_HOLD_CEILING,
            debounce: Duration::from_secs(10),
            taskless_debounce: Duration::from_secs(1),
            idle_latch_staleness: Duration::from_secs(120),
            out_of_turn_permissions: OutOfTurnPermissionPolicy::default(),
        }
    }
}

/// Presentational snapshot of a connection's post-turn background hold,
/// published to a [`BackgroundHoldObserver`] so a client can show the wait.
///
/// Only [`SessionLifetime::BackgroundHolding`] has a sub-state of its own: the
/// session stays *running* while it holds (holding is not a terminal status),
/// so a client renders "waiting on background task (N)" with a stop
/// affordance instead of its usual running indicator. Every other lifetime
/// state is already covered by the session's own status — `TurnLive` is
/// running, `Quiescent`/`TornDown` complete, `Cancelled` cancelled, `Failed`
/// an error — and reports the cleared default here.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BackgroundHoldStatus {
    /// Whether the connection is holding open past turn end right now.
    pub holding: bool,
    /// Live background tasks the agent is reporting (the count a client shows
    /// alongside the wait). Always 0 when not holding.
    pub live_tasks: usize,
    /// The live tasks by name, when the connection can name them — typed
    /// asyncTasks announce each spawn with its metadata, so typed mode renders
    /// one row per task (each stoppable via
    /// [`SessionConnection::stop_async_task`]). Raw mode only ever knows
    /// opaque task ids, so it keeps the bare count and this stays empty.
    /// Always empty when not holding.
    pub tasks: Vec<BackgroundHoldTask>,
}

impl BackgroundHoldStatus {
    /// The hold status for a lifetime state and the current live-task signal.
    pub fn for_lifetime(
        lifetime: SessionLifetime,
        live_tasks: usize,
        tasks: Vec<BackgroundHoldTask>,
    ) -> Self {
        match lifetime {
            SessionLifetime::BackgroundHolding => Self {
                holding: true,
                live_tasks,
                tasks,
            },
            _ => Self::default(),
        }
    }
}

/// One live background task in a [`BackgroundHoldStatus`], as announced by a
/// typed `async_task_spawned` update. The id keys a per-task stop
/// ([`SessionConnection::stop_async_task`]); the rest is presentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundHoldTask {
    /// The agent's task id (`asyncTaskId` on the wire).
    pub id: String,
    /// Human-readable task name from the spawn announcement.
    pub name: Option<String>,
    pub description: Option<String>,
    /// File the task's output streams into, when the agent reports one.
    pub output_file_path: Option<String>,
}

/// Callback invoked with every [`BackgroundHoldStatus`] change on a
/// connection, so a client can surface the wait while it lasts.
///
/// Called from the connection task, which runs on the caller's `LocalSet`
/// thread: keep it cheap and non-blocking (emit an event, don't do I/O).
pub type BackgroundHoldObserver = Arc<dyn Fn(BackgroundHoldStatus) + Send + Sync>;

/// What an [`AgentProcessObserver`] is told about a local agent process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentProcessEvent {
    /// `spawn` returned this pid: the agent itself — or the login shell that
    /// will `exec` it, which keeps the pid — so a client can recognise the
    /// process tree a session's commands run in.
    Spawned(u32),
    /// The process was observed gone (its stderr reached EOF). The kernel may
    /// reuse the pid from here on, so a client keying on it should forget it.
    Exited(u32),
}

/// Callback told of every local agent process a driver spawns: once the
/// moment `spawn` returns, and once when the process is seen to have exited.
/// Never called for remote sessions, whose process lives on the workstation.
///
/// Called from the connection task: keep it cheap and non-blocking.
pub type AgentProcessObserver = Arc<dyn Fn(AgentProcessEvent) + Send + Sync>;

/// Session-connection lifetime states.
///
/// `TurnLive` and `BackgroundHolding` are the two live states; the rest are
/// terminal (except `Quiescent`, which either tears down immediately or
/// re-arms back into holding when a task starts during the transition).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionLifetime {
    /// A `session/prompt` is in flight.
    TurnLive,
    /// The prompt resolved but the connection is held open for background
    /// work (out-of-turn continuations).
    BackgroundHolding,
    /// The background-task set drained and the debounce elapsed — safe to
    /// tear down.
    Quiescent,
    /// The agent was (or is being) torn down deliberately.
    TornDown,
    /// The user closed the session.
    Cancelled,
    /// The connection failed (protocol error, or the agent process exited).
    Failed,
}

impl SessionLifetime {
    /// Legal transitions of the session-lifetime state machine.
    pub fn can_transition_to(self, next: SessionLifetime) -> bool {
        use SessionLifetime::*;
        match self {
            TurnLive => matches!(next, BackgroundHolding | TornDown | Cancelled | Failed),
            BackgroundHolding => {
                matches!(next, TurnLive | Quiescent | TornDown | Cancelled | Failed)
            }
            // Quiescent tears down immediately, unless a `task_started`
            // re-arms the hold in the transition window.
            Quiescent => matches!(next, BackgroundHolding | TornDown),
            TornDown | Cancelled | Failed => false,
        }
    }
}

/// Record (and debug-log) a lifetime transition for a session connection.
fn transition_lifetime(
    session_id: &str,
    current: &mut Option<SessionLifetime>,
    to: SessionLifetime,
) {
    match *current {
        Some(from) if from == to => return,
        Some(from) => {
            debug_assert!(
                from.can_transition_to(to),
                "illegal session lifetime transition {from:?} -> {to:?}"
            );
            log::debug!("ACP session {session_id}: lifetime {from:?} -> {to:?}");
        }
        None => log::debug!("ACP session {session_id}: lifetime -> {to:?}"),
    }
    *current = Some(to);
}

/// Why a session connection settled (tore down).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionSettleReason {
    /// Teardown immediately after the prompt resolved — background holding
    /// disabled, the legacy per-turn behavior.
    Immediate,
    /// The background task set drained and the debounce elapsed.
    Quiescent,
    /// The caller recognized a completed response and released the hold.
    ResponseComplete,
    /// The hard hold cap expired before quiescence could be confirmed; the
    /// wait was truncated and any still-running background work abandoned.
    HeldUntilCap,
    /// The post-turn hold was stopped before quiescence — the user closed
    /// the session mid-hold, or the agent process exited under it. The turn
    /// itself had already completed, so its outcome stands; only the *wait*
    /// for its background work was truncated, like [`Self::HeldUntilCap`].
    HoldStopped,
    /// The user cancelled the session before its turn completed (during
    /// setup, replay, or the prompt itself). A cancel that lands during the
    /// post-turn hold settles [`Self::HoldStopped`] instead.
    Cancelled,
    /// The connection failed (protocol error, or the agent process exited).
    Failed,
    /// The caller detached ([`DetachHandle`]) with a prompt in flight: the
    /// proxy was SIGKILLed without a `session/cancel`, so the turn may still be
    /// running remotely. The outcome is an error, and
    /// [`SessionSettled::transport_loss`] is a [`TransportLossPhase::Turn`].
    Detached,
}

/// Event emitted exactly once by the connection task when the session
/// settles: the connection has left its turn/holding states and the agent has
/// been torn down (writer finalized, child stopped).
///
/// Callers must gate post-completion work (commit detection, note generation)
/// on this event rather than on [`SessionConnection::prompt`] resolving: with
/// background holding enabled, the prompt resolves while the connection may
/// still be serving out-of-turn background work.
#[derive(Debug, Clone)]
pub struct SessionSettled {
    /// Final connection outcome. [`SessionSettled::fold_turn_result`] merges
    /// it with a per-turn result.
    pub outcome: Result<AgentRunOutcome, String>,
    pub reason: SessionSettleReason,
    /// Set when the connection ended because its transport went away rather
    /// than because the agent said so (see [`TransportLoss`]). A remote
    /// session lost with its turn in flight may still be running.
    pub transport_loss: Option<TransportLoss>,
    /// A `session/cancel` was sent — for a Stop, or an interrupt — and the
    /// turn's prompt went unanswered: past [`CANCEL_ACK_DEADLINE`] (an
    /// interrupt's `INTERRUPT_ACK_TIMEOUT`), or because the transport went
    /// first under a Stop. The connection settled cancelled without the
    /// agent confirming it. For a remote session the turn may still be
    /// running on its workstation, behind a hung transport, and the caller
    /// should stop it over a fresh connection ([`AcpDriver::attach_cancel`]).
    pub cancel_unacknowledged: bool,
    /// The connection settled out of a background hold with the work the
    /// hold was waiting for still going, as far as it last saw (tasks live,
    /// or a continuation cycle busy): the transport went (a detach
    /// included), or a Stop's `session/cancel` — sent out of turn, so never
    /// answered — went out and nothing showed the work stopping within
    /// `HOLDING_CANCEL_DRAIN`. The turn itself completed and stands.
    ///
    /// A local agent's background work goes down with it. A remote one's
    /// goes on on the workstation, and any continuation it triggers is
    /// recorded by no one: after a loss the caller should leave the session
    /// for reconcile to catch up with rather than treat it as settled, and
    /// after a Stop cancel it again over a fresh connection
    /// ([`AcpDriver::attach_cancel`]).
    pub background_work_left: bool,
    /// The agent answered the last turn's `session/prompt` with an error of
    /// its own, over a transport that was still up to carry it. `false` for
    /// a failure during setup, after a cancel or an interrupt, and for one
    /// the SDK made because the transport closed.
    ///
    /// This is the structured form of "the run failed on the prompt": a
    /// caller that needs to know it reads this instead of the error text.
    pub prompt_failed: bool,
    /// Why the connection's session setup failed, for the failures a caller
    /// can start over from (see [`SetupFailure`]). `None` for a connection
    /// that got through setup, failed in it for another reason, or settled
    /// any way but [`SessionSettleReason::Failed`].
    ///
    /// The structured form of "setup timed out" and "no such session": the
    /// error text reaches the caller wrapped by the SDK ("ACP protocol
    /// failed: Error { … }"), so it is not something to match on.
    pub setup_failure: Option<SetupFailure>,
}

/// A session setup failure a caller can start over from. Recorded on
/// [`SessionSettled::setup_failure`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupFailure {
    /// A setup step ran past its deadline (see
    /// [`AcpDriver::with_setup_step_timeout`]). Setup comes before the
    /// prompt, so the agent never got the connection's turn.
    TimedOut,
    /// The agent said it has no session by the id it was asked to load (see
    /// [`agent_output_recorded`] for when starting fresh loses nothing).
    SessionNotFound,
}

impl SessionSettled {
    /// Merge a turn's own result with this settled outcome: a hold that was
    /// cancelled or failed *after* the turn completed overrides the completed
    /// turn, while a turn's own failure or cancellation is never upgraded.
    pub fn fold_turn_result(
        &self,
        turn_result: Result<AgentRunOutcome, String>,
    ) -> Result<AgentRunOutcome, String> {
        match (turn_result, &self.outcome) {
            (Err(e), _) => Err(e),
            (Ok(AgentRunOutcome::Cancelled), _) => Ok(AgentRunOutcome::Cancelled),
            (Ok(AgentRunOutcome::Completed), Ok(outcome)) => Ok(*outcome),
            (Ok(AgentRunOutcome::Completed), Err(e)) => Err(e.clone()),
        }
    }
}

fn serialize_as_string<T: serde::Serialize>(value: &T) -> Option<String> {
    match serde_json::to_value(value).ok()? {
        serde_json::Value::String(s) => Some(s),
        other => Some(other.to_string()),
    }
}

fn serialize_non_empty<T: serde::Serialize>(items: &[T]) -> Option<serde_json::Value> {
    if items.is_empty() {
        None
    } else {
        serde_json::to_value(items).ok()
    }
}

fn serialize_value<T: serde::Serialize>(value: &T) -> Option<serde_json::Value> {
    serde_json::to_value(value).ok()
}

/// Storage interface for persisting agent session data.
///
/// This trait abstracts the storage backend, allowing different implementations
/// (SQLite, PostgreSQL, in-memory, etc.) without changing the driver logic.
#[async_trait]
pub trait Store: Send + Sync {
    /// Save the agent's session ID for resumption.
    ///
    /// Async so an implementation can hand the write to another thread and
    /// await its answer, leaving the session's runtime (its agent reader
    /// and setup timers) running meanwhile. Dropping the future before it
    /// resolves (a setup step that timed out) should leave the id unsaved
    /// where the implementation can still tell.
    async fn set_agent_session_id(
        &self,
        session_id: &str,
        agent_session_id: &str,
    ) -> Result<(), String>;

    /// Retrieve existing visible session messages as `(role, content)` pairs.
    ///
    /// This is the legacy replay fallback for stores that do not expose ACP
    /// message IDs via [`Store::get_session_replay_boundaries`].
    fn get_session_messages(&self, _session_id: &str) -> Result<Vec<(String, String)>, String> {
        Ok(vec![])
    }

    /// Retrieve replay boundaries for session resumption.
    ///
    /// Implementations should prefer ACP message IDs and tool-call IDs from
    /// persisted metadata when available, while still including visible
    /// transcript rows as a fallback.
    fn get_session_replay_boundaries(
        &self,
        session_id: &str,
    ) -> Result<Vec<ReplayBoundary>, String> {
        self.get_session_messages(session_id).map(|messages| {
            messages
                .into_iter()
                .map(|(role, content)| ReplayBoundary::legacy(role, content))
                .collect()
        })
    }
}

/// Everything needed to run one turn of an agent.
///
/// Implementors own the protocol details (spawning a process, connecting,
/// sending the prompt, translating streaming events into [`MessageWriter`]
/// calls).
#[async_trait(?Send)]
#[allow(clippy::too_many_arguments)]
pub trait AgentDriver {
    /// Run a single turn: send `prompt`, stream results via `writer`.
    ///
    /// `images` are sent as `ContentBlock::Image` entries alongside the text
    /// prompt, each preceded by its label when it has one.
    async fn run(
        &self,
        session_id: &str,
        prompt: &str,
        images: &[PromptImage],
        working_dir: &Path,
        store: &Arc<dyn Store>,
        writer: &Arc<dyn MessageWriter>,
        cancel_token: &CancellationToken,
        agent_session_id: Option<&str>,
        config_options: &[AcpSessionConfigOptionSelection],
        auth_selection: Option<&AcpAuthenticationSelection>,
    ) -> Result<AgentRunOutcome, String>;
}

// =============================================================================
// AcpDriver — the main driver implementation
// =============================================================================

pub struct AcpDriver {
    binary_path: PathBuf,
    acp_args: Vec<String>,
    agent_label: String,
    /// When true, this driver proxies through a remote Blox workspace.
    is_remote: bool,
    /// Extra environment variables to pass to the agent process.
    extra_env: Vec<(String, String)>,
    /// Captured interactive-login-shell environment for local sessions.
    ///
    /// When set, the agent binary is spawned *directly* with this environment
    /// (env-cleared first, then these vars applied — the same Hermit-activated
    /// snapshot the caller's `ShellEnvCache` hands pipeline steps and git ops)
    /// instead of launching an interactive `$SHELL -ils` and piping `exec
    /// <binary>` to it. This keeps the agent, its per-command shells, pipeline
    /// steps, and git ops all drawing from one env so their resolved
    /// toolchains can't diverge, and skips the per-session interactive-shell
    /// spawn. `None` (remote sessions, or when the caller has no env to
    /// give) falls back to the `$SHELL -ils` + `exec` spawn; see
    /// [`Self::launches_through_login_shell`].
    env_snapshot: Option<Vec<(String, String)>>,
    /// Captured home/global environment used only to resolve env-shebang
    /// interpreters for bridge startup.
    ///
    /// Npm-installed ACP bridges commonly use `#!/usr/bin/env node`. The
    /// bridge must start with the user's global Node, not a repo-local Hermit
    /// Node that happens to appear first in the working-directory snapshot.
    /// When this snapshot can resolve the interpreter, the driver launches the
    /// bridge as `<interpreter> <bridge>` while still giving the child process
    /// the working-directory `env_snapshot`.
    interpreter_env_snapshot: Option<Vec<(String, String)>>,
    /// MCP servers to inject into the session via NewSessionRequest.
    /// These are *required*: if the agent doesn't support a server's transport,
    /// the session fails.
    mcp_servers: Vec<McpServer>,
    /// Override the working directory sent to the remote agent.
    /// When set, this path is used in the `NewSessionRequest` instead of the
    /// local `working_dir` passed to `run()`. This is needed because the
    /// local `working_dir` is a fallback path on the host machine, while the
    /// remote agent needs the actual workspace path (e.g. `/home/bloxer/cash-server`).
    remote_working_dir: Option<PathBuf>,
    /// Post-turn background hold. `None` (default) tears the agent down the
    /// moment each prompt resolves — the legacy behavior. See
    /// [`BackgroundHoldConfig`].
    background_hold: Option<BackgroundHoldConfig>,
    /// Notified whenever a connection enters, updates, or leaves the post-turn
    /// hold, so the client can present the wait. Only ever called with a
    /// `background_hold` configured.
    background_hold_observer: Option<BackgroundHoldObserver>,
    /// Told the pid of each local agent process this driver spawns. See
    /// [`AcpDriver::with_agent_process_observer`].
    agent_process_observer: Option<AgentProcessObserver>,
    /// Treat the agent as not advertising steering even when it does, so
    /// every [`TurnControlHandle::steer`] is refused locally and callers take
    /// the interrupt-and-reprompt path. See
    /// [`AcpDriver::with_steering_disabled`].
    steering_disabled: bool,
    /// Session mode to switch to right after `session/new` / `session/load`
    /// when the agent advertises it; see
    /// [`AcpDriver::with_unattended_session_mode`].
    unattended_session_mode: Option<String>,
    /// Each session setup step's deadline (see [`ACP_SETUP_STEP_TIMEOUT`]
    /// and [`AcpDriver::with_setup_step_timeout`]).
    setup_step_timeout: Duration,
    /// Admits this driver's local launches a few at a time; see
    /// [`setup_gate`] and [`AcpDriver::with_setup_gate`].
    setup_gate: Arc<SetupGate>,
    /// Directories beyond the working directory the session may work in,
    /// sent with `session/new` and `session/load`; see
    /// [`AcpDriver::with_additional_directories`].
    additional_directories: Vec<PathBuf>,
    /// The workstation process a Blox driver's session runs on; `None` for
    /// local drivers. See [`AcpDriver::for_workspace`].
    blox_process: Option<BloxProcess>,
}

const REMOTE_ACP_MAX_PENDING_LINE_BYTES: usize = 256 * 1024;
/// Each session setup step's own deadline: `initialize`, `session/new` or
/// `session/load`, `session/set_mode`, each `session/set_config_option`, and
/// the store writes between them (see [`setup_timing`]). Setup as a whole has
/// no deadline, so an answer that arrived late is never thrown away because
/// the steps before it used up a shared budget. The first step's starts once
/// the agent is spawned, so a local session's wait to be admitted to set up
/// (see [`setup_gate`]) is not counted.
const ACP_SETUP_STEP_TIMEOUT: Duration = Duration::from_secs(90);
/// What a session setup step's timeout error starts with.
const ACP_SETUP_TIMEOUT_HEADLINE: &str = "Timed out waiting for ACP protocol startup";

impl AcpDriver {
    /// Create a driver for the given provider ID (e.g. "goose", "claude").
    ///
    /// Looks up the agent in `KNOWN_AGENTS`, locates the binary on disk,
    /// and returns a ready-to-use driver.
    pub fn new(provider_id: &str) -> Result<Self, String> {
        crate::types::find_acp_agent_by_id(provider_id)
            .map(|agent| Self {
                binary_path: agent.binary_path,
                acp_args: agent.acp_args,
                agent_label: agent.label,
                is_remote: false,
                extra_env: Vec::new(),
                env_snapshot: None,
                interpreter_env_snapshot: None,
                mcp_servers: Vec::new(),
                remote_working_dir: None,
                background_hold: None,
                background_hold_observer: None,
                agent_process_observer: None,
                steering_disabled: false,
                unattended_session_mode: None,
                setup_step_timeout: ACP_SETUP_STEP_TIMEOUT,
                setup_gate: SetupGate::for_new_driver(),
                additional_directories: Vec::new(),
                blox_process: None,
            })
            .ok_or_else(|| format!("Unknown or unavailable agent provider: {provider_id}"))
    }

    /// Create a driver for the first available provider.
    pub fn first_available() -> Result<Self, String> {
        crate::types::find_acp_agent()
            .map(|agent| Self {
                binary_path: agent.binary_path,
                acp_args: agent.acp_args,
                agent_label: agent.label,
                is_remote: false,
                extra_env: Vec::new(),
                env_snapshot: None,
                interpreter_env_snapshot: None,
                mcp_servers: Vec::new(),
                remote_working_dir: None,
                background_hold: None,
                background_hold_observer: None,
                agent_process_observer: None,
                steering_disabled: false,
                unattended_session_mode: None,
                setup_step_timeout: ACP_SETUP_STEP_TIMEOUT,
                setup_gate: SetupGate::for_new_driver(),
                additional_directories: Vec::new(),
                blox_process: None,
            })
            .ok_or_else(|| {
                "No ACP agent found. Install Goose, Claude Code, Codex, Pi, or Amp and ensure it's on your PATH."
                    .to_string()
            })
    }

    /// A local driver for `agent`'s command, without looking it up among the
    /// known agents.
    pub fn from_agent(agent: &crate::types::AcpAgent) -> Self {
        Self {
            binary_path: agent.binary_path.clone(),
            acp_args: agent.acp_args.clone(),
            agent_label: agent.label.clone(),
            is_remote: false,
            extra_env: Vec::new(),
            env_snapshot: None,
            interpreter_env_snapshot: None,
            mcp_servers: Vec::new(),
            remote_working_dir: None,
            background_hold: None,
            background_hold_observer: None,
            agent_process_observer: None,
            steering_disabled: false,
            unattended_session_mode: None,
            setup_step_timeout: ACP_SETUP_STEP_TIMEOUT,
            setup_gate: SetupGate::for_new_driver(),
            additional_directories: Vec::new(),
            blox_process: None,
        }
    }

    /// Create a driver that proxies through `sq blox acp <workspace>`.
    ///
    /// Remote agents run unattended by construction — the laptop that answers
    /// `session/request_permission` may disconnect mid-turn — so the driver
    /// configures the provider to never wait on a permission prompt
    /// ([`blox_acp_env_vars`], [`blox_unattended_session_mode`]).
    ///
    /// The remote argv names `staged_session_id`, so a known provider gets a
    /// workstation process of its own, and the same session gets it back on
    /// resume or reattach (see [`AcpDriver::attach`]). A driver with no
    /// known provider runs Blox's default agent on a process other sessions
    /// share, and its teardown never sends SIGINT.
    pub fn for_workspace(
        workspace_name: &str,
        agent_id: Option<&str>,
        staged_session_id: &str,
    ) -> Result<Self, String> {
        let binary_path = blox_cli::find_sq_binary().ok_or_else(|| {
            "Could not find `sq` binary. Install it and ensure it's on your PATH.".to_string()
        })?;
        Ok(Self::for_workspace_with_binary(
            binary_path,
            workspace_name,
            agent_id,
            staged_session_id,
        ))
    }

    /// [`AcpDriver::for_workspace`] with the `sq` binary already resolved, so
    /// the argument and mode plumbing can be checked without `sq` installed.
    pub(crate) fn for_workspace_with_binary(
        binary_path: PathBuf,
        workspace_name: &str,
        agent_id: Option<&str>,
        staged_session_id: &str,
    ) -> Self {
        let command = blox_acp_command(agent_id, staged_session_id);
        let env_vars = agent_id.map(blox_acp_env_vars).unwrap_or_default();
        let args =
            blox_cli::acp_proxy_args(workspace_name, command.flag_value().as_deref(), &env_vars);

        Self {
            binary_path,
            acp_args: args,
            agent_label: "Blox".to_string(),
            is_remote: true,
            extra_env: Vec::new(),
            env_snapshot: None,
            interpreter_env_snapshot: None,
            mcp_servers: Vec::new(),
            remote_working_dir: None,
            background_hold: None,
            background_hold_observer: None,
            agent_process_observer: None,
            steering_disabled: false,
            unattended_session_mode: agent_id
                .and_then(blox_unattended_session_mode)
                .map(str::to_string),
            setup_step_timeout: ACP_SETUP_STEP_TIMEOUT,
            setup_gate: SetupGate::for_new_driver(),
            additional_directories: Vec::new(),
            blox_process: Some(BloxProcess::new(workspace_name, command)),
        }
    }

    /// Set extra environment variables to pass to the agent process.
    ///
    /// They are applied after everything else the process inherits — the
    /// captured snapshot, the inherited environment of a remote proxy, and
    /// the rc files of the login-shell fallback (`$SHELL -ils`, or `-l -c`
    /// through `/bin/sh` for a shell that isn't POSIX; see
    /// [`LoginShellExec`]) — so a value set here wins in every spawn path.
    pub fn with_extra_env(mut self, vars: Vec<(String, String)>) -> Self {
        self.extra_env = vars;
        self
    }

    /// Set the captured interactive-login-shell environment for a local session.
    ///
    /// `vars` is a fully-captured env snapshot (e.g. from the caller's
    /// `ShellEnvCache`, the same one pipeline steps and git ops draw from).
    /// When provided, [`AgentDriver::run`] spawns the agent binary directly
    /// with this environment instead of launching an interactive `$SHELL -ils`
    /// and `exec`-ing the binary — so the agent and its per-command shells
    /// resolve the same Hermit-activated toolchain as everything else, without
    /// paying the per-session shell-spawn cost. Ignored for remote sessions.
    pub fn with_env_snapshot(mut self, vars: Vec<(String, String)>) -> Self {
        if !self.is_remote {
            self.env_snapshot = Some(vars);
        }
        self
    }

    /// Whether [`AgentDriver::run`] starts the agent through the user's
    /// interactive login shell (`$SHELL -ils`, then `exec <binary>`) rather
    /// than spawning the binary itself: a local session that was given no
    /// env with [`Self::with_env_snapshot`].
    ///
    /// The shell's rc files then run after the spawn, so their time comes
    /// out of the setup timeout on `initialize`. A caller that knows they are
    /// slow (its own capture of this env just timed out) should hand over
    /// some other env instead of leaving the driver to run them again.
    pub fn launches_through_login_shell(&self) -> bool {
        !self.is_remote && self.env_snapshot.is_none()
    }

    /// Set the captured home/global environment for env-shebang interpreter lookup.
    ///
    /// This does not become the agent process environment. It is consulted only
    /// to resolve launchers such as `#!/usr/bin/env node` to an explicit
    /// interpreter path; the agent still receives the working-directory
    /// environment from [`Self::with_env_snapshot`].
    pub fn with_interpreter_env_snapshot(mut self, vars: Vec<(String, String)>) -> Self {
        if !self.is_remote {
            self.interpreter_env_snapshot = Some(vars);
        }
        self
    }

    /// Set MCP servers to inject into the session via `NewSessionRequest` or `LoadSessionRequest`.
    pub fn with_mcp_servers(mut self, servers: Vec<McpServer>) -> Self {
        self.mcp_servers = servers;
        self
    }

    /// Set the working directory for the remote agent.
    ///
    /// For remote sessions, the `working_dir` passed to `run()` is used as
    /// `current_dir` for spawning the local proxy process. This field
    /// overrides the directory sent to the remote agent in the
    /// `NewSessionRequest`, so the agent operates in the correct repo
    /// directory on the workspace.
    pub fn with_remote_working_dir(mut self, dir: PathBuf) -> Self {
        self.remote_working_dir = Some(dir);
        self
    }

    /// Configure the post-turn background hold.
    ///
    /// `Some(config)` keeps each [`SessionConnection`] alive after a prompt
    /// resolves until its background tasks drain (or a hard stop fires);
    /// `None` (the default) preserves the legacy behavior of tearing the
    /// agent down the moment each prompt resolves.
    pub fn with_background_hold(mut self, config: Option<BackgroundHoldConfig>) -> Self {
        self.background_hold = config;
        self
    }

    /// Observe the post-turn hold so the client can present it.
    ///
    /// The observer is called on entry to the hold, whenever the live
    /// background-task count changes during it, and once more with the cleared
    /// default when the hold ends (a new turn, teardown, cancel, or child
    /// exit). Without a [`BackgroundHoldConfig`] there is no hold, so it is
    /// never called.
    pub fn with_background_hold_observer(
        mut self,
        observer: Option<BackgroundHoldObserver>,
    ) -> Self {
        self.background_hold_observer = observer;
        self
    }

    /// Observe the pid of every local agent process this driver spawns, so
    /// the client can tell which running session a process descends from
    /// (Staged keys its control-socket consent gate on it). Not called for
    /// remote sessions.
    pub fn with_agent_process_observer(mut self, observer: Option<AgentProcessObserver>) -> Self {
        self.agent_process_observer = observer;
        self
    }

    /// Ignore the agent's steering advertisement: every
    /// [`TurnControlHandle::steer`] on connections from this driver is refused
    /// as if the agent lacked the extension, so a caller's fallback
    /// ([`TurnControlHandle::interrupt_and_reprompt`]) is what delivers the
    /// message. A diagnostics knob: it exercises the interrupt path against an
    /// agent that would otherwise take the steer, which every supported agent
    /// now does.
    pub fn with_steering_disabled(mut self, disabled: bool) -> Self {
        self.steering_disabled = disabled;
        self
    }

    /// Switch the agent to `mode_id` (an ACP session mode such as the Claude
    /// bridge's `bypassPermissions`) right after `session/new` or
    /// `session/load`, when the agent lists it among its available modes.
    /// Best-effort: an agent without modes, or without this one, is left as
    /// it is and the omission is logged. `None` clears the request.
    pub fn with_unattended_session_mode(mut self, mode_id: Option<String>) -> Self {
        self.unattended_session_mode = mode_id;
        self
    }

    /// Give each session setup step `timeout` instead of
    /// [`ACP_SETUP_STEP_TIMEOUT`]'s 90s. For tests and harnesses that need a
    /// setup to time out without waiting a minute and a half.
    pub fn with_setup_step_timeout(mut self, timeout: Duration) -> Self {
        self.setup_step_timeout = timeout;
        self
    }

    /// Admit this driver's local launches through `gate` instead of the
    /// process's shared one ([`SetupGate::shared`]). For tests and harnesses
    /// that need a limit of their own, or one nothing else is holding.
    pub fn with_setup_gate(mut self, gate: Arc<SetupGate>) -> Self {
        self.setup_gate = gate;
        self
    }

    /// The session mode this driver switches to after session setup, if any.
    pub fn unattended_session_mode(&self) -> Option<&str> {
        self.unattended_session_mode.as_deref()
    }

    /// Let the session work in `directories` as well as its working
    /// directory. They are sent as ACP `additionalDirectories` on
    /// `session/new` and `session/load`, to an agent that advertised the
    /// `additionalDirectories` session capability at initialize. An agent
    /// that did not is sent none, and the session runs with its working
    /// directory alone; what the agent does about paths outside it is then
    /// the agent's own business (see [`integration_session_mode`]).
    ///
    /// Each path must be absolute, as the agent sees it; any other is left
    /// out. The list is the complete grant for the connections this driver
    /// opens: ACP reads the list on a load as the session's whole list, so
    /// loading the same session later through a driver without one withdraws
    /// it. An empty list (the default) sends nothing.
    pub fn with_additional_directories(mut self, directories: Vec<PathBuf>) -> Self {
        self.additional_directories = directories;
        self
    }

    /// The directories this driver asks the agent to work in besides the
    /// working directory.
    pub fn additional_directories(&self) -> &[PathBuf] {
        &self.additional_directories
    }

    /// Whether this driver's remote process may serve other sessions too, so
    /// its teardown must never SIGINT it (see [`TransportMonitor::spares_proxy`]).
    fn shares_remote_process(&self) -> bool {
        self.blox_process
            .as_ref()
            .is_some_and(|blox| !blox.command.dedicated)
    }

    /// Whether this driver's remote process is its Staged session's own (see
    /// [`crate::types::BloxAcpCommand::dedicated`]).
    fn runs_dedicated_remote_process(&self) -> bool {
        self.blox_process
            .as_ref()
            .is_some_and(|blox| blox.command.dedicated)
    }

    /// The agent session a connection's proxy routes to it from the moment it
    /// attaches (see `remote_process::attach`): `reattach`'s, and only on a
    /// process dedicated to this Staged session. On Blox's shared default the
    /// session may belong to another connection, so the claim waits for the
    /// `session/load`.
    fn reattach_session_claim<'a>(&self, reattach: Option<&'a ReattachTurn>) -> Option<&'a str> {
        reattach
            .filter(|_| self.runs_dedicated_remote_process())
            .map(|turn| turn.agent_session_id.as_str())
    }

    /// The MCP servers this driver hands to `session/new` / `session/load`.
    pub fn mcp_servers(&self) -> &[McpServer] {
        &self.mcp_servers
    }
}

/// Environment for the remote ACP process so the provider never blocks on a
/// permission prompt the laptop might not be connected to answer.
///
/// Goose reads `GOOSE_MODE`; `auto` approves every tool call itself. The
/// other providers have no environment knob (Claude's bridge is switched via
/// a session mode instead, see [`blox_unattended_session_mode`]).
pub fn blox_acp_env_vars(agent_id: &str) -> Vec<(String, String)> {
    match agent_id {
        "goose" => vec![("GOOSE_MODE".to_string(), "auto".to_string())],
        _ => Vec::new(),
    }
}

/// The ACP session mode that makes a remote provider run without permission
/// prompts, when it exposes one. The Claude bridge advertises
/// `bypassPermissions` in `session/new`'s `modes`.
pub fn blox_unattended_session_mode(agent_id: &str) -> Option<&'static str> {
    match agent_id {
        "claude" => Some("bypassPermissions"),
        _ => None,
    }
}

/// The ACP session mode a local harness has to be in for the turn that lands
/// an independent commit session: the turn runs in the session's side
/// worktree and writes, by absolute path, in the branch's own worktree and in
/// the clone's git directory. Staged names both to the harness as additional
/// directories ([`AcpDriver::with_additional_directories`]), and a harness
/// gets an entry here only where that was seen not to be enough. The mode
/// goes to [`AcpDriver::with_unattended_session_mode`] for that turn alone.
///
/// The entries come from runs of the two-directory test against each
/// installed harness (`driver/tests/real_bridge/two_directories.rs`, which
/// records the results). A mode here widens what the harness's own sandbox
/// or rules allow, beyond the two directories, so none is added on a guess.
pub fn integration_session_mode(agent_id: &str) -> Option<&'static str> {
    INTEGRATION_SESSION_MODES
        .iter()
        .find(|(id, _)| *id == agent_id)
        .map(|(_, mode)| *mode)
}

/// See [`integration_session_mode`]: `(agent id, session mode id)`.
///
/// Empty, because no harness that was run needed one. Claude, Codex and
/// Goose each passed in the mode a session starts in. Codex's
/// `agent-full-access` passed too, and is what to add if its own review of
/// a git write outside the sandbox ever turns one down. Amp's `bypass` is
/// the candidate the design names for it; Amp has not been run.
const INTEGRATION_SESSION_MODES: &[(&str, &str)] = &[];

/// How long after one of its turns ends a local harness may refuse to load
/// the same conversation again, or `None` for a harness that takes a load
/// at once.
///
/// The driver stops a local bridge as one process, and what the bridge
/// started can outlive it. While that is still running, a `session/load`
/// of its session is refused. A caller that loads a session right after
/// its last turn (the turn that lands an independent commit session
/// follows the one that implemented it) waits this long from the end of
/// that turn first.
pub fn session_reload_settle_time(agent_id: &str) -> Option<Duration> {
    SESSION_RELOAD_SETTLE_TIMES
        .iter()
        .find(|(id, _)| *id == agent_id)
        .map(|(_, time)| *time)
}

/// See [`session_reload_settle_time`]: `(agent id, time)`.
///
/// Codex's `app-server` outlived its bridge by four and a half to seven
/// seconds in the runs of the two-directory test
/// (`driver/tests/real_bridge/two_directories.rs`), and until it is gone a
/// load is refused with `thread_active_writer` ("This Codex session is in
/// use by another Codex client"). The entry leaves a margin over the
/// longest seen. The other harnesses that were run took a load at once.
const SESSION_RELOAD_SETTLE_TIMES: &[(&str, Duration)] = &[("codex", Duration::from_secs(12))];

/// Whether `agent_id` runs on Blox without asking permission: Goose through
/// [`blox_acp_env_vars`]' `GOOSE_MODE=auto`, Claude through
/// [`blox_unattended_session_mode`]'s `bypassPermissions` (best-effort: the
/// switch is skipped if the bridge doesn't offer the mode). Codex, Pi and Amp
/// have no such knob. They rely on Staged answering `session/request_permission`
/// itself, and a request a lost connection left unanswered is not re-sent to
/// the next one, so their turns can wedge on it.
pub(crate) fn blox_runs_unattended(agent_id: &str) -> bool {
    !blox_acp_env_vars(agent_id).is_empty() || blox_unattended_session_mode(agent_id).is_some()
}

/// Shell-escape a value by wrapping it in single quotes with interior quotes
/// escaped via the standard `'\''` trick.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn env_shebang_interpreter_from_snapshot(
    binary_path: &Path,
    snapshot: Option<&[(String, String)]>,
) -> Option<PathBuf> {
    let env = doctor::DoctorEnv::new(snapshot?.to_vec());
    let path_value = env.get("PATH")?;
    doctor::resolve::resolve_env_shebang_interpreter_from_path(binary_path, path_value)
}

fn shell_path_guard_for_agent_binary(binary_path: &Path) -> Option<String> {
    let launcher = doctor::resolve::env_shebang_launcher(binary_path)?;

    let quoted_interpreter = shell_quote(&launcher.interpreter);
    let quoted_bin_dir = shell_quote(&launcher.bin_dir.to_string_lossy());
    let path_assignment = if doctor::resolve::is_broad_toolchain_dir(&launcher.bin_dir) {
        format!(
            "if [ -n \"$PATH\" ]; then PATH=\"$PATH\":{quoted_bin_dir}; else PATH={quoted_bin_dir}; fi"
        )
    } else {
        format!(
            "if [ -n \"$PATH\" ]; then PATH={quoted_bin_dir}:\"$PATH\"; else PATH={quoted_bin_dir}; fi"
        )
    };

    Some(format!(
        "command -v {quoted_interpreter} >/dev/null 2>&1 || {{ {path_assignment}; export PATH; }}; "
    ))
}

/// The `exec` line written to the fallback login shell's stdin once its rc
/// files have run.
///
/// `extra_env` is re-applied here, on the exec line itself, rather than only
/// seeded into the shell's starting environment: the user's rc files run
/// after that seed, so an `export ANTHROPIC_API_KEY=…` in `.zshrc` would
/// otherwise shadow a per-session or Doctor-configured value in this spawn
/// path alone. Exec'ing through `/usr/bin/env -- NAME='value' …` sets them
/// after every rc file and before the binary starts, accepts any name the
/// OS does (shell `export` rejects names such as `1FOO`), and `env` then
/// replaces itself with the agent, so the process tree is unchanged. This is
/// what keeps "extra env overrides the user's shell" true for every spawn
/// path, matching the direct-spawn path where `Command::env` is applied over
/// the snapshot.
///
/// Only the variable names appear in the line's text. The values come
/// across from the mangled seeds of [`shell_extra_env_seeds`], which the
/// caller puts in the shell's starting environment, because an interactive
/// shell records what it reads from stdin in the user's history file (see
/// [`shell_exec_prefix`]).
fn shell_exec_line(
    binary_path: &Path,
    acp_args: &[String],
    interpreter_env_snapshot: Option<&[(String, String)]>,
    extra_env: &[(String, String)],
) -> String {
    let quoted_binary = shell_quote(&binary_path.to_string_lossy());
    let quoted_args = acp_args
        .iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ");
    let exec = shell_exec_prefix(extra_env);

    if let Some(interpreter) =
        env_shebang_interpreter_from_snapshot(binary_path, interpreter_env_snapshot)
    {
        let quoted_interpreter = shell_quote(&interpreter.to_string_lossy());
        if quoted_args.is_empty() {
            return format!("{exec} {quoted_interpreter} {quoted_binary}\n");
        }
        return format!("{exec} {quoted_interpreter} {quoted_binary} {quoted_args}\n");
    }

    let guard = shell_path_guard_for_agent_binary(binary_path).unwrap_or_default();

    format!("{guard}{exec} {quoted_binary} {quoted_args}\n")
}

/// `exec`, or the sequence that applies `extra_env` after the shell's rc
/// files when there is any (see [`shell_exec_line`]):
///
/// ```sh
/// set -- 'NAME='"$__STAGED_EXTRA_ENV_0" …; unset __STAGED_EXTRA_ENV_0 …; exec /usr/bin/env -- "$@"
/// ```
///
/// Only the names are written into the line. The fallback shell is
/// `$SHELL -ils`, and an interactive zsh or bash records every line it reads
/// from stdin in the user's history file — immediately under
/// `INC_APPEND_HISTORY`/`SHARE_HISTORY`, and bash's `exec` builtin saves
/// history before it replaces the process — so a value on the line, usually
/// an API key, would end up in `~/.zsh_history`. Instead the values travel
/// in the shell's starting environment under the mangled names from
/// [`shell_extra_env_seeds`] (the caller seeds them with `Command::env`
/// alongside the real names, which the rc files may re-export; nothing in an
/// rc file has a reason to touch the mangled ones), and the line copies each
/// across by expanding `$__STAGED_EXTRA_ENV_<i>`.
///
/// The copies go through the positional parameters so the seeds can be
/// `unset` before the exec and don't leak into the agent's environment:
/// `set --` is shell-local and never exported, `unset` then drops the seeds,
/// and `"$@"` hands the `NAME=value` words to `env` intact. That is plain
/// POSIX sh — no `env -u` (which not every `env` has) and nothing zsh- or
/// bash-specific. Each name is single-quoted so any byte other than NUL
/// passes through and bash's history expansion can't fire on a `!`; the
/// expansion is double-quoted so an empty or whitespace value stays one word;
/// names never contain `=` (callers validate them), so each word is
/// unambiguously an assignment; and `--` keeps a leading `-` in a name from
/// being read as an `env` option.
///
/// All of it is POSIX sh. A login shell that isn't one (fish rejects `$@` at
/// parse time) runs the whole line through `/bin/sh -c`, handed over in
/// another seed variable rather than quoted — see [`LoginShellExec`].
fn shell_exec_prefix(extra_env: &[(String, String)]) -> String {
    if extra_env.is_empty() {
        return "exec".to_string();
    }
    let seeds = shell_extra_env_seeds(extra_env);
    let words = extra_env
        .iter()
        .zip(&seeds)
        .map(|((name, _), (seed, _))| format!("{}\"${seed}\"", shell_quote(&format!("{name}="))))
        .collect::<Vec<_>>()
        .join(" ");
    let seed_names = seeds
        .iter()
        .map(|(seed, _)| seed.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    format!("set -- {words}; unset {seed_names}; exec /usr/bin/env -- \"$@\"")
}

/// The mangled copies of `extra_env` to seed into the fallback shell's
/// starting environment for the exec line to copy across (see
/// [`shell_exec_prefix`]): `__STAGED_EXTRA_ENV_<i>` for the i-th entry, in
/// order, each holding that entry's value. The prefix grows an underscore
/// until no entry's own name starts with it, so a user variable can never
/// share a name with a seed.
fn shell_extra_env_seeds(extra_env: &[(String, String)]) -> Vec<(String, String)> {
    let mut prefix = String::from("__STAGED_EXTRA_ENV_");
    while extra_env.iter().any(|(name, _)| name.starts_with(&prefix)) {
        prefix.push('_');
    }
    extra_env
        .iter()
        .enumerate()
        .map(|(i, (_, value))| (format!("{prefix}{i}"), value.clone()))
        .collect()
}

/// Login shells whose command language is not POSIX sh, by basename of
/// `$SHELL` as given (symlinks are not resolved). These get the exec line of
/// [`shell_exec_line`] through [`LoginShellExec::Command`]; every other
/// basename — including versioned or renamed copies such as `bash5` or
/// `zsh-5.9`, and anything unknown — takes [`LoginShellExec::Stdin`], which is
/// what every login shell got before this dispatch existed. fish is the one
/// verified end to end; the rest are a best effort for shells that never
/// worked on the stdin path either.
///
/// The list is limited to shells that accept `-c` and expand `$VAR` inside a
/// double-quoted string, which the fixed wrapper
/// `exec /bin/sh -c "$__STAGED_EXEC_LINE"` relies on: fish, xonsh (in
/// subprocess mode) and the C shells all do. nu and elvish are deliberately
/// left out — in both a plain `"..."` is literal (nushell interpolates only
/// `$"..."` and reads the environment as `$env.X`; elvish uses `$E:X` and
/// never expands inside quotes), so `/bin/sh` would receive the literal text
/// `$__STAGED_EXEC_LINE`, expand it to nothing, and the agent would never
/// start while the spawn log claimed the wrapper path was taken. On the stdin
/// path they fail at `-s` with the shell's own error instead, which points a
/// maintainer at the right layer. elvish also has no `-l`.
const NON_POSIX_LOGIN_SHELLS: &[&str] = &["fish", "xonsh", "tcsh", "csh"];

/// The C shells accept `-l` only on its own ("Unknown option: `-l'" next to
/// `-c`), so they are spawned with `-c` alone; `~/.tcshrc`/`~/.cshrc` still
/// run, the login-only files don't.
const C_SHELLS: &[&str] = &["tcsh", "csh"];

fn login_shell_basename(shell: &Path) -> Option<&str> {
    shell.file_name().and_then(|name| name.to_str())
}

/// How the fallback login shell is handed the exec line of
/// [`shell_exec_line`], decided from the shell's basename.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LoginShellExec {
    /// `$SHELL -i -l -s` (a POSIX shell, or any basename not in
    /// [`NON_POSIX_LOGIN_SHELLS`]): the shell runs its rc files, the line is
    /// then written to its stdin, and `exec` replaces it with the agent,
    /// which inherits the rest of stdin as its transport. `-i` so hooks like
    /// `precmd` (Hermit) are installed and fire in the working directory
    /// before the line is read. A POSIX shell reads a non-seekable stdin one
    /// byte at a time, so nothing written after the line is lost.
    Stdin,
    /// `$SHELL -l -c 'exec /bin/sh -c "$__STAGED_EXEC_LINE"'` (fish and the
    /// other shells in [`NON_POSIX_LOGIN_SHELLS`]): the shell runs its own rc
    /// files — `config.fish`, where a fish user's exports live — and then
    /// `exec`s `/bin/sh`, which reads the whole exec line out of the `seed`
    /// variable in its environment, so the env handoff (`set --`, `unset`,
    /// `"$@"`, which fish rejects at parse time) happens in POSIX sh. The
    /// wrapper text is fixed and contains no quoting of the line at all:
    /// `"$VAR"` expands the same way in fish, bash, zsh, ksh, dash and csh,
    /// so no shell's quoting rules can break it (a wrapper that single-quoted
    /// the line by fish's rules was a syntax error in every POSIX shell, since
    /// `\'` closes a POSIX single-quoted string). The seed holds names only,
    /// never values — those still ride in the seeds of
    /// [`shell_extra_env_seeds`] — and the line `unset`s it first thing, so
    /// it doesn't reach the agent.
    ///
    /// The line goes through `-c`, not stdin, because fish has no `-s` (it
    /// rejects `-ils` outright) and, given commands on stdin, reads them all
    /// to EOF before running any — the driver never closes stdin, so the
    /// agent would never start, and the shell would have swallowed its first
    /// requests besides. No `-i`: fish runs `config.fish` for `-c` anyway, and
    /// an interactive fish whose `exec` failed would sit at a prompt instead
    /// of exiting. Dropping `-i` has one cost: Hermit's fish hook is a
    /// `--on-variable PWD` function, which fires on a directory change in an
    /// interactive shell and so doesn't run before the exec here, where the
    /// shell starts in the project directory and never changes it. The agent
    /// itself is unaffected — the exec line names its binary by absolute path
    /// — so only the tools the agent spawns from the project (through
    /// `PATH`, without their own Hermit activation) are affected.
    Command {
        /// The arguments after the shell path: `-l -c <wrapper>`, or `-c
        /// <wrapper>` for a C shell (see [`C_SHELLS`]).
        args: Vec<String>,
        /// The variable the wrapper expands, and the exec line it holds, for
        /// the caller to put in the shell's starting environment. Named
        /// `__STAGED_EXEC_LINE` with the same collision-avoiding prefix
        /// scheme as [`shell_extra_env_seeds`].
        seed: (String, String),
    },
}

impl LoginShellExec {
    /// Decide by the basename of `shell` (see [`NON_POSIX_LOGIN_SHELLS`]).
    /// `extra_env` is the list the line was built from, so the exec-line
    /// seed's name can avoid every name in it.
    fn for_shell(shell: &Path, exec_line: &str, extra_env: &[(String, String)]) -> Self {
        let Some(name) =
            login_shell_basename(shell).filter(|name| NON_POSIX_LOGIN_SHELLS.contains(name))
        else {
            return Self::Stdin;
        };
        let seed_name = shell_exec_line_seed_name(extra_env);
        let line = format!("unset {seed_name}; {}", exec_line.trim_end_matches('\n'));
        let wrapper = format!("exec /bin/sh -c \"${seed_name}\"");
        let args = if C_SHELLS.contains(&name) {
            vec!["-c".to_string(), wrapper]
        } else {
            vec!["-l".to_string(), "-c".to_string(), wrapper]
        };
        Self::Command {
            args,
            seed: (seed_name, line),
        }
    }

    /// The arguments to spawn the shell with.
    fn args(&self) -> Vec<&str> {
        match self {
            Self::Stdin => vec!["-i", "-l", "-s"],
            Self::Command { args, .. } => args.iter().map(String::as_str).collect(),
        }
    }

    /// The variable to add to the shell's starting environment, if any.
    fn seed(&self) -> Option<(&str, &str)> {
        match self {
            Self::Stdin => None,
            Self::Command {
                seed: (name, line), ..
            } => Some((name, line)),
        }
    }

    /// For the spawn log: which path this shell took.
    fn describe(&self) -> &'static str {
        match self {
            Self::Stdin => "exec line on stdin",
            Self::Command { .. } => "non-POSIX shell, exec line through /bin/sh -c",
        }
    }
}

/// The name of the variable that carries the exec line to `/bin/sh` on the
/// [`LoginShellExec::Command`] path: `__STAGED_EXEC_LINE`, with an underscore
/// appended until no `extra_env` name starts with it, the scheme of
/// [`shell_extra_env_seeds`]. The value seeds are `__STAGED_EXTRA_ENV_<i>`,
/// which never start with this prefix, so the two can't collide either.
fn shell_exec_line_seed_name(extra_env: &[(String, String)]) -> String {
    let mut name = String::from("__STAGED_EXEC_LINE");
    while extra_env.iter().any(|(user, _)| user.starts_with(&name)) {
        name.push('_');
    }
    name
}

#[derive(Debug)]
pub(crate) struct AcpSpawnCommand {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<OsString>,
    pub(crate) uses_explicit_interpreter: bool,
}

pub(crate) fn acp_spawn_command(
    binary_path: &Path,
    acp_args: &[String],
    interpreter_env_snapshot: Option<&[(String, String)]>,
) -> AcpSpawnCommand {
    if let Some(interpreter) =
        env_shebang_interpreter_from_snapshot(binary_path, interpreter_env_snapshot)
    {
        let mut args = vec![binary_path.as_os_str().to_os_string()];
        args.extend(acp_args.iter().map(OsString::from));
        return AcpSpawnCommand {
            program: interpreter,
            args,
            uses_explicit_interpreter: true,
        };
    }

    AcpSpawnCommand {
        program: binary_path.to_path_buf(),
        args: acp_args.iter().map(OsString::from).collect(),
        uses_explicit_interpreter: false,
    }
}

fn resolve_spawn_working_dir(working_dir: &Path, is_remote: bool) -> PathBuf {
    // Remote ACP sessions proxy through `sq blox acp` and don't execute against
    // the local filesystem. Use a guaranteed-existing cwd when the recorded
    // local fallback path doesn't exist, otherwise spawn fails with ENOENT.
    if is_remote && !working_dir.is_dir() {
        return std::env::temp_dir();
    }
    working_dir.to_path_buf()
}

fn absolute_local_path(path: &Path) -> Result<PathBuf, String> {
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }

    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .map_err(|e| {
            format!(
                "Failed to resolve absolute ACP cwd for {}: {e}",
                path.display()
            )
        })
}

fn resolve_acp_working_dir(
    working_dir: &Path,
    is_remote: bool,
    remote_working_dir: Option<&Path>,
) -> Result<PathBuf, String> {
    if is_remote {
        let remote_dir = remote_working_dir.ok_or_else(|| {
            "Remote ACP sessions require an absolute remote working directory; could not resolve the workspace repo path"
                .to_string()
        })?;
        if !remote_dir.is_absolute() {
            return Err(format!(
                "Remote ACP working directory must be absolute, got {}",
                remote_dir.display()
            ));
        }
        return Ok(remote_dir.to_path_buf());
    }

    absolute_local_path(working_dir)
}

/// Result of one prompt turn — and, while teardown still follows every turn,
/// of the whole connection.
type SessionTurnResult = Result<AgentRunOutcome, String>;

/// A prompt turn queued onto a [`SessionConnection`].
struct QueuedSessionTurn {
    prompt: String,
    images: Vec<PromptImage>,
    /// The caller's ids for `images`, recorded with the user row when the
    /// connection persists it (see [`MessageWriter::record_user_message`]).
    attachment_ids: Vec<String>,
    /// Resolved by the connection task with the turn's outcome. `None` for a
    /// turn that did not come through [`SessionConnection::prompt`]: one the
    /// turn-control channel started (served out of a hold, or re-prompted
    /// after an interrupt). Its caller is answered through `control`, and its
    /// outcome belongs to whichever `prompt()` is still pending on the
    /// connection.
    reply: Option<oneshot::Sender<SessionTurnResult>>,
    /// The turn-control request this turn serves, if any. Answered once the
    /// turn is being sent; its presence also tells the session loop that the
    /// connection must persist the user message itself (see
    /// [`MessageWriter::record_user_message`]).
    control: Option<TurnControlReply>,
}

/// How a message reached the agent through [`TurnControlHandle::steer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerOutcome {
    /// The agent injected the message into its in-flight turn.
    Injected,
    /// No turn was in flight on the connection (it was holding for background
    /// work, or idle between turns), so the message was sent as a fresh
    /// `session/prompt` on the same connection instead.
    NewTurnStarted,
}

/// Why [`TurnControlHandle::steer`] did not deliver the message. The split
/// matters to the caller's fallback: a `Refused` steer is known not to have
/// reached the agent, so sending the same text again by another route cannot
/// double-deliver it; an `Unacknowledged` one may have — the bridge took the
/// frame and never answered — so the caller must not re-send blindly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerError {
    /// The agent did not answer the `_session/steering` request within
    /// `timeout` ([`STEER_ACK_TIMEOUT`]). Whether the message was injected is
    /// unknown; no user row was persisted for it, and an answer landing after
    /// this persists nothing either.
    Unacknowledged { timeout: Duration },
    /// The steer did not reach the agent's turn and the message was not
    /// delivered: the agent does not advertise steering, it answered anything
    /// but `injected` (`promptRequired`, `failed`, `startedNewTurn`), the
    /// request could not be built or sent, or the connection is gone.
    Refused(String),
}

impl std::fmt::Display for SteerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unacknowledged { timeout } => write!(
                f,
                "Agent did not answer the steer within {}s",
                timeout.as_secs()
            ),
            Self::Refused(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for SteerError {}

/// A request queued onto a [`SessionConnection`]'s turn-control channel by a
/// [`TurnControlHandle`]: a message that must reach the agent now, not after
/// the turn in flight ends.
enum TurnControlRequest {
    /// Inject into the in-flight turn via `_session/steering`.
    Steer {
        prompt: String,
        images: Vec<PromptImage>,
        attachment_ids: Vec<String>,
        reply: oneshot::Sender<Result<SteerOutcome, SteerError>>,
    },
    /// `session/cancel` the in-flight turn, then send the message as the next
    /// `session/prompt` on the same connection.
    Interrupt {
        prompt: String,
        images: Vec<PromptImage>,
        attachment_ids: Vec<String>,
        reply: oneshot::Sender<Result<(), String>>,
    },
}

impl TurnControlRequest {
    /// Serve the request as a fresh turn on this connection — the answer
    /// whenever nothing is in flight to steer or interrupt: a steer would come
    /// back `promptRequired` (or, from codex-acp, start a turn this client
    /// would not own), and an interrupt has nothing to cancel.
    fn into_turn(self) -> QueuedSessionTurn {
        let (prompt, images, attachment_ids, control) = match self {
            Self::Steer {
                prompt,
                images,
                attachment_ids,
                reply,
            } => (
                prompt,
                images,
                attachment_ids,
                TurnControlReply::Steer(reply),
            ),
            Self::Interrupt {
                prompt,
                images,
                attachment_ids,
                reply,
            } => (
                prompt,
                images,
                attachment_ids,
                TurnControlReply::Interrupt(reply),
            ),
        };
        QueuedSessionTurn {
            prompt,
            images,
            attachment_ids,
            reply: None,
            control: Some(control),
        }
    }

    fn reject(self, reason: String) {
        match self {
            Self::Steer { reply, .. } => {
                let _ = reply.send(Err(SteerError::Refused(reason)));
            }
            Self::Interrupt { reply, .. } => {
                let _ = reply.send(Err(reason));
            }
        }
    }
}

/// The reply half of a [`TurnControlRequest`] whose message became a
/// [`QueuedSessionTurn`] of its own.
enum TurnControlReply {
    Steer(oneshot::Sender<Result<SteerOutcome, SteerError>>),
    Interrupt(oneshot::Sender<Result<(), String>>),
}

impl TurnControlReply {
    /// Answer the caller: the message is going out as its own turn.
    fn turn_started(self) {
        match self {
            Self::Steer(reply) => {
                let _ = reply.send(Ok(SteerOutcome::NewTurnStarted));
            }
            Self::Interrupt(reply) => {
                let _ = reply.send(Ok(()));
            }
        }
    }

    /// Answer the caller: the message is not going out after all.
    fn reject(self, reason: String) {
        match self {
            Self::Steer(reply) => {
                let _ = reply.send(Err(SteerError::Refused(reason)));
            }
            Self::Interrupt(reply) => {
                let _ = reply.send(Err(reason));
            }
        }
    }
}

/// A per-task stop queued onto a [`SessionConnection`]'s hold-control channel,
/// served by the post-turn holding wait (see
/// [`SessionConnection::stop_async_task`]).
struct StopAsyncTaskRequest {
    /// The agent's task id (`asyncTaskId` on the wire).
    task_id: String,
    /// Resolved with the agent's `{stopped}` answer, or an error when the
    /// request could not be served (no hold to serve it, or the connection
    /// tore down first).
    reply: oneshot::Sender<Result<bool, String>>,
}

/// Cloneable, thread-safe handle for stopping one background task on a held
/// [`SessionConnection`] — the piece a client registers where its own
/// stop-task command can reach it (the connection itself lives on the
/// session's `LocalSet` thread and is busy serving the session).
#[derive(Clone)]
pub struct AsyncTaskStopHandle {
    hold_control_tx: mpsc::UnboundedSender<StopAsyncTaskRequest>,
    /// Whether the connection's post-turn holding wait is currently serving
    /// the hold-control channel. Nothing else ever drains it, so a request
    /// sent while this reads `false` would sit queued — pending, unanswered —
    /// until the next hold boundary or teardown; [`AsyncTaskStopHandle::stop`]
    /// rejects it immediately instead. Advisory: a request racing a hold
    /// boundary still lands in the queue and is answered by that boundary's
    /// rejection drain.
    hold_active: Arc<AtomicBool>,
}

impl AsyncTaskStopHandle {
    /// Stop one background task without cancelling the session. See
    /// [`SessionConnection::stop_async_task`] for the semantics.
    pub async fn stop(&self, task_id: &str) -> Result<bool, String> {
        if !self.hold_active.load(Ordering::Relaxed) {
            return Err("Async task stop not served: no background hold is active".to_string());
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        self.hold_control_tx
            .send(StopAsyncTaskRequest {
                task_id: task_id.to_string(),
                reply: reply_tx,
            })
            .map_err(|_| "ACP connection is no longer running".to_string())?;
        reply_rx
            .await
            .map_err(|_| "ACP connection closed before the task stop resolved".to_string())?
    }
}

/// Cloneable, thread-safe handle for delivering a message to a
/// [`SessionConnection`]'s agent *now* — into the turn in flight, or in place
/// of it — instead of queueing it for after the turn. Registered where a
/// client's own commands can reach it, like [`AsyncTaskStopHandle`].
#[derive(Clone)]
pub struct TurnControlHandle {
    turn_control_tx: mpsc::UnboundedSender<TurnControlRequest>,
    /// Cleared when the connection task tears down, so a request issued after
    /// the session settled fails fast instead of sitting queued.
    connection_alive: Arc<AtomicBool>,
}

impl TurnControlHandle {
    /// Inject a message into the agent's in-flight turn with the
    /// `_session/steering` extension; tool calls already running survive.
    ///
    /// `Ok(Injected)` means the agent took it into the live turn. With no turn
    /// in flight (the connection holding for background work, or idle) the
    /// message is sent as a fresh `session/prompt` on the same connection and
    /// the answer is `Ok(NewTurnStarted)`. [`SteerError::Refused`] when the
    /// agent does not advertise steering, answered anything but `injected`
    /// (`promptRequired` when the turn ended under the request, `failed`,
    /// `startedNewTurn`), or the connection is gone — the message did not
    /// reach the agent, and callers fall back to
    /// [`TurnControlHandle::interrupt_and_reprompt`] with the same text.
    /// [`SteerError::Unacknowledged`] when the agent did not answer within
    /// `STEER_ACK_TIMEOUT`: the bridge may still have injected the message,
    /// so callers must not re-send it by another route. The user message is
    /// persisted (see [`MessageWriter::record_user_message`], with
    /// `attachment_ids`) only on `Ok` — an answer that arrives after the
    /// timeout persists nothing.
    pub async fn steer(
        &self,
        prompt: &str,
        images: &[PromptImage],
        attachment_ids: &[String],
    ) -> Result<SteerOutcome, SteerError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send(TurnControlRequest::Steer {
            prompt: prompt.to_string(),
            images: images.to_vec(),
            attachment_ids: attachment_ids.to_vec(),
            reply: reply_tx,
        })
        .map_err(SteerError::Refused)?;
        reply_rx.await.map_err(|_| {
            SteerError::Refused("ACP connection closed before the steer resolved".to_string())
        })?
    }

    /// Cancel the agent's in-flight turn (`session/cancel`) and send the
    /// message as the next `session/prompt` on the same connection — the
    /// delivery that works with every ACP agent. The connection never settles
    /// in between: the `prompt()` future for the interrupted turn stays
    /// pending and resolves with the final turn's outcome, and nothing is
    /// torn down or respawned. With no turn in flight the message is simply
    /// sent as a fresh turn.
    ///
    /// Resolves once the new prompt is going out. `Err` if the agent did not
    /// acknowledge the cancel within `INTERRUPT_ACK_TIMEOUT` (the turn is
    /// then cancelled without a re-prompt), the session was stopped while
    /// the interrupt was pending (the stop wins; nothing is re-prompted), the
    /// cancel could not be sent (the turn keeps running), or the connection
    /// is gone. `attachment_ids` go onto the persisted user row.
    pub async fn interrupt_and_reprompt(
        &self,
        prompt: &str,
        images: &[PromptImage],
        attachment_ids: &[String],
    ) -> Result<(), String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send(TurnControlRequest::Interrupt {
            prompt: prompt.to_string(),
            images: images.to_vec(),
            attachment_ids: attachment_ids.to_vec(),
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_| "ACP connection closed before the interrupt resolved".to_string())?
    }

    /// Whether the connection behind this handle is still running. A request
    /// made while this is `false` fails fast; `true` is advisory — the
    /// connection can settle between the check and the request.
    pub fn is_connection_alive(&self) -> bool {
        self.connection_alive.load(Ordering::Relaxed)
    }

    /// Whether `other` reaches the same connection as this handle (clones of
    /// one connection's handle do; a re-connect on the same session hands out
    /// a different one).
    pub fn same_connection(&self, other: &Self) -> bool {
        self.turn_control_tx.same_channel(&other.turn_control_tx)
    }

    /// A handle to no connection: every request fails fast with the
    /// connection-gone error. For registries that need a placeholder and for
    /// tests of the plumbing around a handle.
    #[doc(hidden)]
    pub fn detached() -> Self {
        let (turn_control_tx, _) = mpsc::unbounded_channel();
        Self {
            turn_control_tx,
            connection_alive: Arc::new(AtomicBool::new(false)),
        }
    }

    /// A handle to a stand-in connection that answers every steer with
    /// `steer` and every interrupt with `interrupt`, and appends
    /// `"steer:<prompt>"` / `"interrupt:<prompt>"` to the returned log as the
    /// requests arrive (followed by `"attachments:<id,id>"` when the request
    /// carried attachment ids). For tests of the routing around a handle
    /// (steer first, interrupt on refusal) that must not stand up a real
    /// agent. Needs a tokio runtime: the stand-in is a task.
    #[doc(hidden)]
    pub fn scripted(
        steer: Result<SteerOutcome, SteerError>,
        interrupt: Result<(), String>,
    ) -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
        Self::scripted_connection(steer, interrupt, false, None)
    }

    /// [`Self::scripted`] whose connection reports itself gone right after it
    /// answers its first request — the connection that settles under the
    /// request. The stand-in keeps answering (every later request is logged
    /// and answered the same way), but [`Self::is_connection_alive`] reads
    /// `false` from the first answer on.
    #[doc(hidden)]
    pub fn scripted_then_gone(
        steer: Result<SteerOutcome, SteerError>,
        interrupt: Result<(), String>,
    ) -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
        Self::scripted_connection(steer, interrupt, true, None)
    }

    /// [`Self::scripted`] whose connection persists the message through
    /// `writer` before it answers `Ok`, in the order a real connection keeps
    /// (see [`MessageWriter::record_user_message`]): a steer answered `Ok`,
    /// or an interrupt answered `Ok`, records the user message and only then
    /// answers. A request answered `Err` records nothing. For tests of what
    /// a caller may read once it is told a message was delivered.
    #[doc(hidden)]
    pub fn scripted_recording(
        steer: Result<SteerOutcome, SteerError>,
        interrupt: Result<(), String>,
        writer: Arc<dyn MessageWriter>,
    ) -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
        Self::scripted_connection(steer, interrupt, false, Some(writer))
    }

    fn scripted_connection(
        steer: Result<SteerOutcome, SteerError>,
        interrupt: Result<(), String>,
        gone_after_first_answer: bool,
        writer: Option<Arc<dyn MessageWriter>>,
    ) -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
        let (turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let served = Arc::clone(&log);
        let connection_alive = Arc::new(AtomicBool::new(true));
        let alive = Arc::clone(&connection_alive);
        tokio::spawn(async move {
            while let Some(request) = turn_control_rx.recv().await {
                let (entry, attachment_ids): (String, Vec<String>) = match &request {
                    TurnControlRequest::Steer {
                        prompt,
                        attachment_ids,
                        ..
                    } => (format!("steer:{prompt}"), attachment_ids.clone()),
                    TurnControlRequest::Interrupt {
                        prompt,
                        attachment_ids,
                        ..
                    } => (format!("interrupt:{prompt}"), attachment_ids.clone()),
                };
                {
                    let mut served = served.lock().unwrap();
                    served.push(entry);
                    if !attachment_ids.is_empty() {
                        served.push(format!("attachments:{}", attachment_ids.join(",")));
                    }
                }
                if gone_after_first_answer {
                    alive.store(false, Ordering::Relaxed);
                }
                let (prompt, images, attachment_ids, answered_ok, answer) = match request {
                    TurnControlRequest::Steer {
                        prompt,
                        images,
                        attachment_ids,
                        reply,
                    } => (
                        prompt,
                        images,
                        attachment_ids,
                        steer.is_ok(),
                        TurnControlReply::Steer(reply),
                    ),
                    TurnControlRequest::Interrupt {
                        prompt,
                        images,
                        attachment_ids,
                        reply,
                    } => (
                        prompt,
                        images,
                        attachment_ids,
                        interrupt.is_ok(),
                        TurnControlReply::Interrupt(reply),
                    ),
                };
                if let Some(writer) = writer.as_ref().filter(|_| answered_ok) {
                    writer
                        .record_user_message(&prompt, &images, &attachment_ids)
                        .await;
                }
                match answer {
                    TurnControlReply::Steer(reply) => {
                        let _ = reply.send(steer.clone());
                    }
                    TurnControlReply::Interrupt(reply) => {
                        let _ = reply.send(interrupt.clone());
                    }
                }
            }
        });
        (
            Self {
                turn_control_tx,
                connection_alive,
            },
            log,
        )
    }

    fn send(&self, request: TurnControlRequest) -> Result<(), String> {
        if !self.connection_alive.load(Ordering::Relaxed) {
            return Err("ACP connection is no longer running".to_string());
        }
        self.turn_control_tx
            .send(request)
            .map_err(|_| "ACP connection is no longer running".to_string())
    }
}

/// A session-scoped connection to an ACP agent.
///
/// Owns the agent (bridge) child process and the JSON-RPC connection through
/// a background task spawned by [`AcpDriver::connect`], hoisting the
/// connection lifetime above individual prompt turns: turns are queued with
/// [`SessionConnection::prompt`] instead of each spawning its own process.
///
/// Without a [`BackgroundHoldConfig`] on the driver, the connection task
/// finalizes the writer and gracefully stops the child immediately after each
/// prompt resolves — the exact teardown ordering the old per-turn
/// [`AgentDriver::run`] had — so a connection serves a single turn. With one,
/// the connection *holds* after each completed turn (see
/// [`SessionLifetime::BackgroundHolding`]) so background shells' out-of-turn
/// continuations survive turn end; the [`SessionSettled`] event (via
/// [`SessionConnection::take_settled_receiver`]) marks actual teardown.
pub struct SessionConnection {
    prompt_tx: mpsc::UnboundedSender<QueuedSessionTurn>,
    /// Per-task stops queued for the post-turn holding wait (see
    /// [`SessionConnection::stop_async_task`]).
    hold_control_tx: mpsc::UnboundedSender<StopAsyncTaskRequest>,
    /// Set by the holding wait while it serves the hold-control channel; a
    /// stop issued outside that window is rejected immediately (see
    /// [`AsyncTaskStopHandle`]).
    hold_active: Arc<AtomicBool>,
    /// Messages for the turn in flight (see [`TurnControlHandle`]), served by
    /// the live turn, the holding wait, and the between-turns wait alike.
    turn_control_tx: mpsc::UnboundedSender<TurnControlRequest>,
    /// Cleared by the connection task at teardown (see [`TurnControlHandle`]).
    connection_alive: Arc<AtomicBool>,
    /// Handle to the connection task; awaited (once) to surface the session
    /// result when a turn's reply channel is dropped without an answer.
    connection_task: Option<tokio::task::JoinHandle<SessionTurnResult>>,
    /// Cached connection-task result so repeated callers see the same outcome.
    exit_result: Option<SessionTurnResult>,
    /// Receiver for the connection's one settled event; handed out (once) via
    /// [`SessionConnection::take_settled_receiver`].
    settled_rx: Option<oneshot::Receiver<SessionSettled>>,
    /// The connection's transport-loss evidence (see [`DetachHandle`]).
    transport: Arc<TransportMonitor>,
}

impl SessionConnection {
    /// Stop one background task, by id, without cancelling the session.
    ///
    /// Sends the typed asyncTasks extension's `_session/async_task/stop`
    /// request; the agent stops that task alone, publishes its terminal
    /// `stopped` state, and the hold then settles on its own quiescence path —
    /// a clean [`SessionSettleReason::Quiescent`] once the rest of the set
    /// drains, not a truncated wait. Contrast the session-level cancel, which
    /// stops the *wait* (and every task with it) and settles
    /// [`SessionSettleReason::HoldStopped`].
    ///
    /// Returns the agent's own `{stopped}` answer: `false` means the agent
    /// didn't stop it (unknown id, already terminal, or a stop already in
    /// flight). Requests are served only while the connection is holding for
    /// background work — the only window a client shows per-task stops. A
    /// stop issued while no hold is active is rejected immediately (never
    /// queued), and one still queued when a hold boundary passes is answered
    /// with an error rather than left to act on a later hold.
    pub async fn stop_async_task(&self, task_id: &str) -> Result<bool, String> {
        self.async_task_stop_handle().stop(task_id).await
    }

    /// A cloneable, thread-safe handle to [`SessionConnection::stop_async_task`],
    /// for callers that route the stop from another thread (a UI command).
    pub fn async_task_stop_handle(&self) -> AsyncTaskStopHandle {
        AsyncTaskStopHandle {
            hold_control_tx: self.hold_control_tx.clone(),
            hold_active: Arc::clone(&self.hold_active),
        }
    }

    /// A cloneable, thread-safe handle for delivering a message to the turn
    /// in flight ([`TurnControlHandle::steer`]) or in place of it
    /// ([`TurnControlHandle::interrupt_and_reprompt`]), for callers that
    /// route it from another thread (a UI command, an MCP tool).
    pub fn turn_control_handle(&self) -> TurnControlHandle {
        TurnControlHandle {
            turn_control_tx: self.turn_control_tx.clone(),
            connection_alive: Arc::clone(&self.connection_alive),
        }
    }

    /// A cloneable, thread-safe handle that abandons this connection while
    /// leaving a remote turn running on the workstation (see
    /// [`DetachHandle`]).
    pub fn detach_handle(&self) -> DetachHandle {
        DetachHandle::new(Arc::clone(&self.transport))
    }

    /// Take the receiver for the connection's [`SessionSettled`] event.
    ///
    /// The event fires exactly once, after the agent has been torn down.
    /// Callers that run post-completion work must await it rather than treat
    /// a resolved [`SessionConnection::prompt`] as terminal — under a
    /// background hold the prompt resolves while the connection is still
    /// alive. Returns `None` if the receiver was already taken.
    pub fn take_settled_receiver(&mut self) -> Option<oneshot::Receiver<SessionSettled>> {
        self.settled_rx.take()
    }

    /// Send one prompt turn and await its outcome.
    ///
    /// Without a background hold, the returned future resolves only after the
    /// connection task has torn the agent down (writer finalized, child
    /// stopped) — the same point at which the old per-turn
    /// [`AgentDriver::run`] returned, so callers can treat a resolved turn as
    /// fully settled. With a background hold, it resolves as soon as the
    /// turn's stop reason arrives while the connection holds for background
    /// work; teardown is signalled separately by the [`SessionSettled`]
    /// event.
    pub async fn prompt(
        &mut self,
        prompt: &str,
        images: &[PromptImage],
    ) -> Result<AgentRunOutcome, String> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let turn = QueuedSessionTurn {
            prompt: prompt.to_string(),
            images: images.to_vec(),
            attachment_ids: vec![],
            reply: Some(reply_tx),
            control: None,
        };
        if self.prompt_tx.send(turn).is_err() {
            // The connection task already exited (e.g. setup failed before
            // this turn was queued); its exit result is the turn result.
            return self.wait_for_exit().await;
        }
        match reply_rx.await {
            Ok(result) => result,
            // The task tore down without answering this turn (setup failure,
            // or cancellation before the turn was received).
            Err(_) => self.wait_for_exit().await,
        }
    }

    /// The connection of a session stopped while it waited to launch its
    /// agent (see [`setup_gate`]): nothing was spawned, and it settles
    /// cancelled at once, as a session stopped during setup does.
    ///
    /// Must be called from within a Tokio `LocalSet`, like
    /// [`AcpDriver::connect`].
    fn stopped_before_launch(writer: &Arc<dyn MessageWriter>) -> Self {
        // No receiver is kept for any of these: a prompt gets the task's
        // result, and the handles refuse at once (`connection_alive` and
        // `hold_active` are both off).
        let (prompt_tx, _) = mpsc::unbounded_channel();
        let (hold_control_tx, _) = mpsc::unbounded_channel();
        let (turn_control_tx, _) = mpsc::unbounded_channel();
        let (settled_tx, settled_rx) = oneshot::channel();
        let writer = Arc::clone(writer);
        let connection_task = tokio::task::spawn_local(async move {
            // What the connection task does at teardown, less the agent.
            writer.finalize().await;
            writer.wait_until_stored().await;
            let outcome = Ok(AgentRunOutcome::Cancelled);
            let _ = settled_tx.send(SessionSettled {
                outcome: outcome.clone(),
                reason: SessionSettleReason::Cancelled,
                transport_loss: None,
                cancel_unacknowledged: false,
                background_work_left: false,
                prompt_failed: false,
                setup_failure: None,
            });
            outcome
        });
        Self {
            prompt_tx,
            hold_control_tx,
            hold_active: Arc::new(AtomicBool::new(false)),
            turn_control_tx,
            connection_alive: Arc::new(AtomicBool::new(false)),
            connection_task: Some(connection_task),
            exit_result: None,
            settled_rx: Some(settled_rx),
            transport: TransportMonitor::new(),
        }
    }

    async fn wait_for_exit(&mut self) -> Result<AgentRunOutcome, String> {
        if self.exit_result.is_none() {
            let result = match self.connection_task.take() {
                Some(task) => task
                    .await
                    .unwrap_or_else(|e| Err(format!("ACP connection task failed: {e}"))),
                None => Err("ACP connection task result already consumed".to_string()),
            };
            self.exit_result = Some(result);
        }
        self.exit_result
            .clone()
            .expect("exit_result populated above")
    }
}

impl AcpDriver {
    /// Open a session-scoped connection to the agent.
    ///
    /// Spawns the agent child process and a connection task that owns both
    /// the child and the ACP connection for the life of the session. Prompt
    /// turns are then sent with [`SessionConnection::prompt`].
    ///
    /// A local agent is spawned only once the session is admitted to set up:
    /// a few sessions set up at a time and the rest wait here, outside their
    /// setup deadlines (see [`SetupGate`]). A session cancelled while it
    /// waits gets a connection that spawned nothing and settles cancelled.
    ///
    /// Must be called from within a Tokio `LocalSet`: the ACP connection uses
    /// `!Send` futures, and the connection task is spawned with
    /// [`tokio::task::spawn_local`].
    #[allow(clippy::too_many_arguments)]
    pub async fn connect(
        &self,
        session_id: &str,
        working_dir: &Path,
        store: &Arc<dyn Store>,
        writer: &Arc<dyn MessageWriter>,
        cancel_token: &CancellationToken,
        agent_session_id: Option<&str>,
        config_options: &[AcpSessionConfigOptionSelection],
        auth_selection: Option<&AcpAuthenticationSelection>,
    ) -> Result<SessionConnection, String> {
        self.open_connection(
            session_id,
            working_dir,
            store,
            writer,
            cancel_token,
            agent_session_id,
            config_options,
            auth_selection,
            None,
        )
        .await
    }

    /// Reattach to `turn` of a remote session, which an earlier connection
    /// prompted and was then gone before it ended, and wait for that turn to
    /// end.
    ///
    /// The session is loaded through the shared proxy (so `sq` attaches to
    /// the agent process still serving the turn) and the rest of the turn is
    /// recorded as it streams. It completes once bloxlet reports the agent
    /// process idle, and fails as remote agent lost (see
    /// [`is_remote_agent_lost_error`]) when that process is gone. Must be
    /// called from within a Tokio `LocalSet`, like [`Self::connect`].
    pub async fn reattach(
        &self,
        session_id: &str,
        working_dir: &Path,
        store: &Arc<dyn Store>,
        writer: &Arc<dyn MessageWriter>,
        cancel_token: &CancellationToken,
        turn: &ReattachTurn,
    ) -> Result<AgentRunOutcome, String> {
        self.reattach_detachable(
            session_id,
            working_dir,
            store,
            writer,
            cancel_token,
            turn,
            &|_| {},
        )
        .await
        .and_then(|settled| settled.outcome)
    }

    /// [`Self::reattach`], handing the connection's [`DetachHandle`] to
    /// `on_detach_handle` once it is up, so the caller can let go of the turn
    /// without cancelling it. A detach ends the reattach with an error and
    /// leaves the turn running on the agent.
    ///
    /// Returns how the connection settled, its outcome included, so a caller
    /// can tell a Stop the agent was sent from one it may never have had
    /// ([`SessionSettled::cancel_unacknowledged`]): stopped while still
    /// setting up, no `session/cancel` goes out, and one queued on a proxy
    /// already losing its transport may never be delivered. `Err` when no
    /// connection came up to settle.
    #[allow(clippy::too_many_arguments)]
    pub async fn reattach_detachable(
        &self,
        session_id: &str,
        working_dir: &Path,
        store: &Arc<dyn Store>,
        writer: &Arc<dyn MessageWriter>,
        cancel_token: &CancellationToken,
        turn: &ReattachTurn,
        on_detach_handle: &dyn Fn(DetachHandle),
    ) -> Result<SessionSettled, String> {
        if !self.is_remote {
            return Err("Only a remote session's turn can be reattached to".to_string());
        }
        let mut connection = self
            .open_connection(
                session_id,
                working_dir,
                store,
                writer,
                cancel_token,
                Some(&turn.agent_session_id),
                &[],
                None,
                Some(turn),
            )
            .await?;
        on_detach_handle(connection.detach_handle());
        let Some(settled) = connection.take_settled_receiver() else {
            return Err("The reattached connection has no settled event".to_string());
        };
        settled
            .await
            .map_err(|_| "The reattached connection ended without settling".to_string())
    }

    /// [`Self::connect`], or with `reattach` [`Self::reattach`]'s connection.
    #[allow(clippy::too_many_arguments)]
    async fn open_connection(
        &self,
        session_id: &str,
        working_dir: &Path,
        store: &Arc<dyn Store>,
        writer: &Arc<dyn MessageWriter>,
        cancel_token: &CancellationToken,
        agent_session_id: Option<&str>,
        config_options: &[AcpSessionConfigOptionSelection],
        auth_selection: Option<&AcpAuthenticationSelection>,
        reattach: Option<&ReattachTurn>,
    ) -> Result<SessionConnection, String> {
        // A local agent is launched only once the session has a setup slot
        // (see `setup_gate`), which it holds until its setup ends. Nothing is
        // spawned before that, and setup's deadlines are counted from after
        // the spawn, so the wait costs the session none of them. A session
        // stopped while it waits never launches an agent at all.
        let setup_slot = if self.is_remote {
            None
        } else {
            match self.setup_gate.admit(session_id, cancel_token).await {
                Some(slot) => Some(slot),
                None => return Ok(SessionConnection::stopped_before_launch(writer)),
            }
        };
        let spawn_working_dir = resolve_spawn_working_dir(working_dir, self.is_remote);
        let acp_working_dir = resolve_acp_working_dir(
            working_dir,
            self.is_remote,
            self.remote_working_dir.as_deref(),
        )?;
        // The local directory is only the proxy child's cwd; the agent itself
        // runs in the remote checkout. A branch that exists only on the
        // workstation (no local clone) has no such directory, which is the
        // expected case for remote-only projects rather than something to
        // warn about on every session start.
        if self.is_remote && spawn_working_dir.as_path() != working_dir {
            log::debug!(
                "Remote ACP spawn cwd missing ({}); falling back to {}",
                working_dir.display(),
                spawn_working_dir.display()
            );
        }

        // Local sessions need Hermit (and similar directory-based shell hooks)
        // to have activated before the agent binary runs, so the agent — and
        // every per-command shell it later spawns — resolves the same
        // toolchain as pipeline steps and git ops.
        //
        // The reliable way to get that is to apply a captured
        // interactive-login-shell env snapshot (`env_snapshot`, produced by the
        // caller's `ShellEnvCache` — the very snapshot pipeline steps and git
        // ops use) directly to the agent binary. That starting env is the
        // single determinant for everything the agent runs, so a Hermit-first
        // snapshot propagates into its per-command shells too. It also skips
        // the per-session shell spawn entirely.
        //
        // When no snapshot is supplied (remote sessions, or a caller whose
        // capture failed and left it no env to give) we fall back to the
        // older dance: spawn an interactive login shell with `-s` (stdin
        // mode) in the working directory with a clean environment. Its rc
        // files run inside the setup timeout on `initialize`, so a caller
        // whose capture *timed out* supplies another env rather than land
        // here. The shell initialises fully (`.zshrc` installs hooks),
        // `precmd` fires in the working directory (activating Hermit), then we
        // write an `exec <binary>` command to stdin. `exec` replaces the shell
        // with the agent binary so all subsequent stdin/stdout traffic is the
        // JSON-RPC protocol. This path is fragile (it depends on `precmd`
        // firing inside an attached interactive shell), which is exactly why
        // the snapshot path is preferred when available. A login shell known
        // not to be a POSIX shell (fish) gets the same exec line through a
        // fixed `-c` wrapper that runs it in `/bin/sh` — see `LoginShellExec`.
        let use_shell_spawn = self.launches_through_login_shell();
        let shell_spawn = use_shell_spawn.then(|| {
            let shell =
                PathBuf::from(std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".to_string()));
            // If the fallback shell's initialized PATH already provides an
            // env-shebang interpreter, keep it unchanged. Otherwise add the
            // agent bin dir only as an interpreter fallback, preserving broad
            // toolchain dirs behind project-managed PATH entries.
            let exec_line = shell_exec_line(
                &self.binary_path,
                &self.acp_args,
                self.interpreter_env_snapshot.as_deref(),
                &self.extra_env,
            );
            let exec = LoginShellExec::for_shell(&shell, &exec_line, &self.extra_env);
            (shell, exec_line, exec)
        });

        let mut cmd = if let Some((shell, exec_line, exec)) = &shell_spawn {
            // Logged before the spawn, names only (the line never carries
            // values): a shell that exits at EOF without exec'ing otherwise
            // shows up as an opaque early shutdown, with no record of which
            // shell was given what.
            log::info!(
                "Spawning {} through login shell {} ({}); exec line: {}",
                self.agent_label,
                shell.display(),
                exec.describe(),
                exec_line.trim_end()
            );
            let mut c = Command::new(shell);
            c.current_dir(&spawn_working_dir) // start in project dir so precmd sees hermit config
                .env_clear() // clean slate — shell init rebuilds the environment
                .env("HOME", std::env::var("HOME").unwrap_or_default())
                .env("USER", std::env::var("USER").unwrap_or_default())
                .env("SHELL", shell)
                .args(exec.args());
            c
        } else {
            let spawn_command = acp_spawn_command(
                &self.binary_path,
                &self.acp_args,
                self.interpreter_env_snapshot.as_deref(),
            );
            let mut c = Command::new(&spawn_command.program);
            c.args(&spawn_command.args).current_dir(&spawn_working_dir);
            if !self.is_remote {
                if let Some(ref snapshot) = self.env_snapshot {
                    // Local session with a captured env: start the agent from the
                    // Hermit-activated snapshot. env_clear first so nothing from
                    // Staged's own (possibly Homebrew-first) environment leaks in,
                    // then apply the captured vars — mirroring `ShellEnv::apply_to`.
                    c.env_clear();
                    let mut snapshot_path: Option<String> = None;
                    for (k, v) in snapshot {
                        if k == "PATH" {
                            snapshot_path = Some(v.clone());
                        }
                        c.env(k, v);
                    }
                    // Preserve the captured PATH unless an env-shebang launcher
                    // (for example `#!/usr/bin/env node`) cannot find its
                    // interpreter from the snapshot. Only then add the agent bin
                    // dir as a targeted fallback; broad toolchain dirs are appended
                    // so they cannot jump ahead of Hermit or other project-managed
                    // paths.
                    if !spawn_command.uses_explicit_interpreter {
                        let existing_path = snapshot_path.as_deref().unwrap_or_default();
                        if let Some(new_path) =
                            doctor::resolve::guarded_path_for_env_shebang_launcher(
                                &self.binary_path,
                                existing_path,
                            )
                        {
                            c.env("PATH", new_path);
                        }
                    }
                }
            }
            c
        };

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Pipe stderr and log it. Shell init failures (Hermit activation
            // errors, .zshrc syntax errors) and — crucially — a failed shebang
            // (`env: node: No such file or directory` when the agent binary's
            // interpreter isn't on PATH) all surface here. Without this the agent
            // dies before the `initialize` response and the only symptom is an
            // opaque "server shut down unexpectedly".
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        // Remote proxies lead a process group of their own, so a graceful
        // shutdown can send SIGINT to the whole group (`sq` and its children).
        //
        // Local agents lead a *session* of their own, with no controlling
        // terminal. Left on Staged's terminal, an interactive login shell
        // (the shell-spawn path's `$SHELL -i -l -s`, or one the agent starts
        // itself) makes itself the terminal's foreground process group, and
        // Staged's next log line or terminal read then gets it stopped with
        // SIGTTOU/SIGTTIN — the terminal shows `suspended (tty output)`.
        // `process_group(0)` alone is not enough: the shell is still on the
        // terminal, sees itself in the background and stops itself until
        // foregrounded. With no terminal at all it runs without job control,
        // and its rc files and precmd hooks (Hermit) still run.
        //
        // That takes away what the terminal did for us — SIGHUP when it
        // closes, SIGINT on Ctrl-C — so the agent's session is registered
        // with the agent reaper once spawned (see `agent_reaper`), which
        // stops it with everything it started however Staged exits.
        #[cfg(unix)]
        if self.is_remote {
            cmd.process_group(0);
        } else {
            // SAFETY: `setsid()` is async-signal-safe and touches nothing
            // else between fork and exec.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
        }
        // extra_env is applied last so per-session overrides always win: over
        // the captured snapshot (local direct-spawn path) and over the
        // inherited environment (remote spawns). On the shell-spawn path this
        // only seeds the shell's starting environment, which its rc files may
        // then overwrite, so `shell_exec_line` applies extra_env again on the
        // exec line, after the rc files have run.
        for (k, v) in &self.extra_env {
            cmd.env(k, v);
        }
        if use_shell_spawn {
            // The exec line copies the values across from these mangled
            // seeds rather than carrying them in its text, which the
            // interactive shell writes to the user's history file (see
            // `shell_exec_prefix`). The line unsets them before the exec.
            for (k, v) in shell_extra_env_seeds(&self.extra_env) {
                cmd.env(k, v);
            }
            // And, for a non-POSIX shell, the exec line itself (names only),
            // which the `-c` wrapper expands into `/bin/sh -c`.
            if let Some((name, line)) = shell_spawn.as_ref().and_then(|(_, _, exec)| exec.seed()) {
                cmd.env(name, line);
            }
        }
        let via_shell = shell_spawn
            .as_ref()
            .map(|(shell, _, exec)| {
                format!(", login shell: {} ({})", shell.display(), exec.describe())
            })
            .unwrap_or_default();
        let spawn_error = |e: std::io::Error| {
            format!(
                "Failed to spawn {} (binary: {}, cwd: {}{via_shell}): {e}",
                self.agent_label,
                self.binary_path.display(),
                spawn_working_dir.display()
            )
        };

        // Structural transport-loss evidence for this connection, and how a
        // `DetachHandle` lets go of it. Both stdout readers below record the
        // EOF as soon as they see it: the SDK sees it on this same thread only
        // after that task yields, so the signal is always in before any
        // request fails over it.
        let transport = TransportMonitor::new();
        let stdout_transport = Arc::clone(&transport);
        if self.shares_remote_process() {
            transport.mark_shared_process();
        }

        // `child_exited` fires when the agent process is observed to be gone
        // (stderr EOF). The post-turn holding wait keys its involuntary-exit
        // trigger off this: a dead bridge otherwise looks identical to a quiet
        // one, and the hold would burn its full cap waiting on a process that
        // can never report its background tasks again.
        let (agent_process, child_exited, outgoing_writer, incoming_reader): (
            AgentProcess,
            CancellationToken,
            Box<dyn tokio::io::AsyncWrite + Send + Unpin>,
            Box<dyn tokio::io::AsyncRead + Send + Unpin>,
        ) = if self.is_remote {
            // `sq blox acp` attaches every connection with the same argv to
            // one workstation process: the argv names the Staged session
            // where the agent allows it (see `blox_acp_command`), so that is
            // this session's own process, and otherwise Blox's shared one.
            // Connections with the same argv share one proxy that stops only
            // when the last of them is done, and its output is routed so
            // only this session's frames reach this connection.
            //
            // A reattach to this session's own process gets the turn's frames
            // from the moment the proxy connects, ahead of the `session/load`
            // that would claim them: routed here from the start, they wait at
            // the own-session gate and go through the catch-up with the
            // replay, instead of being dropped as nobody's — losing a
            // `tool_call` the replay may not hold yet, and leaving its later
            // updates without a call to land on.
            let owns = self.reattach_session_claim(reattach);
            let (lease, streams) = remote_process::attach(cmd, &self.agent_label, owns)
                .await
                .map_err(spawn_error)?;
            let exited = lease.exited().clone();
            // A detach lets go of this session's lease without cancelling its
            // turn, and stops the proxy without SIGINT if nobody else holds it.
            transport.arm_lease(lease.detacher());
            // The routed stream ending is this connection's stdout EOF.
            let incoming = relay_routed_stream(streams.incoming, move || {
                stdout_transport.signal(TransportSignal::StdoutClosed)
            });
            (
                AgentProcess::Remote(lease),
                exited,
                Box::new(streams.outgoing),
                Box::new(incoming),
            )
        } else {
            let mut child = cmd.spawn().map_err(spawn_error)?;
            // Registered before anything can fail, so an early return still
            // takes the agent's whole session with it (see `AgentGroup`'s
            // drop), not just its pid (`kill_on_drop`).
            let group = AgentGroup::local(child.id());
            log::info!(
                "Spawned {} for session {session_id}: pid {}{via_shell}",
                self.agent_label,
                child
                    .id()
                    .map_or_else(|| "unknown".to_string(), |pid| pid.to_string())
            );
            let child_exited = CancellationToken::new();
            if let (Some(observer), Some(pid)) = (&self.agent_process_observer, child.id()) {
                observe_agent_process(observer, pid, &child_exited);
            }
            if let Some(stderr) = child.stderr.take() {
                spawn_stderr_reader(
                    stderr,
                    self.agent_label.clone(),
                    session_id.to_string(),
                    child_exited.clone(),
                    Arc::clone(&transport),
                );
            }

            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "Failed to get stdin".to_string())?;

            // For the shell-spawn fallback through a POSIX shell, write the exec
            // command to stdin. By the time the shell reads from stdin, init is
            // complete and `precmd` has fired in the working directory
            // (activating Hermit). `exec` replaces the shell with the agent
            // binary — from this point on, stdin belongs to the agent's JSON-RPC
            // transport. A non-POSIX shell already has the line as its `-c`
            // argument and never reads stdin, and when a snapshot was applied
            // the agent binary is already the child process, so in both cases
            // there is nothing to write.
            if let Some((_, exec_line, LoginShellExec::Stdin)) = &shell_spawn {
                stdin
                    .write_all(exec_line.as_bytes())
                    .await
                    .map_err(|e| format!("Failed to write exec command to shell stdin: {e}"))?;
                stdin
                    .flush()
                    .await
                    .map_err(|e| format!("Failed to flush shell stdin: {e}"))?;
            }
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "Failed to get stdout".to_string())?;
            let incoming = normalized_stdout(stdout, false, Arc::clone(&transport));
            (
                AgentProcess::Local(child, group),
                child_exited,
                Box::new(stdin),
                incoming,
            )
        };
        let reattached_turn = match (&agent_process, reattach) {
            (AgentProcess::Remote(lease), Some(turn)) => {
                Some(lease.reattached_turn(turn).ok_or_else(|| {
                    "This remote agent's workspace is unknown, so its turn cannot be reattached to"
                        .to_string()
                })?)
            }
            _ => None,
        };
        let stdin_compat = outgoing_writer.compat_write();
        let stdout_compat = incoming_reader.compat();

        let is_resuming = agent_session_id.is_some();
        let replay_boundaries = if is_resuming {
            store.get_session_replay_boundaries(session_id)
        } else {
            Ok(vec![])
        };
        let handler = match (reattach, replay_boundaries) {
            // A reattached turn went on while no connection was attached, so
            // its replay can hold what the transcript lacks — a tool call that
            // finished meanwhile included, whose ending nothing live re-sends.
            // It catches up as an attach does (see `HandlerPhase::CatchingUp`):
            // only what is new is recorded, and a stored call still running is
            // settled from the replay. Unless the transcript can't be read,
            // when that would record the whole replay again.
            (Some(_), Ok(stored)) => AcpNotificationHandler::new(
                Arc::clone(writer),
                false,
                Vec::new(),
                cancel_token.clone(),
            )
            .catching_up(&stored),
            (_, replay_boundaries) => AcpNotificationHandler::new(
                Arc::clone(writer),
                is_resuming,
                replay_boundaries.unwrap_or_else(|e| {
                    log::warn!("Failed to load session replay boundaries: {e}");
                    vec![]
                }),
                cancel_token.clone(),
            ),
        };
        let handler = Arc::new(
            handler
                // Only a held connection can be asked for permission out-of-turn;
                // without a hold the policy is unreachable.
                .with_out_of_turn_permissions(
                    self.background_hold
                        .as_ref()
                        .map(|hold| hold.out_of_turn_permissions)
                        .unwrap_or_default(),
                )
                .with_transport_monitor(Arc::clone(&transport)),
        );
        let byte_streams = ByteStreams::new(stdin_compat, stdout_compat);

        let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<QueuedSessionTurn>();
        let (hold_control_tx, mut hold_control_rx) =
            mpsc::unbounded_channel::<StopAsyncTaskRequest>();
        let hold_active = Arc::new(AtomicBool::new(false));
        let hold_active_for_task = Arc::clone(&hold_active);
        let (turn_control_tx, mut turn_control_rx) =
            mpsc::unbounded_channel::<TurnControlRequest>();
        let connection_alive = Arc::new(AtomicBool::new(true));
        let connection_alive_for_task = Arc::clone(&connection_alive);
        let (settled_tx, settled_rx) = oneshot::channel::<SessionSettled>();

        // Owned copies for the connection task — its lifetime is the
        // session's, not this call's, so it cannot borrow from `self` or the
        // arguments.
        let store = Arc::clone(store);
        let writer = Arc::clone(writer);
        let cancel_token = cancel_token.clone();
        let our_session_id = session_id.to_string();
        let acp_session_id = agent_session_id.map(str::to_string);
        let config_options = config_options.to_vec();
        let auth_selection = auth_selection.cloned();
        let mcp_servers = self.mcp_servers.clone();
        let agent_label = self.agent_label.clone();
        let steering_disabled = self.steering_disabled;
        let unattended_session_mode = self.unattended_session_mode.clone();
        let additional_directories = self.additional_directories.clone();
        let background_hold = self.background_hold.clone();
        let background_hold_observer = self.background_hold_observer.clone();
        let setup_step_timeout = self.setup_step_timeout;
        let connection_transport = Arc::clone(&transport);

        let connection_task = tokio::task::spawn_local(async move {
            let transport = connection_transport;
            // Whether `run_acp_session` returned on its own, as opposed to
            // the SDK ending the connection under it (see
            // [`TransportMonitor::verdict`]).
            let session_returned = std::cell::Cell::new(false);
            // Reply sender for the turn in flight, stashed by the session
            // loop. The outcome is delivered only after finalize() +
            // release() below, so `SessionConnection::prompt` resumes
            // with the child already stopped — the old per-turn ordering.
            let pending_reply: RefCell<Option<oneshot::Sender<SessionTurnResult>>> =
                RefCell::new(None);
            // Set by `run_acp_session` when setup fails in a way the caller
            // can start over from, while it still holds the error unwrapped.
            let setup_failure: Cell<Option<SetupFailure>> = Cell::new(None);
            let protocol_result: Result<_, String> = staged_client(&handler)
                .connect_with(byte_streams, async |connection| {
                    let result = run_acp_session(
                        &connection,
                        &acp_working_dir,
                        &store,
                        &our_session_id,
                        acp_session_id.as_deref(),
                        &config_options,
                        &handler,
                        &mcp_servers,
                        &agent_label,
                        &cancel_token,
                        auth_selection.as_ref(),
                        background_hold.as_ref(),
                        background_hold_observer.as_ref(),
                        steering_disabled,
                        unattended_session_mode.as_deref(),
                        &additional_directories,
                        &child_exited,
                        &mut prompt_rx,
                        &mut hold_control_rx,
                        &mut turn_control_rx,
                        &hold_active_for_task,
                        &pending_reply,
                        reattached_turn,
                        setup_step_timeout,
                        setup_slot,
                        &setup_failure,
                    )
                    .await;
                    session_returned.set(true);
                    result.map_err(agent_client_protocol::util::internal_error)
                })
                .await
                .map_err(|e| format!("ACP protocol failed: {e:?}"));
            // A remote agent lost under the session ends its connection with
            // whatever error the ended stream produced; report the loss. A
            // session cut off for falling behind the agent's output reports
            // that instead: it is why its stream ended, even if the agent was
            // lost afterwards. An error the agent answered the prompt with
            // stands either way: it came over a live transport, and a proxy
            // that exits right behind it can have its loss recorded before
            // this reads it.
            let answered_error = transport.answered_error();
            let protocol_result = match (
                protocol_result,
                agent_process.cut_off(),
                agent_process.loss(),
            ) {
                (Err(error), Some(cause), _) if !cancel_token.is_cancelled() && !answered_error => {
                    log::warn!(
                        "Session {our_session_id}: cut off from the remote agent ({cause}); \
                         its connection ended with: {error}"
                    );
                    Err(format!("{REMOTE_SESSION_CUT_OFF_PREFIX}{cause}"))
                }
                (Err(error), None, Some(loss))
                    if !cancel_token.is_cancelled() && !answered_error =>
                {
                    let RemoteLoss {
                        cause,
                        agent_may_survive,
                    } = loss;
                    log::warn!(
                        "Session {our_session_id}: {} ({cause}); its connection ended \
                         with: {error}",
                        if agent_may_survive {
                            "lost its connection to the remote agent"
                        } else {
                            "remote agent lost"
                        }
                    );
                    let prefix = if agent_may_survive {
                        REMOTE_AGENT_DETACHED_PREFIX
                    } else {
                        REMOTE_AGENT_LOST_PREFIX
                    };
                    Err(format!("{prefix}{cause}"))
                }
                (result, _, _) => result,
            };

            // Nothing serves the turn-control channel past this point: fail
            // new requests fast at the handle and answer any already queued.
            connection_alive_for_task.store(false, Ordering::Relaxed);
            reject_queued_turn_control_requests(&mut turn_control_rx, "the ACP connection closed");

            writer.finalize().await;
            // Disarms the detach handle before the agent can be let go of. A
            // detached connection's, or a shared process's, proxy is stopped
            // without SIGINT, so remote turns keep running.
            agent_process.release(&transport).await;
            // After the agent is let go of, so a slow store does not keep it
            // running; before the settle, so whoever sees the connection end
            // reads the whole transcript.
            writer.wait_until_stored().await;

            let transport_loss = transport.verdict(
                session_returned.get(),
                protocol_result.as_ref().err().map(String::as_str),
            );
            let (result, settle_reason) = match protocol_result {
                Ok((outcome, reason)) => (Ok(outcome), reason),
                Err(e) if cancel_token.is_cancelled() => {
                    log::info!("Session {our_session_id} cancelled during ACP teardown: {e}");
                    (
                        Ok(AgentRunOutcome::Cancelled),
                        SessionSettleReason::Cancelled,
                    )
                }
                // Detached on purpose: only a prompt in flight leaves anything
                // running remotely. Before one, the session simply stopped.
                Err(e) if transport.detach_requested() => {
                    if transport_loss.is_some_and(|loss| loss.phase == TransportLossPhase::Turn) {
                        log::info!(
                            "Session {our_session_id} detached with its turn in flight: {e}"
                        );
                        (
                            Err(format!("Detached with the turn still in flight ({e})")),
                            SessionSettleReason::Detached,
                        )
                    } else {
                        log::info!("Session {our_session_id} detached before its turn: {e}");
                        (
                            Ok(AgentRunOutcome::Cancelled),
                            SessionSettleReason::Cancelled,
                        )
                    }
                }
                Err(e) => (Err(e), SessionSettleReason::Failed),
            };

            // The settled event marks actual teardown: finalize() and
            // release() have run, so post-completion work keyed off it
            // cannot race still-live background continuations.
            let _ = settled_tx.send(SessionSettled {
                outcome: result.clone(),
                reason: settle_reason,
                transport_loss,
                cancel_unacknowledged: transport.cancel_unacknowledged(),
                background_work_left: transport.background_work_left(),
                prompt_failed: transport.answered_error(),
                setup_failure: match settle_reason {
                    SessionSettleReason::Failed => setup_failure.get(),
                    _ => None,
                },
            });

            if let Some(reply) = pending_reply.borrow_mut().take() {
                // The caller may have dropped its prompt() future; the result
                // still comes back through the task handle. (Under a
                // background hold a completed turn's reply was already
                // resolved at hold entry, leaving nothing stashed here.)
                let _ = reply.send(result.clone());
            }

            result
        });

        Ok(SessionConnection {
            prompt_tx,
            hold_control_tx,
            hold_active,
            turn_control_tx,
            connection_alive,
            connection_task: Some(connection_task),
            exit_result: None,
            settled_rx: Some(settled_rx),
            transport,
        })
    }
}

#[async_trait(?Send)]
impl AgentDriver for AcpDriver {
    async fn run(
        &self,
        session_id: &str,
        prompt: &str,
        images: &[PromptImage],
        working_dir: &Path,
        store: &Arc<dyn Store>,
        writer: &Arc<dyn MessageWriter>,
        cancel_token: &CancellationToken,
        agent_session_id: Option<&str>,
        config_options: &[AcpSessionConfigOptionSelection],
        auth_selection: Option<&AcpAuthenticationSelection>,
    ) -> Result<AgentRunOutcome, String> {
        let mut connection = self
            .connect(
                session_id,
                working_dir,
                store,
                writer,
                cancel_token,
                agent_session_id,
                config_options,
                auth_selection,
            )
            .await?;
        let settled_rx = connection.take_settled_receiver();
        let turn_result = connection.prompt(prompt, images).await;
        // One-shot semantics: wait for the connection to settle (a no-op
        // without a background hold, where the settled event fires with the
        // turn's own outcome right before the prompt resolves) so the agent
        // is fully torn down when run() returns.
        match settled_rx {
            Some(rx) => match rx.await {
                Ok(settled) => settled.fold_turn_result(turn_result),
                // The connection task died without settling; the turn result
                // is the best information available.
                Err(_) => turn_result,
            },
            None => turn_result,
        }
    }
}

/// The agent process behind one session's connection.
enum AgentProcess {
    /// A local agent this session spawned and owns, and the session it
    /// leads.
    Local(tokio::process::Child, AgentGroup),
    /// This session's lease on a remote agent proxy other sessions may share.
    Remote(remote_process::RemoteProcessLease),
}

impl AgentProcess {
    /// How the remote agent was lost under this session, if it was.
    fn loss(&self) -> Option<RemoteLoss> {
        match self {
            Self::Local(..) => None,
            Self::Remote(lease) => lease.loss(),
        }
    }

    /// Why this session was cut off from a remote agent it fell behind, if
    /// it was.
    fn cut_off(&self) -> Option<String> {
        match self {
            Self::Local(..) => None,
            Self::Remote(lease) => lease.cut_off(),
        }
    }

    /// Stop a local agent; detach from a remote one, which stops only once no
    /// other session is attached. First disarms `transport`'s detach handle.
    /// A detached or shared remote process is never sent SIGINT, which would
    /// stop a process `sq` started along with every turn on it (see
    /// [`TransportMonitor::spares_proxy`]); a detach also already let go of
    /// the lease leaving its turn running (see [`DetachHandle`]).
    async fn release(self, transport: &TransportMonitor) {
        transport.begin_teardown();
        match self {
            Self::Local(mut child, mut group) => group.stop(&mut child, LOCAL_STOP_GRACE).await,
            Self::Remote(lease) => {
                if transport.spares_proxy() {
                    lease.never_interrupt();
                }
                lease.release().await
            }
        }
    }
}

/// Copy a routed client stream into a pipe for the connection, calling
/// `on_eof` once the routed stream ends (or fails to read) — the remote
/// equivalent of the proxy's stdout closing. The connection going away first
/// (a failed write) is a normal end, not a lost transport, so it calls
/// nothing.
fn relay_routed_stream<R>(mut routed: R, on_eof: impl FnOnce() + 'static) -> tokio::io::DuplexStream
where
    R: tokio::io::AsyncRead + Unpin + 'static,
{
    use tokio::io::AsyncReadExt;
    let (mut relay_writer, relay_reader) = tokio::io::duplex(64 * 1024);
    tokio::task::spawn_local(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let read = match routed.read(&mut buf).await {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) => {
                    log::warn!("Failed to read the routed remote ACP stream: {error}");
                    break;
                }
            };
            if relay_writer.write_all(&buf[..read]).await.is_err() {
                return;
            }
        }
        on_eof();
        // Dropping the writer now hands the EOF on to the connection.
        drop(relay_writer);
    });
    relay_reader
}

/// How long a remote proxy's `sq` wrapper gets to exit after SIGINT before
/// its whole process group is SIGKILLed.
const GRACEFUL_STOP_GRACE: Duration = Duration::from_secs(5);

/// How long a local agent and everything it started get to exit after
/// SIGTERM before they are SIGKILLed (see [`AgentGroup::stop`]). Short: the
/// session is over, and a quit waits on it inside its own small budget.
const LOCAL_STOP_GRACE: Duration = Duration::from_secs(1);

/// Gracefully stop the ACP child process.
///
/// For remote proxies (spawned with `process_group(0)`), sends SIGINT to the
/// process group so the proxy and its children can run cleanup, waits up to
/// [`GRACEFUL_STOP_GRACE`] for the wrapper to exit, then SIGKILLs the *whole
/// group* unconditionally. Killing only the wrapper pid is not enough, and
/// neither is trusting the wrapper's exit: `sq blox acp` wraps a
/// `blox.exoskeleton` child, and a child that cannot act on the SIGINT
/// (frozen, or blocked on a dead socket) would otherwise be orphaned alive —
/// a stopped orphan is even SIGCONTed by the kernel once its group loses its
/// last running member — and could go on relaying whatever was queued for
/// the workstation after Staged has finished with the session.
///
/// A local agent is stopped by its [`AgentGroup`] instead; given one here,
/// only its pid is killed.
async fn graceful_stop(child: &mut tokio::process::Child, is_remote: bool) {
    graceful_stop_with_grace(child, is_remote, GRACEFUL_STOP_GRACE).await
}

/// [`graceful_stop`] with the SIGINT grace period as a parameter (tests).
async fn graceful_stop_with_grace(
    child: &mut tokio::process::Child,
    is_remote: bool,
    grace: Duration,
) {
    #[cfg(unix)]
    if is_remote {
        let Some(pid) = child.id() else {
            return;
        };
        let Ok(pid) = i32::try_from(pid) else {
            let _ = child.kill().await;
            return;
        };
        // Negative pid: the process group `sq` leads, so the blox proxy it
        // spawned gets every signal too.
        let group = Pid::from_raw(-pid);
        if signal::kill(group, Signal::SIGINT).is_ok() {
            let _ = tokio::time::timeout(grace, child.wait()).await;
        }
        // Always SIGKILL the group, even when the wrapper honoured the
        // SIGINT and exited within the grace: `sq` exiting says nothing
        // about its `blox.exoskeleton` child. SIGKILL reaches a stopped
        // process too. An already-empty group answers ESRCH, which is the
        // expected outcome and not worth more than a trace; the pgid cannot
        // be reused while any member is alive.
        if let Err(e) = signal::kill(group, Signal::SIGKILL) {
            log::trace!("SIGKILL of remote proxy process group {pid}: {e}");
        }
    }
    let _ = child.kill().await;
}

#[derive(Debug, PartialEq, Eq)]
enum RemoteLineOutcome {
    Emit(String),
    Pending,
    Dropped,
}

fn sanitize_remote_acp_chunk(chunk: &str) -> String {
    chunk
        .chars()
        .filter(|ch| *ch != '\0' && *ch != '\u{1e}')
        .collect()
}

fn decode_remote_acp_line(raw_line: &[u8]) -> (String, bool) {
    let mut decoded = String::with_capacity(raw_line.len());
    let mut had_invalid_utf8 = false;
    let mut cursor = raw_line;

    while !cursor.is_empty() {
        match std::str::from_utf8(cursor) {
            Ok(valid) => {
                decoded.push_str(valid);
                break;
            }
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if valid_up_to > 0 {
                    if let Ok(valid) = std::str::from_utf8(&cursor[..valid_up_to]) {
                        decoded.push_str(valid);
                    }
                }

                had_invalid_utf8 = true;
                cursor = if let Some(invalid_len) = error.error_len() {
                    &cursor[valid_up_to + invalid_len..]
                } else {
                    // Incomplete sequence at EOF, which cannot be recovered.
                    break;
                };
            }
        }
    }

    (decoded, had_invalid_utf8)
}

fn consume_remote_acp_line(pending: &mut String, raw_line: &str) -> RemoteLineOutcome {
    let line = raw_line.trim_end_matches(['\r', '\n']);
    if line.is_empty() {
        return RemoteLineOutcome::Pending;
    }

    let chunk = sanitize_remote_acp_chunk(line);
    if chunk.is_empty() {
        return RemoteLineOutcome::Pending;
    }

    pending.push_str(&chunk);

    match serde_json::from_str::<serde_json::Value>(pending) {
        Ok(_) => RemoteLineOutcome::Emit(std::mem::take(pending)),
        Err(error) if error.is_eof() => {
            if pending.len() > REMOTE_ACP_MAX_PENDING_LINE_BYTES {
                pending.clear();
                RemoteLineOutcome::Dropped
            } else {
                RemoteLineOutcome::Pending
            }
        }
        Err(_) => {
            // Recovery path: pending may contain stale/corrupted bytes. If the
            // current chunk is a standalone JSON payload, emit it and reset.
            match serde_json::from_str::<serde_json::Value>(&chunk) {
                Ok(_) => {
                    pending.clear();
                    RemoteLineOutcome::Emit(chunk)
                }
                Err(chunk_error) if chunk_error.is_eof() => {
                    pending.clear();
                    pending.push_str(&chunk);
                    if pending.len() > REMOTE_ACP_MAX_PENDING_LINE_BYTES {
                        pending.clear();
                        RemoteLineOutcome::Dropped
                    } else {
                        RemoteLineOutcome::Pending
                    }
                }
                Err(_) => {
                    pending.clear();
                    RemoteLineOutcome::Dropped
                }
            }
        }
    }
}

fn remote_acp_segments(decoded_line: &str) -> impl Iterator<Item = &str> {
    // `sq blox acp` can emit JSON Text Sequences where records are delimited by
    // U+001E (record separator). Keep line-based handling for normal JSON-RPC
    // output, but split RS-delimited frames so concatenated messages are not
    // treated as malformed JSON.
    decoded_line
        .split('\u{1e}')
        .filter(|segment| !segment.trim().is_empty())
}

async fn normalize_remote_acp_stdout<R: tokio::io::AsyncRead + Unpin>(
    stdout: R,
    mut emit: impl FnMut(String),
) -> Result<(), std::io::Error> {
    let mut reader = BufReader::new(stdout);
    let mut raw_line = Vec::new();
    let mut pending = String::new();

    loop {
        raw_line.clear();
        let bytes_read = reader.read_until(b'\n', &mut raw_line).await?;
        if bytes_read == 0 {
            break;
        }

        let (decoded_line, had_invalid_utf8) = decode_remote_acp_line(&raw_line);
        if had_invalid_utf8 {
            log::warn!("Dropped invalid UTF-8 bytes from remote ACP stdout");
        }

        for segment in remote_acp_segments(&decoded_line) {
            match consume_remote_acp_line(&mut pending, segment) {
                RemoteLineOutcome::Emit(line) => emit(line),
                RemoteLineOutcome::Pending => {}
                RemoteLineOutcome::Dropped => {
                    if !segment.trim().is_empty() {
                        log::warn!("Dropped malformed ACP proxy output line");
                    }
                }
            }
        }
    }

    if !pending.is_empty() {
        log::warn!("Dropped incomplete ACP proxy output at EOF");
    }

    Ok(())
}

/// Filter local ACP stdout, forwarding only valid JSON lines.
///
/// Local shell initialization (`.zshrc`, Hermit activation, plugin banners)
/// may write non-JSON text to stdout before `exec` replaces the shell with
/// the agent binary. This function reads lines from the child's stdout and
/// only forwards those that parse as valid JSON, discarding everything else.
async fn normalize_local_acp_stdout<R: tokio::io::AsyncRead + Unpin>(
    stdout: R,
    mut writer: tokio::io::DuplexStream,
) -> Result<(), std::io::Error> {
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();

    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line).await?;
        if bytes_read == 0 {
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if serde_json::from_str::<serde_json::Value>(trimmed).is_ok() {
            writer.write_all(trimmed.as_bytes()).await?;
            writer.write_all(b"\n").await?;
        } else {
            log::debug!("Dropped non-JSON line from local ACP stdout: {trimmed}");
        }
    }

    writer.shutdown().await
}

// =============================================================================
// ACP notification handler — phase-based replay-sync state machine
// =============================================================================

/// The current phase of the notification handler during session resumption.
enum HandlerPhase {
    /// Accumulating replay notifications and matching against DB messages.
    Replaying(ReplayBuffer),
    /// Replay detected as complete; waiting for prompt to be sent.
    /// All notifications are dropped; tool-call IDs are recorded.
    WaitingForPrompt {
        replayed_tool_call_ids: HashSet<String>,
    },
    /// Prompt has been sent; forwarding live notifications to the writer.
    Live {
        replayed_tool_call_ids: HashSet<String>,
        /// ACP message id of the text this turn is streaming, kept so a
        /// following continuation can be forced onto a *different* boundary.
        message_id: Option<String>,
        /// A background continuation was still open when this turn started
        /// (the user prompted during the hold). The first thing this turn
        /// records must close that record first, or the continuation's text
        /// would be absorbed into this turn's message.
        close_open_record: bool,
    },
    /// The prompt resolved but the connection is held open for background work
    /// ([`SessionLifetime::BackgroundHolding`]). Notifications still arrive —
    /// out-of-turn continuations stream as ordinary `session/update`s — and are
    /// recorded as a separate, attributed continuation record.
    BackgroundHolding {
        replayed_tool_call_ids: HashSet<String>,
        /// ACP message id the finished turn last streamed into.
        turn_message_id: Option<String>,
        /// The continuation record, opened by the first out-of-turn update.
        continuation: Option<ContinuationRecord>,
    },
    /// An attach ([`AcpDriver::attach`]) for the life of its connection: no
    /// prompt of its own, only a replay and a turn it catches up on, recorded
    /// past what the transcript already holds (see [`catch_up`]).
    CatchingUp(Box<catch_up::CatchUpLedger>),
}

/// One background continuation: everything an out-of-turn burst records
/// between the turn that preceded it and whatever comes next.
///
/// Its whole job is to be a boundary. Text is stamped with a message id that
/// is *not* the finished turn's, and every row carries the continuation origin
/// tag, so neither the replay projection nor the UI can fold a continuation
/// into a turn it does not belong to.
struct ContinuationRecord {
    /// Origin tag persisted on every row of this record.
    origin: String,
    /// Message-id boundary for this record's text, decided by the first
    /// out-of-turn text chunk (see [`ContinuationRecord::text_message_id`]).
    message_id: Option<String>,
    /// Whether [`ContinuationRecord::message_id`] was synthesized because the
    /// provider's chunks carried no usable id of their own. A synthesized id
    /// is kept for the record's lifetime: rows are already persisted under it,
    /// so switching mid-record would split the record in two.
    synthesized_message_id: bool,
}

impl ContinuationRecord {
    fn new(origin: String) -> Self {
        Self {
            origin,
            message_id: None,
            synthesized_message_id: false,
        }
    }

    /// The ACP message id to stamp on an out-of-turn text chunk.
    ///
    /// The provider's own id is preferred — it keeps resume-time id matching
    /// working — but only when it differs from the finished turn's id. A
    /// missing (or turn-colliding) id is replaced with a synthesized one,
    /// because chunks with no id coalesce into a single boundary and would
    /// merge the continuation into the turn.
    fn text_message_id(&mut self, chunk_id: Option<&str>, turn_message_id: Option<&str>) -> String {
        if self.message_id.is_none() {
            match chunk_id {
                Some(id) if Some(id) != turn_message_id => {
                    self.message_id = Some(id.to_string());
                    self.synthesized_message_id = false;
                }
                _ => {
                    self.message_id = Some(synthesized_continuation_message_id());
                    self.synthesized_message_id = true;
                }
            }
        }
        self.message_id.clone().expect("message_id set above")
    }

    /// Whether `chunk_id` belongs to a *different* message than this record is
    /// already streaming — a second autonomous cycle during the same hold,
    /// which gets its own record rather than extending this one.
    fn is_foreign_text_chunk(&self, chunk_id: Option<&str>) -> bool {
        match (chunk_id, self.message_id.as_deref()) {
            (Some(chunk_id), Some(record_id)) => {
                !self.synthesized_message_id && chunk_id != record_id
            }
            _ => false,
        }
    }
}

/// Synthesized ACP message ids for continuations whose chunks carry none.
/// Prefixed so a boundary that Staged invented is recognizable in the DB, and
/// counted (rather than random) so it stays deterministic within a process.
const CONTINUATION_MESSAGE_ID_PREFIX: &str = "background-continuation-";
static CONTINUATION_MESSAGE_COUNTER: AtomicU64 = AtomicU64::new(1);

fn synthesized_continuation_message_id() -> String {
    let seq = CONTINUATION_MESSAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{CONTINUATION_MESSAGE_ID_PREFIX}{seq}")
}

/// Accumulates replay notifications and matches them against DB messages.
struct ReplayBuffer {
    /// Persisted replay boundaries from the DB, in order.
    db_messages: Vec<ReplayBoundary>,
    /// Index into `db_messages` of the next boundary to match.
    match_cursor: usize,
    /// Index of the last non-user message in `db_messages`.
    /// When the cursor passes this, replay is considered complete.
    target_index: Option<usize>,
    /// Text accumulated for the current streaming message.
    current_text: String,
    /// Role of the current streaming message (`"user"` or `"assistant"`).
    current_role: Option<String>,
    /// ACP message ID for the current streaming message, when the provider
    /// includes one in message chunks.
    current_message_id: Option<String>,
    /// Tool-call IDs observed during replay (used as a safety-net later).
    replayed_tool_call_ids: HashSet<String>,
    /// Timestamp of the last notification received during replay.
    last_notification_at: Instant,
    /// Whether at least one notification has been received.
    received_any: bool,
}

impl ReplayBuffer {
    fn new(db_messages: Vec<ReplayBoundary>) -> Self {
        // Find index of last non-user message.
        let target_index = db_messages
            .iter()
            .enumerate()
            .rev()
            .find(|(_, message)| message.role != "user")
            .map(|(i, _)| i);

        Self {
            db_messages,
            match_cursor: 0,
            target_index,
            current_text: String::new(),
            current_role: None,
            current_message_id: None,
            replayed_tool_call_ids: HashSet::new(),
            last_notification_at: Instant::now(),
            received_any: false,
        }
    }

    /// Finalize the current streaming text and try to match it against DB.
    /// Called when the role transitions (e.g. from assistant text to tool call).
    /// Returns `true` if replay is now considered complete.
    fn finalize_current(&mut self) -> bool {
        if let Some(role) = self.current_role.take() {
            if !self.current_text.is_empty() {
                let event = ReplayEvent {
                    role,
                    content: std::mem::take(&mut self.current_text),
                    acp_message_id: self.current_message_id.take(),
                    acp_tool_call_id: None,
                };
                return self.try_match(&event);
            }
        }
        self.current_message_id = None;
        false
    }

    /// Try to match a replay event against persisted replay boundaries.
    /// Returns `true` if replay is now considered complete.
    fn try_match(&mut self, event: &ReplayEvent) -> bool {
        if self.match_cursor >= self.db_messages.len() {
            return self.is_complete();
        }

        if let Some(idx) = self.find_id_match(event) {
            self.match_cursor = idx + 1;
            return self.is_complete();
        }

        let boundary = &self.db_messages[self.match_cursor];
        if boundary.matches_fallback(event) {
            self.match_cursor += 1;
        }

        self.is_complete()
    }

    fn push_text_chunk(&mut self, role: &str, message_id: Option<&str>, text: &str) -> bool {
        let role_changed = self.current_role.as_deref() != Some(role);
        let message_id_changed = !role_changed
            && matches!(
                (self.current_message_id.as_deref(), message_id),
                (Some(current), Some(next)) if current != next
            );

        let mut done = false;
        if role_changed || message_id_changed {
            done = self.finalize_current();
            self.current_role = Some(role.to_string());
            self.current_message_id = message_id.map(str::to_string);
        } else if self.current_message_id.is_none() {
            self.current_message_id = message_id.map(str::to_string);
        }

        self.current_text.push_str(text);
        done
    }

    fn find_id_match(&self, event: &ReplayEvent) -> Option<usize> {
        self.db_messages
            .iter()
            .enumerate()
            .skip(self.match_cursor)
            .find(|(_, boundary)| boundary.matches_id(event))
            .map(|(idx, _)| idx)
    }

    /// Returns `true` if the match cursor has passed the target index.
    fn is_complete(&self) -> bool {
        match self.target_index {
            Some(target) => self.match_cursor > target,
            None => true, // No non-user messages → complete immediately
        }
    }
}

struct ReplayEvent {
    role: String,
    content: String,
    acp_message_id: Option<String>,
    acp_tool_call_id: Option<String>,
}

impl ReplayBoundary {
    fn matches_id(&self, event: &ReplayEvent) -> bool {
        match (
            self.acp_message_id.as_deref(),
            event.acp_message_id.as_deref(),
        ) {
            (Some(boundary_id), Some(event_id)) if boundary_id == event_id => return true,
            _ => {}
        }

        matches!(
            (
                self.acp_tool_call_id.as_deref(),
                event.acp_tool_call_id.as_deref()
            ),
            (Some(boundary_id), Some(event_id)) if boundary_id == event_id
        )
    }

    fn matches_fallback(&self, event: &ReplayEvent) -> bool {
        if self.role != event.role {
            return false;
        }

        if self.content.is_empty() || event.content.is_empty() {
            return true;
        }

        self.content == event.content
    }
}

/// Method of the Claude bridge's raw SDK message forwarding, as delivered to
/// our notification handler. On the wire the method is `_claude/sdkMessage`;
/// `AgentNotification::parse_message` strips the leading `_` from extension
/// methods on receive (the `_` must be re-added if we ever send an extension
/// frame ourselves).
const CLAUDE_SDK_MESSAGE_METHOD: &str = "claude/sdkMessage";

/// Raw SDK `system` frame subtypes that track background tasks. Requested
/// from the bridge via the `_meta.claudeCode.emitRawSDKMessages` filters on
/// `session/new` and `session/load`, and consumed by
/// [`BackgroundTaskSet::apply_sdk_message`].
const BACKGROUND_TASK_SUBTYPES: [&str; 4] = [
    "task_started",
    "task_updated",
    TASK_NOTIFICATION_SUBTYPE,
    "background_tasks_changed",
];

/// Raw SDK `system` frame subtype announcing that a background task settled.
/// It is also what *wakes* the model for an autonomous continuation cycle, so
/// it stands in for the [`TASK_NOTIFICATION_ORIGIN`] attribution on frames
/// that carry no `origin` of their own.
const TASK_NOTIFICATION_SUBTYPE: &str = "task_notification";

/// The bridge's `origin.kind` for an autonomous cycle the model ran off a
/// settled background task — the precise attribution for a continuation
/// record (see [`background_continuation_origin`]).
const TASK_NOTIFICATION_ORIGIN: &str = "task-notification";

/// Raw SDK `system` frame subtype requested purely as an availability probe:
/// `init` re-emits at the start of every prompt turn, so its arrival proves
/// the raw-SDK stream works on this connection even when no background task
/// ever starts. The post-turn holding wait refuses to trust an empty task set
/// (and its debounce) until at least one raw frame has arrived — without the
/// probe, every task-less turn would be indistinguishable from a bridge that
/// can't emit frames, and would hold to the cap.
const AVAILABILITY_PROBE_SUBTYPE: &str = "init";

/// Raw SDK `system` frame subtype carrying the SDK's own turn-liveness
/// signal (`state`: `idle` / `running` / `requires_action`). Requested so
/// the post-turn holding wait can refuse quiescence while the model is
/// mid-cycle: the live-task set empties on `task_notification` at the very
/// instant a continuation cycle *starts*, so without this latch only the
/// debounce protects a running continuation from teardown.
const SESSION_STATE_SUBTYPE: &str = "session_state_changed";

/// The SDK's session state as the holding wait consumes it: `idle` releases
/// quiescence, everything else blocks it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SdkSessionState {
    Idle,
    Busy,
}

/// Reads a [`SESSION_STATE_SUBTYPE`] frame's state, folding `running`,
/// `requires_action`, and anything the SDK adds later into
/// [`SdkSessionState::Busy`] — unknown liveness is pessimistic on purpose,
/// since a later `idle` clears it and the hard cap bounds the pessimism.
/// `None` for every other frame.
fn sdk_message_session_state(message: &serde_json::Value) -> Option<SdkSessionState> {
    if message.get("type").and_then(serde_json::Value::as_str) != Some("system")
        || message.get("subtype").and_then(serde_json::Value::as_str) != Some(SESSION_STATE_SUBTYPE)
    {
        return None;
    }
    match message.get("state").and_then(serde_json::Value::as_str)? {
        "idle" => Some(SdkSessionState::Idle),
        _ => Some(SdkSessionState::Busy),
    }
}

/// Live background-task set for one ACP session, maintained from the raw
/// Claude Agent SDK `system` frames the bridge forwards as
/// `_claude/sdkMessage` extension notifications.
///
/// The post-turn holding wait keys quiescence off "set is empty" (through the
/// handler's background-activity watch); membership changes are also logged
/// so the wire format stays observable against the real bridge.
#[derive(Debug, Default)]
struct BackgroundTaskSet {
    task_ids: HashSet<String>,
}

impl BackgroundTaskSet {
    /// Apply one raw SDK message, returning `true` when membership changed.
    ///
    /// - `background_tasks_changed` carries the full live set with REPLACE
    ///   semantics — the authoritative snapshot.
    /// - `task_started` inserts `task_id`.
    /// - `task_updated` removes `task_id` on a terminal `patch.status`;
    ///   non-terminal patches (`pending` / `running` / `paused`) are ignored.
    ///   The terminal set matches upstream's own `taskState` mapping, which
    ///   folds `killed`, `cancelled` and `stopped` together — wider than the
    ///   bridge's `liveBackgroundTasks` pruning, which only checks
    ///   `completed` / `failed` / `killed`. Taking the wider set means a task
    ///   the agent reports as cancelled or stopped leaves this set on the
    ///   patch, rather than lingering until a `task_notification` or
    ///   `background_tasks_changed` snapshot reconciles it.
    /// - `task_notification` means the task settled — removes `task_id`.
    fn apply_sdk_message(&mut self, message: &serde_json::Value) -> bool {
        if message.get("type").and_then(serde_json::Value::as_str) != Some("system") {
            return false;
        }
        let task_id = || message.get("task_id").and_then(serde_json::Value::as_str);
        match message.get("subtype").and_then(serde_json::Value::as_str) {
            Some("background_tasks_changed") => {
                let snapshot: HashSet<String> = message
                    .get("tasks")
                    .and_then(serde_json::Value::as_array)
                    .map(|tasks| {
                        tasks
                            .iter()
                            .filter_map(|task| {
                                task.get("task_id")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string)
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if snapshot == self.task_ids {
                    false
                } else {
                    self.task_ids = snapshot;
                    true
                }
            }
            Some("task_started") => match task_id() {
                Some(id) => self.task_ids.insert(id.to_string()),
                None => false,
            },
            Some("task_updated") => {
                let terminal = matches!(
                    message
                        .pointer("/patch/status")
                        .and_then(serde_json::Value::as_str),
                    Some("completed" | "failed" | "killed" | "cancelled" | "stopped")
                );
                terminal && task_id().is_some_and(|id| self.task_ids.remove(id))
            }
            Some("task_notification") => task_id().is_some_and(|id| self.task_ids.remove(id)),
            _ => false,
        }
    }

    /// Sorted task ids, for deterministic logging and assertions.
    fn sorted_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.task_ids.iter().map(String::as_str).collect();
        ids.sort_unstable();
        ids
    }
}

// =============================================================================
// Typed asyncTasks extension (claude-agent-acp#1017)
// =============================================================================

/// How a connection tracks the agent's background tasks, decided once per
/// connection by the initialize-time asyncTasks negotiation.
///
/// The client advertises the AIR `asyncTasks` capability on every
/// `initialize` (see [`air_client_capabilities_meta`]); an agent that has the
/// extension mirrors its own capability list in the initialize *response*'s
/// `_meta`, and that mirror is the version probe
/// ([`task_tracking_mode_from_initialize`]). Both task-set sources feed the
/// same holding-wait decision core — the mode only selects which one is
/// published and which quiescence predicate applies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum TaskTrackingMode {
    /// Raw `_claude/sdkMessage` `task_*` frames maintain
    /// [`BackgroundTaskSet`] — the shipped path, and the only one an agent
    /// that does not mirror `asyncTasks` (bridge ≤0.70.0, non-Claude agents)
    /// can serve.
    #[default]
    Raw,
    /// The typed asyncTasks extension: `async_task_spawned` /
    /// `async_task_state_update` session updates maintain
    /// [`TypedAsyncTaskSet`], and the mirrored capability replaces the raw
    /// path's stream proof.
    Typed,
}

/// `_meta` keys of the AIR extension namespace: capability negotiation for
/// typed asyncTasks lives under `_meta.jetbrains.air` on both sides of
/// `initialize`, as `{version, capabilities}`.
const AIR_META_NAMESPACE: &str = "jetbrains";
const AIR_META_KEY: &str = "air";
/// AIR extension version this client speaks. The bridge requires an integer
/// peer version `>= 1` before it treats any advertised capability as real.
const AIR_EXTENSION_VERSION: u64 = 1;
/// The one AIR capability this client advertises. Deliberately *not*
/// `nativeSubagentSessions`: a negotiating client receives `session/update`s
/// whose session id is a virtual child id the recording layer can't route
/// yet, and background subagents were never this feature's gap (the bridge
/// has held the prompt open for them since v0.59.0).
const AIR_ASYNC_TASKS_CAPABILITY: &str = "asyncTasks";

/// The `clientCapabilities._meta` advertising this client's AIR capability
/// list. Sent unconditionally on every `initialize`: agents MUST NOT make
/// assumptions about unrecognized `_meta` keys per the ACP spec — the same
/// contract `emitRawSDKMessages` already rides — and only an agent that
/// mirrors the capability back ever sends the typed updates.
fn air_client_capabilities_meta() -> Meta {
    let mut meta = Meta::new();
    meta.insert(
        AIR_META_NAMESPACE.to_string(),
        serde_json::json!({
            AIR_META_KEY: {
                "version": AIR_EXTENSION_VERSION,
                "capabilities": [AIR_ASYNC_TASKS_CAPABILITY],
            }
        }),
    );
    meta
}

/// Decide a connection's [`TaskTrackingMode`] from the initialize response's
/// `_meta`.
///
/// Mirrors the bridge's own peer check (`clientSupportsAirCapability`): an
/// integer `version >= 1` plus membership in the `capabilities` array. A
/// missing or malformed mirror is simply an agent without the extension —
/// bridge 0.70.0 and older, or any non-Claude agent — and reads
/// [`TaskTrackingMode::Raw`], today's path unchanged.
fn task_tracking_mode_from_initialize(meta: Option<&Meta>) -> TaskTrackingMode {
    let Some(air) = meta
        .and_then(|meta| meta.get(AIR_META_NAMESPACE))
        .and_then(|jetbrains| jetbrains.get(AIR_META_KEY))
    else {
        return TaskTrackingMode::Raw;
    };
    let version_ok = air
        .get("version")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|version| version >= AIR_EXTENSION_VERSION);
    let mirrored = air
        .get("capabilities")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|capabilities| capabilities.iter().any(|c| c == AIR_ASYNC_TASKS_CAPABILITY));
    if version_ok && mirrored {
        TaskTrackingMode::Typed
    } else {
        TaskTrackingMode::Raw
    }
}

/// Top-level `_meta` key under which an agent advertises the
/// `_session/steering` extension at initialize (a sibling of
/// `agentCapabilities`, not inside it): `_meta.steering.supported`.
const STEERING_META_KEY: &str = "steering";

/// Whether the agent advertised steering at initialize (seen from
/// claude-agent-acp 0.95 and codex-acp 2.2.2; absent from the 0.53 line). Anything missing or malformed is an agent without
/// it, which [`TurnControlHandle::steer`] answers with an error so callers
/// interrupt instead — the only safe gate with managed bridge versions that
/// float.
fn steering_supported_from_initialize(meta: Option<&Meta>) -> bool {
    meta.and_then(|meta| meta.get(STEERING_META_KEY))
        .and_then(|steering| steering.get("supported"))
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

/// Method name shared by every `session/update` notification, typed or not.
const SESSION_UPDATE_METHOD: &str = "session/update";

/// Extension request that stops one background task without cancelling the
/// parent session: `{sessionId, asyncTaskId}` → `{stopped: boolean}`. Part of
/// the typed asyncTasks extension (claude-agent-acp#1017). Sent verbatim —
/// unlike received extension methods, whose leading `_` the dispatch layer
/// strips (see [`CLAUDE_SDK_MESSAGE_METHOD`]), an outgoing method keeps it.
const ASYNC_TASK_STOP_METHOD: &str = "_session/async_task/stop";

/// The `_session/async_task/stop` request frame for one task.
fn async_task_stop_message(
    agent_session_id: &str,
    task_id: &str,
) -> Result<UntypedMessage, agent_client_protocol::Error> {
    UntypedMessage::new(
        ASYNC_TASK_STOP_METHOD,
        serde_json::json!({
            "sessionId": agent_session_id,
            "asyncTaskId": task_id,
        }),
    )
}

/// Fold a `_session/async_task/stop` response into the caller's answer: the
/// agent's `{stopped}` boolean, with a malformed response reading `false`
/// (the agent did not say it stopped anything) and a transport or agent error
/// surfaced as such — an agent without the extension answers method-not-found
/// here, not silence.
fn async_task_stop_outcome(
    result: Result<serde_json::Value, agent_client_protocol::Error>,
) -> Result<bool, String> {
    result
        .map(|response| {
            response
                .get("stopped")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
        })
        .map_err(|e| format!("Async task stop request failed: {e:?}"))
}

/// Extension request that injects a message into the turn in flight:
/// `{sessionId, prompt: ContentBlock[], _meta.steering.idleBehavior}` →
/// `{outcome: "injected" | "startedNewTurn" | "promptRequired" | "failed"}`.
/// The prompt is the same content-block array as `session/prompt`. Priority is
/// the agent's call (`now`, or `later` while a permission request is open),
/// not a client field. Sent verbatim with its leading `_`, like
/// [`ASYNC_TASK_STOP_METHOD`].
const STEERING_METHOD: &str = "_session/steering";

/// The `_session/steering` request frame for one message.
///
/// `idleBehavior: promptRequired` asks an agent with no turn in flight to say
/// so instead of starting a turn this client would not own. claude-agent-acp
/// honours it; codex-acp ignores it and starts a turn — which is why the
/// connection only ever sends this frame from inside a live turn (see
/// [`serve_steer`]) and serves a steer that lands anywhere else as a turn of
/// its own.
fn steering_message(
    agent_session_id: &str,
    content_blocks: Vec<AcpContentBlock>,
) -> Result<UntypedMessage, agent_client_protocol::Error> {
    UntypedMessage::new(
        STEERING_METHOD,
        serde_json::json!({
            "sessionId": agent_session_id,
            "prompt": content_blocks,
            "_meta": { STEERING_META_KEY: { "idleBehavior": "promptRequired" } },
        }),
    )
}

/// Fold a `_session/steering` response into the caller's answer. Only
/// `injected` is a delivery. `promptRequired` means the turn ended under the
/// request, `failed` is the agent's own refusal, `startedNewTurn` is a turn
/// this client is not awaiting (unreachable from a live turn in practice, but
/// mapped anyway); all read as "not injected" so the caller falls back, and
/// a transport or agent error (method-not-found from a bridge without the
/// extension) surfaces as such.
fn steer_outcome(
    result: Result<serde_json::Value, agent_client_protocol::Error>,
) -> Result<SteerOutcome, SteerError> {
    let response =
        result.map_err(|e| SteerError::Refused(format!("Steering request failed: {e:?}")))?;
    match response.get("outcome").and_then(serde_json::Value::as_str) {
        Some("injected") => Ok(SteerOutcome::Injected),
        Some(outcome) => {
            let reason = response
                .get("reason")
                .and_then(serde_json::Value::as_str)
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            Err(SteerError::Refused(format!(
                "Steering not injected: agent answered '{outcome}'{reason}"
            )))
        }
        None => Err(SteerError::Refused(format!(
            "Steering not injected: malformed response {response}"
        ))),
    }
}

/// The three `sessionUpdate` discriminators of the typed asyncTasks
/// extension.
const ASYNC_TASK_SPAWNED_KIND: &str = "async_task_spawned";
const ASYNC_TASK_PROGRESS_KIND: &str = "async_task_progress";
const ASYNC_TASK_STATE_UPDATE_KIND: &str = "async_task_state_update";

/// Lifecycle states of a typed async task:
/// `running | paused | completed | failed | stopped`, with anything the
/// extension adds later folded to [`AsyncTaskState::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AsyncTaskState {
    Running,
    Paused,
    Completed,
    Failed,
    Stopped,
    /// A state this client doesn't know. Counts as live — pessimistic on
    /// purpose, matching the idle latch's posture on unknown session states:
    /// tearing down under a task that is actually alive loses its
    /// continuation, while holding a finished one is bounded by the cap.
    Unknown,
}

impl AsyncTaskState {
    fn parse(state: &str) -> Self {
        match state {
            "running" => Self::Running,
            "paused" => Self::Paused,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "stopped" => Self::Stopped,
            _ => Self::Unknown,
        }
    }

    /// Whether a task in this state keeps the post-turn hold open. `paused`
    /// is live — a state the raw set never surfaced; only the hard cap
    /// bounds a parked task.
    fn is_live(self) -> bool {
        matches!(self, Self::Running | Self::Paused | Self::Unknown)
    }
}

/// One typed asyncTasks `session/update`, parsed structurally: the v1 schema
/// has no types for these discriminators yet (spec PR #1992), so this
/// deliberately mirrors the bridge's own temporary cast — minimal, hand-rolled
/// structs that parse only what the task set (and, later, the UI) needs and
/// ignore the rest. Swap for crate types when a released
/// `agent-client-protocol` ships them.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AsyncTaskUpdate {
    /// `async_task_spawned` — a background task was announced. The
    /// announcement rides the tool result mid-turn, so a task the turn
    /// launched is on the wire before the prompt resolves.
    Spawned {
        task_id: String,
        name: Option<String>,
        description: Option<String>,
        output_file_path: Option<String>,
        tool_call_id: Option<String>,
    },
    /// `async_task_progress` — a presence signal, deliberately not a
    /// lifecycle edge (it never touches the task set).
    Progress { task_id: String },
    /// `async_task_state_update` — the task moved through the typed
    /// lifecycle. Terminal states are guaranteed even against a dying bridge
    /// (`finishAll` publishes one for every announced task at stream end).
    StateUpdate {
        task_id: String,
        state: AsyncTaskState,
    },
}

impl AsyncTaskUpdate {
    /// Structural parse of a `session/update`'s `update` object. `None` when
    /// the discriminator is not one of the three `async_task_*` kinds or a
    /// required field is missing — the caller then reports the typed enum's
    /// own parse error.
    fn from_update_value(update: &serde_json::Value) -> Option<Self> {
        let string_field = |name: &str| {
            update
                .get(name)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        let task_id = || string_field("asyncTaskId");
        match update
            .get("sessionUpdate")
            .and_then(serde_json::Value::as_str)?
        {
            ASYNC_TASK_SPAWNED_KIND => Some(Self::Spawned {
                task_id: task_id()?,
                name: string_field("name"),
                description: string_field("description"),
                output_file_path: string_field("outputFilePath"),
                tool_call_id: string_field("toolCallId"),
            }),
            ASYNC_TASK_PROGRESS_KIND => Some(Self::Progress {
                task_id: task_id()?,
            }),
            ASYNC_TASK_STATE_UPDATE_KIND => Some(Self::StateUpdate {
                task_id: task_id()?,
                state: AsyncTaskState::parse(
                    update.get("state").and_then(serde_json::Value::as_str)?,
                ),
            }),
            _ => None,
        }
    }
}

/// A `session/update` notification carrying an [`AsyncTaskUpdate`].
#[derive(Debug, Clone)]
struct AsyncTaskNotification {
    session_id: String,
    update: AsyncTaskUpdate,
    /// The `update` object as received, kept so
    /// [`IncomingSessionUpdate::to_untyped_message`] stays faithful (this
    /// client never sends an async task update itself).
    raw_update: serde_json::Value,
}

impl AsyncTaskNotification {
    /// Structural parse of `session/update` params whose `update` carries one
    /// of the three `async_task_*` discriminators; `None` for anything else.
    fn from_params(params: &serde_json::Value) -> Option<Self> {
        let session_id = params
            .get("sessionId")
            .and_then(serde_json::Value::as_str)?
            .to_string();
        let raw_update = params.get("update")?;
        let update = AsyncTaskUpdate::from_update_value(raw_update)?;
        Some(Self {
            session_id,
            update,
            raw_update: raw_update.clone(),
        })
    }
}

/// The `session/update` notification as this client receives it: either a
/// standard typed [`SessionNotification`], or one of the typed asyncTasks
/// extension's updates the v1 [`SessionUpdate`] enum cannot represent.
///
/// This wrapper exists because of a hard constraint in the dispatch layer:
/// the v1 `SessionUpdate` enum has no unknown-discriminator fallback, and
/// `Dispatch::into_notification` hard-errors when a handler's
/// `matches_method` matches but the parse fails — it does not fall through
/// to the next handler. The moment this client advertises `asyncTasks`, a
/// mirroring bridge sends `async_task_*` updates that would fail the plain
/// `SessionNotification` parse and error the connection mid-hold. The
/// advertisement and this parse path must therefore always land together.
// Not boxed: the wrapper lives only from parse to the routing match in the
// notification handler, and boxing the common variant would cost a heap
// allocation on every streamed session/update.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
enum IncomingSessionUpdate {
    Standard(SessionNotification),
    AsyncTask(AsyncTaskNotification),
}

impl JsonRpcMessage for IncomingSessionUpdate {
    fn matches_method(method: &str) -> bool {
        method == SESSION_UPDATE_METHOD
    }

    fn method(&self) -> &str {
        SESSION_UPDATE_METHOD
    }

    fn to_untyped_message(&self) -> Result<UntypedMessage, agent_client_protocol::Error> {
        match self {
            Self::Standard(notification) => notification.to_untyped_message(),
            Self::AsyncTask(notification) => UntypedMessage::new(
                SESSION_UPDATE_METHOD,
                serde_json::json!({
                    "sessionId": notification.session_id,
                    "update": notification.raw_update,
                }),
            ),
        }
    }

    fn parse_message(
        method: &str,
        params: &impl serde::Serialize,
    ) -> Result<Self, agent_client_protocol::Error> {
        let typed_error = match SessionNotification::parse_message(method, params) {
            Ok(notification) => return Ok(Self::Standard(notification)),
            Err(error) => error,
        };
        if method != SESSION_UPDATE_METHOD {
            return Err(typed_error);
        }
        let params = serde_json::to_value(params)?;
        // Everything that is neither the typed enum nor an async_task_*
        // update keeps the typed parse's error (and its diagnostics) — an
        // unknown discriminator still fails loudly rather than vanishing.
        AsyncTaskNotification::from_params(&params)
            .map(Self::AsyncTask)
            .ok_or(typed_error)
    }
}

impl agent_client_protocol::JsonRpcNotification for IncomingSessionUpdate {}

/// One typed async task's tracked state: its lifecycle position plus the
/// presentational metadata its spawn announced, kept so the hold can show a
/// *named* wait row (and label the continuation the task's settling wakes).
#[derive(Debug, Clone, PartialEq, Eq)]
struct TypedAsyncTask {
    state: AsyncTaskState,
    name: Option<String>,
    description: Option<String>,
    output_file_path: Option<String>,
}

impl TypedAsyncTask {
    /// A task known only from a lifecycle edge — its spawn was never seen, so
    /// it has no metadata to present.
    fn unannounced(state: AsyncTaskState) -> Self {
        Self {
            state,
            name: None,
            description: None,
            output_file_path: None,
        }
    }
}

/// Live background-task set for one ACP session in typed mode, maintained
/// from [`AsyncTaskUpdate`]s.
///
/// `spawned` inserts as running — unless the id is already tracked as
/// terminal, in which case the spawn is a late replay of a finished task and
/// is ignored (its terminal state was already published, and no further edge
/// is guaranteed; resurrecting it would hold to the cap). `state_update`
/// moves the task through the typed lifecycle, and is authoritative even for
/// an id whose spawn was never seen. Live means [`AsyncTaskState::is_live`].
/// Terminal entries are retained rather than removed: bounded by the tasks a
/// session actually ran, and a set that remembers its history cannot mistake
/// a late frame for a brand-new task.
#[derive(Debug, Default)]
struct TypedAsyncTaskSet {
    tasks: HashMap<String, TypedAsyncTask>,
}

impl TypedAsyncTaskSet {
    /// Apply one typed update, returning `true` when the *live* membership
    /// changed (a move between two live states — running to paused — is not
    /// a membership change).
    fn apply(&mut self, update: &AsyncTaskUpdate) -> bool {
        match update {
            AsyncTaskUpdate::Spawned {
                task_id,
                name,
                description,
                output_file_path,
                ..
            } => {
                if self
                    .tasks
                    .get(task_id)
                    .is_some_and(|task| !task.state.is_live())
                {
                    return false;
                }
                let was_live = self
                    .tasks
                    .insert(
                        task_id.clone(),
                        TypedAsyncTask {
                            state: AsyncTaskState::Running,
                            name: name.clone(),
                            description: description.clone(),
                            output_file_path: output_file_path.clone(),
                        },
                    )
                    .is_some_and(|task| task.state.is_live());
                !was_live
            }
            AsyncTaskUpdate::StateUpdate { task_id, state } => {
                // A task not in the set (spawn never seen) was not live.
                let was_live = self
                    .tasks
                    .get(task_id)
                    .is_some_and(|task| task.state.is_live());
                self.tasks
                    .entry(task_id.clone())
                    .and_modify(|task| task.state = *state)
                    .or_insert_with(|| TypedAsyncTask::unannounced(*state));
                was_live != state.is_live()
            }
            AsyncTaskUpdate::Progress { .. } => false,
        }
    }

    /// Sorted live task ids — the count a client shows is this many. Also
    /// what the holding wait caps per task, and what deterministic logging
    /// and assertions read.
    fn live_ids(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self
            .tasks
            .iter()
            .filter(|(_, task)| task.state.is_live())
            .map(|(id, _)| id.as_str())
            .collect();
        ids.sort_unstable();
        ids
    }

    /// The live tasks as a client presents them, sorted by id so repeated
    /// snapshots of the same set compare (and render) identically.
    fn live_snapshot(&self) -> Vec<BackgroundHoldTask> {
        let mut tasks: Vec<BackgroundHoldTask> = self
            .tasks
            .iter()
            .filter(|(_, task)| task.state.is_live())
            .map(|(id, task)| BackgroundHoldTask {
                id: id.clone(),
                name: task.name.clone(),
                description: task.description.clone(),
                output_file_path: task.output_file_path.clone(),
            })
            .collect();
        tasks.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        tasks
    }

    /// The name a task announced at spawn, if it did.
    fn task_name(&self, task_id: &str) -> Option<String> {
        self.tasks.get(task_id).and_then(|task| task.name.clone())
    }
}

/// Whether a raw SDK frame refers to a background task at all — a `task_*`
/// frame carrying a task id, or a non-empty `background_tasks_changed`
/// snapshot. Feeds [`BackgroundActivity::ever_started_task`]: it separates
/// "this turn started no background work" from a set that merely happens to
/// be empty right now (a `task_notification` whose start frame was missed
/// still proves a task existed).
fn sdk_message_mentions_task(message: &serde_json::Value) -> bool {
    if message.get("type").and_then(serde_json::Value::as_str) != Some("system") {
        return false;
    }
    match message.get("subtype").and_then(serde_json::Value::as_str) {
        Some("task_started" | "task_updated" | "task_notification") => {
            message.get("task_id").is_some()
        }
        Some("background_tasks_changed") => message
            .get("tasks")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|tasks| !tasks.is_empty()),
        _ => false,
    }
}

/// Whether a raw SDK frame is itself a terminal edge for one task. This catches
/// the common `task_notification` wake and terminal `task_updated` patches even
/// when the matching start was missed and the live-set diff cannot prove a
/// removal.
fn sdk_message_settles_task(message: &serde_json::Value) -> bool {
    if message.get("type").and_then(serde_json::Value::as_str) != Some("system") {
        return false;
    }
    let has_task_id = message.get("task_id").is_some();
    match message.get("subtype").and_then(serde_json::Value::as_str) {
        Some("task_notification") => has_task_id,
        Some("task_updated") => {
            has_task_id
                && matches!(
                    message
                        .pointer("/patch/status")
                        .and_then(serde_json::Value::as_str),
                    Some("completed" | "failed" | "killed" | "cancelled" | "stopped")
                )
        }
        _ => false,
    }
}

/// Snapshot of a connection's background-task signal, published by the
/// notification handler over a `watch` channel and consumed by the post-turn
/// holding wait.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct BackgroundActivity {
    /// Number of live background tasks (see [`BackgroundTaskSet`]).
    /// Always `live_task_ids.len()` — published from the same snapshot.
    live_tasks: usize,
    /// The live tasks by id, in both modes. This is what the holding wait's
    /// timer core keys per-task caps off ([`BackgroundHoldConfig::hold_cap`]
    /// runs from the moment a hold first sees an id), so unlike `tasks` it
    /// cannot be left empty in raw mode: an opaque id is useless to render
    /// but perfectly good to time.
    live_task_ids: BTreeSet<String>,
    /// The live tasks by name, published alongside the count so the wait can
    /// be presented as named rows. Only typed mode can name tasks (spawn
    /// announcements carry the metadata); raw mode leaves this empty and the
    /// count stands alone. Published in the same snapshot as `live_tasks` so
    /// the two can never disagree mid-render.
    tasks: Vec<BackgroundHoldTask>,
    /// Whether any `_claude/sdkMessage` frame has arrived on this connection.
    /// Until this latches true the (vacuously empty) task set is
    /// uninformative — the holding wait then never declares quiescence and
    /// relies on the hard cap (the fallback rule).
    sdk_frames_seen: bool,
    /// Whether any raw frame has ever mentioned a background task on this
    /// connection. While false, an empty task set means "this turn started no
    /// background work", and the holding wait confirms quiescence with the
    /// short [`BackgroundHoldConfig::taskless_debounce`] instead of the full
    /// drain debounce.
    ever_started_task: bool,
    /// The idle latch: the last [`SESSION_STATE_SUBTYPE`] state seen on the
    /// raw stream. `Busy` blocks quiescence — it is the direct signal that a
    /// continuation cycle is running after the task set has already emptied.
    /// Advisory by construction: a bridge that never emits the frame leaves
    /// it `None`, which blocks nothing. A busy reading is also stale-bounded
    /// per hold (see [`BackgroundHoldConfig::idle_latch_staleness`]), so a
    /// lost trailing `idle` cannot cap-condemn every later hold.
    session_state: Option<SdkSessionState>,
    /// The caller accepted a completed response. Latched until connection
    /// teardown so subsequent activity cannot hide it through watch coalescing.
    finish_requested: bool,
    /// Connection-scoped counter bumped on each recognized task terminal
    /// notification. Unlike a transient edge bit, this survives watch
    /// coalescing with nonterminal updates. Each hold baselines it at entry
    /// and consumes changes once to re-stamp the completion-wake floor.
    settlement_seq: u64,
    /// Monotonic counter bumped on every received notification; the holding
    /// debounce resets whenever it changes.
    activity_seq: u64,
}

/// One read of the live background-task set, from whichever of the two sets
/// a connection's [`TaskTrackingMode`] selects. Taken as a unit so the ids,
/// the count derived from them, and the rendered rows all describe the same
/// instant.
struct LiveTaskSnapshot {
    live_ids: BTreeSet<String>,
    tasks: Vec<BackgroundHoldTask>,
}

/// A session-stamped frame passing the own-session gate (see
/// [`AcpNotificationHandler::admit`]).
// Not boxed, like [`IncomingSessionUpdate`]: a frame is moved straight from
// the notification handler through the gate, and boxing the common variant
// would cost a heap allocation on every streamed session/update.
#[allow(clippy::large_enum_variant)]
enum GatedFrame {
    Update(SessionNotification),
    AsyncTask(AsyncTaskNotification),
    /// The parsed params of a `_claude/sdkMessage` frame.
    SdkMessage(serde_json::Value),
}

/// Whose frames a connection accepts.
enum SessionGate {
    /// Neither `session/new` nor `session/load` has named the connection's
    /// session yet. Frames wait here, each with the session id it was stamped
    /// with, until [`AcpNotificationHandler::name_session`] keeps this
    /// session's and drops the rest. `dropped` counts, per session, the
    /// frames pushed out past [`UNNAMED_GATE_FRAME_LIMIT`].
    Unnamed {
        held: VecDeque<(String, GatedFrame)>,
        dropped: HashMap<String, usize>,
    },
    Named(String),
}

/// Most frames held at an unnamed gate. Past it the oldest is dropped, and
/// naming the session logs how many of its own went. The connection's own
/// frames that arrive unnamed are the handful that race the `session/new`
/// response, or, on a reattach routed its session's frames from the start
/// (see `remote_process::attach`), the running turn's while `initialize` is
/// answered; anything older on a shared bridge belongs to another session's
/// turn.
const UNNAMED_GATE_FRAME_LIMIT: usize = 1024;

struct AcpNotificationHandler {
    writer: Arc<dyn MessageWriter>,
    /// The connection's own-session filter ([`Self::admit`]). A bridge shared
    /// between connections (the Blox proxy reuses one long-lived workstation
    /// `claude-agent-acp`) relays every session's frames down every open
    /// connection, and another session's trailing turn must not be stored
    /// under, or count as activity for, the session that happens to be
    /// connected.
    session_gate: Mutex<SessionGate>,
    /// Serializes response chunks and result boundaries through writer awaits,
    /// so acceptance cannot race the persistence of a final chunk.
    response: Mutex<response_completion::ResponseState>,
    phase: Mutex<HandlerPhase>,
    /// Signalled when replay matching determines all DB messages have been replayed.
    replay_done: tokio::sync::Notify,
    /// Connection-wide: cancelled once, at a user cancel or teardown, after
    /// which every permission request is answered `Cancelled`.
    permission_cancel_token: CancellationToken,
    /// The turn in flight's child of `permission_cancel_token` — what pending
    /// requests actually wait on, so an interrupt can resolve *this* turn's
    /// requests `Cancelled` (ACP's rule for a client that cancels) without
    /// burning the connection's token for the turns that follow. Rotated by
    /// [`Self::begin_turn_permissions`] at every prompt.
    turn_permission_token: std::sync::Mutex<CancellationToken>,
    /// This connection's task-tracking mode, fixed by [`setup_acp_session`]
    /// right after the initialize response — race-free, because `session/new`
    /// (and hence any update) only happens after initialize resolves. Unset
    /// reads [`TaskTrackingMode::Raw`].
    task_tracking_mode: OnceLock<TaskTrackingMode>,
    /// Live background tasks reported over `_claude/sdkMessage` frames.
    background_tasks: Mutex<BackgroundTaskSet>,
    /// Live typed asyncTasks — the task-set source in typed mode, maintained
    /// alongside the raw set (the mode selects which one is published).
    typed_tasks: Mutex<TypedAsyncTaskSet>,
    /// Publishes [`BackgroundActivity`] to the post-turn holding wait.
    background_activity_tx: watch::Sender<BackgroundActivity>,
    /// Most recent autonomous-cycle `origin.kind` seen on a raw
    /// `_claude/sdkMessage` frame, cleared on entry to each hold so a
    /// continuation record is only ever tagged from *its own* evidence.
    autonomous_origin: Mutex<Option<String>>,
    /// Name of the typed async task that most recently settled (left the live
    /// set), cleared on entry to each hold like [`Self::autonomous_origin`]:
    /// a settled task is what wakes a `task-notification` cycle, so its name
    /// labels the continuation record with what woke it. Only typed mode ever
    /// sets it — raw frames carry no task names.
    woke_task_name: Mutex<Option<String>>,
    /// Tool-call ids announced by `session/update` on this connection — the
    /// only state an incoming permission request can be correlated against
    /// (see [`AcpNotificationHandler::request_permission`]).
    announced_tool_calls: Mutex<HashSet<String>>,
    /// Notifies permission requests waiting for their tool call to be
    /// announced.
    tool_call_announced: tokio::sync::Notify,
    /// Tool-call ids with a permission request already awaiting a decision.
    /// A second, concurrent request for the same id is a desync, not a queue.
    pending_permissions: Mutex<HashSet<String>>,
    /// How to resolve permission requests that arrive out-of-turn.
    out_of_turn_permissions: OutOfTurnPermissionPolicy,
    /// The connection's transport-loss evidence. Naming the session and
    /// starting a turn or a hold move its phase; the session loop's waits
    /// watch its `lost` token.
    transport: Arc<TransportMonitor>,
    /// The session's most recent top-level `result` raw SDK frame: how an
    /// attach, which never sees the prompt's own response, learns why the
    /// turn stopped.
    last_result: std::sync::Mutex<Option<serde_json::Value>>,
}

impl AcpNotificationHandler {
    fn new(
        writer: Arc<dyn MessageWriter>,
        replaying: bool,
        db_messages: Vec<ReplayBoundary>,
        permission_cancel_token: CancellationToken,
    ) -> Self {
        let phase = if replaying {
            HandlerPhase::Replaying(ReplayBuffer::new(db_messages))
        } else {
            HandlerPhase::Live {
                replayed_tool_call_ids: HashSet::new(),
                message_id: None,
                close_open_record: false,
            }
        };

        let turn_permission_token = std::sync::Mutex::new(permission_cancel_token.child_token());
        Self {
            writer,
            session_gate: Mutex::new(SessionGate::Unnamed {
                held: VecDeque::new(),
                dropped: HashMap::new(),
            }),
            response: Mutex::new(response_completion::ResponseState::default()),
            phase: Mutex::new(phase),
            replay_done: tokio::sync::Notify::new(),
            permission_cancel_token,
            turn_permission_token,
            task_tracking_mode: OnceLock::new(),
            background_tasks: Mutex::new(BackgroundTaskSet::default()),
            typed_tasks: Mutex::new(TypedAsyncTaskSet::default()),
            background_activity_tx: watch::Sender::new(BackgroundActivity::default()),
            autonomous_origin: Mutex::new(None),
            woke_task_name: Mutex::new(None),
            announced_tool_calls: Mutex::new(HashSet::new()),
            tool_call_announced: tokio::sync::Notify::new(),
            pending_permissions: Mutex::new(HashSet::new()),
            out_of_turn_permissions: OutOfTurnPermissionPolicy::default(),
            transport: TransportMonitor::new(),
            last_result: std::sync::Mutex::new(None),
        }
    }

    /// Catch up on a session instead of prompting it (see
    /// [`HandlerPhase::CatchingUp`]): `stored` is what the transcript holds.
    fn catching_up(mut self, stored: &[ReplayBoundary]) -> Self {
        self.phase = Mutex::new(HandlerPhase::CatchingUp(Box::new(
            catch_up::CatchUpLedger::new(stored),
        )));
        self
    }

    /// Move a catch-up to `stage`; a no-op for any other phase.
    async fn set_catch_up_stage(&self, stage: catch_up::CatchUpStage) {
        if let HandlerPhase::CatchingUp(ledger) = &mut *self.phase.lock().await {
            ledger.set_stage(stage);
        }
    }

    /// End a catch-up's replay: every frame from here is the turn's live
    /// stream. Text held from before the load that the replay never re-sent
    /// is recorded first (see [`catch_up::CatchUpLedger::go_live`]), under
    /// the gate, so no live frame can land ahead of it. A no-op for any
    /// other phase.
    async fn finish_catch_up(&self) {
        let gate = self.session_gate.lock().await;
        let session_id = match &*gate {
            SessionGate::Named(own) => Some(own.clone()),
            SessionGate::Unnamed { .. } => None,
        };
        let mut response = self.response.lock().await;
        let pending = match &mut *self.phase.lock().await {
            HandlerPhase::CatchingUp(ledger) => ledger.go_live(),
            _ => return,
        };
        let Some(session_id) = session_id else {
            return;
        };
        for update in pending {
            let notification = SessionNotification::new(session_id.clone(), update);
            if let Err(e) = self
                .session_notification_inner(notification, &mut response)
                .await
            {
                log::warn!(
                    "ACP session {session_id}: recording text held before the load failed: {e:?}"
                );
            }
        }
    }

    /// Whether a catch-up's replay showed the agent holding the newest
    /// prompt the transcript has; `Unknown` for any other phase.
    async fn latest_prompt(&self) -> catch_up::LatestPrompt {
        match &*self.phase.lock().await {
            HandlerPhase::CatchingUp(ledger) => ledger.latest_prompt(),
            _ => catch_up::LatestPrompt::Unknown,
        }
    }

    /// The session's most recent top-level `result` frame, if any.
    fn last_result(&self) -> Option<serde_json::Value> {
        self.last_result
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Share the connection's transport monitor (see [`TransportMonitor`]).
    fn with_transport_monitor(mut self, transport: Arc<TransportMonitor>) -> Self {
        self.transport = transport;
        self
    }

    /// Whether `session_id` is the session this connection serves. `false`
    /// before the session is named: nothing of this session's can be asked
    /// for a decision until a prompt goes out.
    async fn owns_session(&self, session_id: &str) -> bool {
        matches!(&*self.session_gate.lock().await, SessionGate::Named(own) if own == session_id)
    }

    /// Set the policy for permission requests arriving during a background
    /// hold. Only meaningful with a [`BackgroundHoldConfig`] on the driver.
    fn with_out_of_turn_permissions(mut self, policy: OutOfTurnPermissionPolicy) -> Self {
        self.out_of_turn_permissions = policy;
        self
    }

    /// A handler whose session is already named `session_id`, for tests that
    /// drive notifications without running `session/new`.
    #[cfg(test)]
    fn named(mut self, session_id: &str) -> Self {
        self.session_gate = Mutex::new(SessionGate::Named(session_id.to_string()));
        self
    }

    /// Name the ACP session this connection serves, then release the frames
    /// held for it, in arrival order, and drop the rest. Called once: before
    /// `session/load` goes out (its replay streams ahead of the response), or
    /// as soon as `session/new` answers. Frames stamped with the new session
    /// can beat that answer through the dispatch task (the Claude bridge
    /// sends `available_commands_update` right behind it), so the gate holds
    /// them rather than dropping them.
    async fn name_session(&self, session_id: &str) {
        self.name_session_into(session_id, Some(catch_up::CatchUpStage::Replay))
            .await;
    }

    /// [`Self::name_session`] for a connection that sends something else
    /// before its `session/load`: a catch-up stays held until
    /// [`Self::begin_replay`].
    async fn name_session_holding(&self, session_id: &str) {
        self.name_session_into(session_id, None).await;
    }

    /// A held catch-up's `session/load` is about to go out (see
    /// [`Self::name_session_holding`]): what arrives from here is its replay.
    /// Under the gate, as in [`Self::name_session`].
    async fn begin_replay(&self) {
        let _gate = self.session_gate.lock().await;
        self.set_catch_up_stage(catch_up::CatchUpStage::Replay)
            .await;
    }

    async fn name_session_into(&self, session_id: &str, stage: Option<catch_up::CatchUpStage>) {
        let mut gate = self.session_gate.lock().await;
        let (held, dropped) = match &mut *gate {
            SessionGate::Unnamed { held, dropped } => {
                (std::mem::take(held), dropped.remove(session_id))
            }
            SessionGate::Named(own) => {
                debug_assert!(false, "the ACP session is named once per connection");
                log::warn!("ACP session {own}: ignoring a second name ({session_id})");
                return;
            }
        };
        *gate = SessionGate::Named(session_id.to_string());
        self.transport.session_named();
        if let Some(dropped) = dropped {
            log::warn!(
                "ACP session {session_id}: dropped the oldest {dropped} of its frames received \
                 before it was named, past the {UNNAMED_GATE_FRAME_LIMIT}-frame limit"
            );
        }
        // Still holding the gate, so a frame arriving meanwhile waits behind
        // the held ones and arrival order is kept.
        for (frame_session_id, frame) in held {
            if frame_session_id != session_id {
                log::debug!(
                    "ACP session {session_id}: dropping a frame for another session \
                     ({frame_session_id}) received before this session was named"
                );
                continue;
            }
            if let Err(e) = self.dispatch_admitted(frame).await {
                log::warn!("ACP session {session_id}: a held frame failed on release: {e:?}");
            }
        }
        // Anything after the held frames follows the `session/load` about to
        // go out: a catch-up's replay. Still under the gate, so no frame can
        // slip in between.
        if let Some(stage) = stage {
            self.set_catch_up_stage(stage).await;
        }
    }

    /// Pass a frame stamped `session_id` through the own-session gate: hand
    /// it back when it belongs to this connection's session, drop it (logged
    /// at debug) when it names another, and hold it while the connection's
    /// session is still unnamed.
    async fn admit(&self, session_id: &str, frame: GatedFrame) -> Option<GatedFrame> {
        let mut gate = self.session_gate.lock().await;
        match &mut *gate {
            SessionGate::Named(own) if own == session_id => Some(frame),
            SessionGate::Named(own) => {
                log::debug!(
                    "ACP session {own}: dropping a frame for another session ({session_id}) \
                     relayed over this connection"
                );
                None
            }
            SessionGate::Unnamed { held, dropped } => {
                if held.len() >= UNNAMED_GATE_FRAME_LIMIT {
                    if let Some((dropped_session_id, _)) = held.pop_front() {
                        log::debug!(
                            "dropping the oldest frame held before the session was named \
                             (for {dropped_session_id})"
                        );
                        *dropped.entry(dropped_session_id).or_default() += 1;
                    }
                }
                held.push_back((session_id.to_string(), frame));
                None
            }
        }
    }

    /// Every gated entry point's first step: [`Self::admit`], then the
    /// frame's handling if it was admitted.
    async fn gate_and_dispatch(
        &self,
        session_id: &str,
        frame: GatedFrame,
    ) -> agent_client_protocol::Result<()> {
        match self.admit(session_id, frame).await {
            Some(frame) => self.dispatch_admitted(frame).await,
            None => Ok(()),
        }
    }

    /// Handle a frame the own-session gate has let through, live or on
    /// release from [`Self::name_session`].
    async fn dispatch_admitted(&self, frame: GatedFrame) -> agent_client_protocol::Result<()> {
        match frame {
            GatedFrame::Update(notification) => {
                let mut response = self.response.lock().await;
                self.session_notification_inner(notification, &mut response)
                    .await
            }
            GatedFrame::AsyncTask(notification) => self.apply_async_task_update(notification).await,
            GatedFrame::SdkMessage(params) => self.apply_sdk_message(params).await,
        }
    }

    /// Fix this connection's task-tracking mode, decided by the initialize
    /// response's capability mirror. Called exactly once, before
    /// `session/new` is sent, so no `session/update` can race the decision.
    fn set_task_tracking_mode(&self, mode: TaskTrackingMode) {
        let was_unset = self.task_tracking_mode.set(mode).is_ok();
        debug_assert!(was_unset, "task tracking mode is set once per connection");
    }

    fn task_tracking_mode(&self) -> TaskTrackingMode {
        self.task_tracking_mode.get().copied().unwrap_or_default()
    }

    /// The live-task signal the holding wait should see — the ids plus the
    /// named snapshot, from whichever set this connection's mode selects. Raw
    /// frames and typed updates both publish through this, so neither source
    /// can clobber the other's view; only typed mode can *name* its tasks, so
    /// raw mode pairs its ids with an empty list of rows.
    async fn mode_selected_task_snapshot(&self) -> LiveTaskSnapshot {
        let to_set = |ids: Vec<&str>| ids.into_iter().map(str::to_string).collect();
        match self.task_tracking_mode() {
            TaskTrackingMode::Raw => LiveTaskSnapshot {
                live_ids: to_set(self.background_tasks.lock().await.sorted_ids()),
                tasks: Vec::new(),
            },
            TaskTrackingMode::Typed => {
                let tasks = self.typed_tasks.lock().await;
                LiveTaskSnapshot {
                    live_ids: to_set(tasks.live_ids()),
                    tasks: tasks.live_snapshot(),
                }
            }
        }
    }

    /// Subscribe to the connection's background-activity signal.
    fn subscribe_background_activity(&self) -> watch::Receiver<BackgroundActivity> {
        self.background_activity_tx.subscribe()
    }

    /// Ask the caller whether a completed response satisfies its task. The
    /// writer still owns its current buffer here; teardown finalizes it later.
    async fn finish_completed_response(&self) {
        let already_requested = self.background_activity_tx.borrow().finish_requested;
        if !already_requested && self.writer.should_finish_after_response().await {
            self.background_activity_tx.send_modify(|activity| {
                activity.finish_requested = true;
            });
        }
    }

    async fn finalize_replay_if_idle(&self, timeout: Duration) -> bool {
        let mut phase = self.phase.lock().await;
        if let HandlerPhase::Replaying(buf) = &mut *phase {
            if buf.received_any && buf.last_notification_at.elapsed() >= timeout {
                let completed = buf.finalize_current();
                if completed {
                    self.replay_done.notify_one();
                }
                return true;
            }
        }
        false
    }

    /// Transition from Replaying to WaitingForPrompt.
    /// Extracts the replayed_tool_call_ids from the ReplayBuffer.
    async fn transition_to_waiting_for_prompt(&self) {
        let mut phase = self.phase.lock().await;
        let ids = match &mut *phase {
            HandlerPhase::Replaying(buf) => {
                let completed = buf.finalize_current();
                if completed {
                    self.replay_done.notify_one();
                }
                std::mem::take(&mut buf.replayed_tool_call_ids)
            }
            HandlerPhase::WaitingForPrompt { .. }
            | HandlerPhase::Live { .. }
            | HandlerPhase::BackgroundHolding { .. }
            | HandlerPhase::CatchingUp(_) => return,
        };
        *phase = HandlerPhase::WaitingForPrompt {
            replayed_tool_call_ids: ids,
        };
    }

    /// Transition from WaitingForPrompt, Replaying, or BackgroundHolding to
    /// Live — a prompt is about to be sent.
    ///
    /// Coming out of a hold, an open continuation record is handed to the new
    /// turn as `close_open_record`: the turn's first write closes it, so the
    /// continuation's text cannot bleed into the new turn's message.
    async fn transition_to_live(&self) {
        let mut phase = self.phase.lock().await;
        let (ids, close_open_record) = match &mut *phase {
            HandlerPhase::WaitingForPrompt {
                replayed_tool_call_ids,
            } => (std::mem::take(replayed_tool_call_ids), false),
            HandlerPhase::Replaying(buf) => {
                (std::mem::take(&mut buf.replayed_tool_call_ids), false)
            }
            HandlerPhase::BackgroundHolding {
                replayed_tool_call_ids,
                continuation,
                ..
            } => (
                std::mem::take(replayed_tool_call_ids),
                continuation.is_some(),
            ),
            HandlerPhase::Live { .. } | HandlerPhase::CatchingUp(_) => return,
        };
        *phase = HandlerPhase::Live {
            replayed_tool_call_ids: ids,
            message_id: None,
            close_open_record,
        };
    }

    /// Transition from Live to BackgroundHolding — the prompt resolved, but the
    /// connection stays up for background work, so everything that arrives from
    /// here on is an out-of-turn continuation.
    async fn transition_to_background_holding(&self) {
        self.response.lock().await.reset_output();
        // Only this hold's own evidence may name its continuation: neither a
        // raw frame's origin kind nor a settled task from before the hold.
        *self.autonomous_origin.lock().await = None;
        *self.woke_task_name.lock().await = None;
        let mut phase = self.phase.lock().await;
        let (ids, turn_message_id) = match &mut *phase {
            HandlerPhase::Live {
                replayed_tool_call_ids,
                message_id,
                ..
            } => (std::mem::take(replayed_tool_call_ids), message_id.take()),
            // A hold is only ever entered from a resolved live turn.
            HandlerPhase::Replaying(_)
            | HandlerPhase::WaitingForPrompt { .. }
            | HandlerPhase::BackgroundHolding { .. }
            | HandlerPhase::CatchingUp(_) => return,
        };
        *phase = HandlerPhase::BackgroundHolding {
            replayed_tool_call_ids: ids,
            turn_message_id,
            continuation: None,
        };
    }

    fn cancel_pending_permissions(&self) {
        self.permission_cancel_token.cancel();
    }

    /// A turn is about to be prompted: permission requests from here on wait
    /// on a fresh token of its own.
    fn begin_turn_permissions(&self) {
        *self.turn_permission_token.lock().unwrap() = self.permission_cancel_token.child_token();
    }

    /// Resolve the turn in flight's pending permission requests `Cancelled`,
    /// leaving the connection's token — and so the next turn's requests —
    /// untouched. Until [`Self::begin_turn_permissions`] rotates the token, a
    /// late request from the cancelled turn is answered `Cancelled` too.
    fn cancel_turn_permissions(&self) {
        self.turn_permission_token.lock().unwrap().cancel();
    }

    fn turn_permission_token(&self) -> CancellationToken {
        self.turn_permission_token.lock().unwrap().clone()
    }

    async fn is_replay_complete(&self) -> bool {
        let phase = self.phase.lock().await;
        match &*phase {
            HandlerPhase::Replaying(buf) => buf.is_complete(),
            HandlerPhase::WaitingForPrompt { .. }
            | HandlerPhase::Live { .. }
            | HandlerPhase::BackgroundHolding { .. }
            | HandlerPhase::CatchingUp(_) => true,
        }
    }
}

impl AcpNotificationHandler {
    /// Handle a `session/request_permission`.
    ///
    /// Two things beyond the in-turn path:
    ///
    /// - **Attribution.** A request that arrives while the connection is
    ///   holding for background work belongs to a background continuation, not
    ///   to the turn that already finished, and is tagged
    ///   [`AcpPermissionRequest::origin`] so clients present it that way.
    ///   [`OutOfTurnPermissionPolicy`] can resolve such a request without
    ///   prompting at all, so an unattended session can't wedge on a decision
    ///   nobody is there to make.
    /// - **Desync defense** ([claude-agent-acp#851]). An incoming permission id
    ///   is never assumed to map to state this client knows: a duplicate id, or
    ///   an out-of-turn id for a tool call that was never announced, is
    ///   answered defensively (reject, or `Cancelled` when the request offers
    ///   no rejection option) with a logged warning — rather than dispatched
    ///   and blocked on a correlation that may never resolve. This extends the
    ///   `permission_cancel_token` path, which already models responding
    ///   `Cancelled` as the safe default.
    ///
    /// [claude-agent-acp#851]: https://github.com/agentclientprotocol/claude-agent-acp/issues/851
    async fn request_permission(
        &self,
        args: RequestPermissionRequest,
    ) -> agent_client_protocol::Result<RequestPermissionResponse> {
        let turn_token = self.turn_permission_token();
        if turn_token.is_cancelled() {
            return Ok(RequestPermissionResponse::new(
                RequestPermissionOutcome::Cancelled,
            ));
        }

        let mut request = acp_permission_request_from_args(&args);
        request.origin = self.out_of_turn_origin().await;

        // Registered before anything can await a decision, so a duplicate is
        // recognized while the first request is still outstanding.
        if !self
            .pending_permissions
            .lock()
            .await
            .insert(request.tool_call_id.clone())
        {
            log::warn!(
                "ACP session {}: duplicate permission request for tool call {} while one is \
                 still pending — answering defensively (claude-agent-acp#851)",
                request.session_id,
                request.tool_call_id
            );
            return Ok(permission_response_for_decision(
                defensive_permission_decision(&request),
            ));
        }

        let response = self.resolve_permission(request.clone(), turn_token).await;
        self.pending_permissions
            .lock()
            .await
            .remove(&request.tool_call_id);
        Ok(response)
    }

    async fn resolve_permission(
        &self,
        request: AcpPermissionRequest,
        turn_token: CancellationToken,
    ) -> RequestPermissionResponse {
        if let Some(origin) = request.origin.clone() {
            // Out-of-turn: the tool call must be one this connection actually
            // saw announced, or there is nothing to correlate the request to.
            if !self
                .await_tool_call_announcement(&request.tool_call_id, PERMISSION_ANNOUNCEMENT_GRACE)
                .await
            {
                log::warn!(
                    "ACP session {}: out-of-turn permission request for unannounced tool call \
                     {} ({origin}) — answering defensively (claude-agent-acp#851)",
                    request.session_id,
                    request.tool_call_id
                );
                return permission_response_for_decision(defensive_permission_decision(&request));
            }

            let auto_decision = match self.out_of_turn_permissions {
                OutOfTurnPermissionPolicy::Prompt => None,
                OutOfTurnPermissionPolicy::AutoAllow => {
                    Some(autoapprove_permission_decision(&request))
                }
                OutOfTurnPermissionPolicy::AutoDeny => {
                    Some(defensive_permission_decision(&request))
                }
            };
            if let Some(decision) = auto_decision {
                log::info!(
                    "ACP session {}: auto-resolving {origin} permission request for tool call {} \
                     as {decision:?} ({:?} policy)",
                    request.session_id,
                    request.tool_call_id,
                    self.out_of_turn_permissions
                );
                return permission_response_for_decision(decision);
            }
            log::info!(
                "ACP session {}: presenting {origin} permission request for tool call {}",
                request.session_id,
                request.tool_call_id
            );
        }

        let decision = self.writer.request_permission(request, turn_token).await;
        permission_response_for_decision(decision)
    }

    /// The continuation origin tag when the handler is holding for background
    /// work, `None` during a live turn.
    async fn out_of_turn_origin(&self) -> Option<String> {
        let origin_kind = self.autonomous_origin.lock().await.clone();
        let woke_task_name = self.woke_task_name.lock().await.clone();
        let phase = self.phase.lock().await;
        matches!(&*phase, HandlerPhase::BackgroundHolding { .. }).then(|| {
            labeled_background_continuation_origin(
                origin_kind.as_deref(),
                woke_task_name.as_deref(),
            )
        })
    }

    /// Whether `tool_call_id` was announced by a `session/update` on this
    /// connection, waiting up to `grace` for an announcement still in flight.
    ///
    /// The announcement and the permission request are separate frames, so a
    /// legitimate request can beat its own `tool_call` update through the
    /// dispatcher; without the grace window that race would look exactly like
    /// the #851 desync and get a legitimate tool call denied.
    async fn await_tool_call_announcement(&self, tool_call_id: &str, grace: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + grace;
        loop {
            let announced = self.tool_call_announced.notified();
            // Register interest *before* the check so an announcement landing
            // between them still wakes this wait.
            tokio::pin!(announced);
            announced.as_mut().enable();
            if self
                .announced_tool_calls
                .lock()
                .await
                .contains(tool_call_id)
            {
                return true;
            }
            tokio::select! {
                _ = announced => {}
                _ = tokio::time::sleep_until(deadline) => {
                    return self.announced_tool_calls.lock().await.contains(tool_call_id);
                }
            }
        }
    }

    /// Record a tool-call id announced by a `session/update`, waking any
    /// permission request waiting to correlate against it.
    async fn announce_tool_call(&self, tool_call_id: &str) {
        if self
            .announced_tool_calls
            .lock()
            .await
            .insert(tool_call_id.to_string())
        {
            self.tool_call_announced.notify_waiters();
        }
    }

    /// Handles extension notifications, i.e. the `_claude/sdkMessage` frames
    /// carrying raw Claude Agent SDK messages (params `{ sessionId, message }`)
    /// requested via [`background_task_tracking_meta`]. Maintains the live
    /// background-task set and publishes it — with the frames-seen
    /// availability latch — to the post-turn holding wait.
    async fn ext_notification(
        &self,
        notification: ExtNotification,
    ) -> agent_client_protocol::Result<()> {
        if notification.method.as_ref() != CLAUDE_SDK_MESSAGE_METHOD {
            log::debug!(
                "Ignoring unrecognized ACP extension notification '{}'",
                notification.method
            );
            return Ok(());
        }
        let params: serde_json::Value = match serde_json::from_str(notification.params.get()) {
            Ok(params) => params,
            Err(e) => {
                log::warn!("Failed to parse {CLAUDE_SDK_MESSAGE_METHOD} params: {e}");
                return Ok(());
            }
        };
        match params
            .get("sessionId")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
        {
            Some(session_id) => {
                self.gate_and_dispatch(&session_id, GatedFrame::SdkMessage(params))
                    .await
            }
            None => self.apply_sdk_message(params).await,
        }
    }

    /// The body of [`Self::ext_notification`] for a `_claude/sdkMessage`
    /// frame the own-session gate admitted (or one carrying no session id).
    async fn apply_sdk_message(
        &self,
        params: serde_json::Value,
    ) -> agent_client_protocol::Result<()> {
        let Some(message) = params.get("message") else {
            log::warn!("{CLAUDE_SDK_MESSAGE_METHOD} params carried no message field");
            return Ok(());
        };

        {
            let mut tasks = self.background_tasks.lock().await;
            if tasks.apply_sdk_message(message) {
                let session_id = params
                    .get("sessionId")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("<unknown>");
                log::info!(
                    "ACP session {session_id}: live background tasks now [{}]",
                    tasks.sorted_ids().join(", ")
                );
            }
        }
        // In typed mode the raw stream still feeds the idle latch and the
        // attribution origin, but the task set the holding wait sees is the
        // typed one — a raw frame must not clobber its count.
        let snapshot = self.mode_selected_task_snapshot().await;
        // Attribution source for continuation records: the raw stream is the
        // only place the bridge names the *kind* of cycle a set of out-of-turn
        // `session/update`s belongs to.
        if let Some(kind) = sdk_message_origin_kind(message) {
            *self.autonomous_origin.lock().await = Some(kind);
        }
        // Any raw frame — the `init` availability probe included — both
        // proves the raw-SDK stream works on this connection and counts as
        // activity for the holding debounce. A frame that mentions a task
        // additionally latches `ever_started_task`, switching the holding
        // wait from the short taskless confirmation to the full drain
        // debounce for the rest of the connection; terminal edges re-stamp
        // the hold floor for the completion wake; a `session_state_changed`
        // frame moves the idle latch.
        let mentions_task = sdk_message_mentions_task(message);
        let task_settled = sdk_message_settles_task(message);
        let session_state = sdk_message_session_state(message);
        if message.get("type").and_then(serde_json::Value::as_str) == Some("result")
            && message
                .get("parent_tool_use_id")
                .is_none_or(serde_json::Value::is_null)
        {
            *self.last_result.lock().unwrap_or_else(|e| e.into_inner()) = Some(message.clone());
        }
        self.response
            .lock()
            .await
            .accept_result(self, &params)
            .await?;
        self.background_activity_tx.send_modify(|activity| {
            activity.sdk_frames_seen = true;
            activity.ever_started_task |= mentions_task || !snapshot.live_ids.is_empty();
            if task_settled {
                activity.settlement_seq = activity.settlement_seq.wrapping_add(1);
            }
            activity.live_tasks = snapshot.live_ids.len();
            activity.live_task_ids = snapshot.live_ids;
            activity.tasks = snapshot.tasks;
            if session_state.is_some() {
                activity.session_state = session_state;
            }
            activity.activity_seq = activity.activity_seq.wrapping_add(1);
        });
        Ok(())
    }

    /// Handle one typed asyncTasks `session/update` (the
    /// [`IncomingSessionUpdate::AsyncTask`] arm). Maintains the typed task
    /// set and publishes the mode-selected live count to the post-turn
    /// holding wait; counts as activity for the holding debounce, like every
    /// other notification on the connection.
    async fn async_task_update(
        &self,
        notification: AsyncTaskNotification,
    ) -> agent_client_protocol::Result<()> {
        let session_id = notification.session_id.to_string();
        self.gate_and_dispatch(&session_id, GatedFrame::AsyncTask(notification))
            .await
    }

    /// The body of [`Self::async_task_update`] once the own-session gate has
    /// admitted the update.
    async fn apply_async_task_update(
        &self,
        notification: AsyncTaskNotification,
    ) -> agent_client_protocol::Result<()> {
        if let AsyncTaskUpdate::Spawned {
            task_id,
            name,
            description,
            output_file_path,
            tool_call_id,
        } = &notification.update
        {
            log::info!(
                "ACP session {}: async task {task_id} spawned (name: {name:?}, description: \
                 {description:?}, output: {output_file_path:?}, tool call: {tool_call_id:?})",
                notification.session_id
            );
        }
        {
            let mut tasks = self.typed_tasks.lock().await;
            let membership_changed = tasks.apply(&notification.update);
            if membership_changed {
                log::info!(
                    "ACP session {}: live async tasks now [{}]",
                    notification.session_id,
                    tasks.live_ids().join(", ")
                );
            }
            // A task leaving the live set is what wakes a `task-notification`
            // continuation cycle, so remember its announced name (or that it
            // had none — a later unnamed settle must not inherit an earlier
            // task's name) to label the continuation with what woke it.
            if let AsyncTaskUpdate::StateUpdate { task_id, state } = &notification.update {
                if membership_changed && !state.is_live() {
                    *self.woke_task_name.lock().await = tasks.task_name(task_id);
                }
            }
        }
        let task_settled = matches!(
            &notification.update,
            AsyncTaskUpdate::StateUpdate { state, .. } if !state.is_live()
        );
        let snapshot = self.mode_selected_task_snapshot().await;
        self.background_activity_tx.send_modify(|activity| {
            activity.ever_started_task |= !snapshot.live_ids.is_empty();
            if task_settled {
                activity.settlement_seq = activity.settlement_seq.wrapping_add(1);
            }
            activity.live_tasks = snapshot.live_ids.len();
            activity.live_task_ids = snapshot.live_ids;
            activity.tasks = snapshot.tasks;
            activity.activity_seq = activity.activity_seq.wrapping_add(1);
        });
        Ok(())
    }

    async fn session_notification(
        &self,
        notification: SessionNotification,
    ) -> agent_client_protocol::Result<()> {
        let session_id = notification.session_id.to_string();
        self.gate_and_dispatch(&session_id, GatedFrame::Update(notification))
            .await
    }

    async fn session_notification_inner(
        &self,
        notification: SessionNotification,
        response: &mut response_completion::ResponseState,
    ) -> agent_client_protocol::Result<()> {
        // A bridge fallback may carry a different message id. Drop duplicated
        // text before it can open a new record and finalize the accepted note.
        if let SessionUpdate::AgentMessageChunk(chunk) = &notification.update {
            if let AcpContentBlock::Text(text) = &chunk.content {
                if response.suppress_fallback(&text.text) {
                    return Ok(());
                }
            }
        }
        // Every received update counts as activity for the post-turn holding
        // debounce — out-of-turn continuations stream as ordinary
        // session/updates, and the hold must not declare quiescence mid-burst.
        // Leave the settlement sequence intact: a pending terminal edge must
        // survive ordinary updates coalescing into the same watch snapshot.
        self.background_activity_tx.send_modify(|activity| {
            activity.activity_seq = activity.activity_seq.wrapping_add(1);
        });

        // Session state updates are forwarded regardless of phase.
        match &notification.update {
            SessionUpdate::SessionInfoUpdate(info) => {
                self.writer.on_session_info_update(info).await;
                return Ok(());
            }
            SessionUpdate::ConfigOptionUpdate(update) => {
                self.writer
                    .on_config_option_update(&update.config_options)
                    .await;
                return Ok(());
            }
            SessionUpdate::CurrentModeUpdate(update) => {
                self.writer
                    .record_acp_event_metadata(AcpEventMetadata {
                        event_kind: Some("current_mode_update".to_string()),
                        content: serialize_value(update),
                        ..Default::default()
                    })
                    .await;
                return Ok(());
            }
            SessionUpdate::AvailableCommandsUpdate(update) => {
                self.writer
                    .record_acp_event_metadata(AcpEventMetadata {
                        event_kind: Some("available_commands_update".to_string()),
                        content: serialize_value(update),
                        ..Default::default()
                    })
                    .await;
                return Ok(());
            }
            _ => {}
        }

        // Any tool call announced on this connection is the only state a later
        // `session/request_permission` can be correlated against (#851).
        if let Some(id) = notification_tool_call_id(&notification.update) {
            self.announce_tool_call(&id).await;
        }

        // Attribution evidence, read before the phase lock: a continuation
        // record is tagged with whatever the raw-SDK stream last named,
        // labeled with the typed task whose settling woke it when known.
        let origin_kind = self.autonomous_origin.lock().await.clone();
        let woke_task_name = self.woke_task_name.lock().await.clone();

        // Determine the action to take under the lock, then drop the lock
        // before calling into the writer to avoid holding it across await points.
        let decision = {
            let mut phase = self.phase.lock().await;

            match &mut *phase {
                // ── Replaying phase: accumulate chunks, match against DB ──
                HandlerPhase::Replaying(buf) => {
                    buf.last_notification_at = Instant::now();
                    buf.received_any = true;

                    // Record tool-call IDs for the safety-net.
                    if let Some(id) = notification_tool_call_id(&notification.update) {
                        buf.replayed_tool_call_ids.insert(id);
                    }

                    let completed = match &notification.update {
                        SessionUpdate::AgentMessageChunk(chunk) => {
                            if let AcpContentBlock::Text(text) = &chunk.content {
                                buf.push_text_chunk(
                                    "assistant",
                                    chunk.message_id.as_ref().map(|id| id.0.as_ref()),
                                    &text.text,
                                )
                            } else {
                                false
                            }
                        }
                        SessionUpdate::UserMessageChunk(chunk) => {
                            if let AcpContentBlock::Text(text) = &chunk.content {
                                buf.push_text_chunk(
                                    "user",
                                    chunk.message_id.as_ref().map(|id| id.0.as_ref()),
                                    &text.text,
                                )
                            } else {
                                false
                            }
                        }
                        SessionUpdate::ToolCall(tc) => {
                            buf.finalize_current();
                            buf.try_match(&ReplayEvent {
                                role: "tool_call".to_string(),
                                content: tc.title.clone(),
                                acp_message_id: None,
                                acp_tool_call_id: Some(tc.tool_call_id.0.to_string()),
                            })
                        }
                        SessionUpdate::ToolCallUpdate(update)
                            if update.fields.content.is_some() =>
                        {
                            buf.finalize_current();
                            buf.try_match(&ReplayEvent {
                                role: "tool_result".to_string(),
                                content: update
                                    .fields
                                    .content
                                    .as_ref()
                                    .and_then(|content| extract_content_preview(content))
                                    .unwrap_or_default(),
                                acp_message_id: None,
                                acp_tool_call_id: Some(update.tool_call_id.0.to_string()),
                            })
                        }
                        SessionUpdate::AgentThoughtChunk(_) => {
                            // Thinking is not persisted — ignore.
                            false
                        }
                        _ => false,
                    };

                    if completed {
                        self.replay_done.notify_one();
                    }
                    return Ok(());
                }

                // ── WaitingForPrompt phase: drop everything, record tool-call IDs ──
                HandlerPhase::WaitingForPrompt {
                    replayed_tool_call_ids,
                } => {
                    if let Some(id) = notification_tool_call_id(&notification.update) {
                        replayed_tool_call_ids.insert(id);
                    }
                    return Ok(());
                }

                // ── Live phase: determine action, then release lock ──
                HandlerPhase::Live {
                    replayed_tool_call_ids,
                    message_id,
                    close_open_record,
                } => {
                    // Safety net: drop notifications for tool-call IDs seen during replay.
                    if let Some(id) = notification_tool_call_id(&notification.update) {
                        if replayed_tool_call_ids.contains(&id) {
                            return Ok(());
                        }
                    }

                    let action = live_action_for_update(&notification.update);
                    // Remember the id this turn is streaming into so a hold
                    // entered after it can force its continuation elsewhere.
                    if let Some(Some(chunk_id)) = text_chunk_message_id(&notification.update) {
                        *message_id = Some(chunk_id.to_string());
                    }
                    // A continuation was open when this turn started: close it
                    // before the turn records anything, or the turn's message
                    // would absorb the continuation's text.
                    let close_record = *close_open_record && action.records_something();
                    if close_record {
                        *close_open_record = false;
                    }
                    LiveDecision {
                        close_open_record: close_record,
                        action,
                    }
                }

                // ── CatchingUp phase: an attach records what is new ──
                HandlerPhase::CatchingUp(ledger) => LiveDecision {
                    close_open_record: false,
                    action: ledger.action_for(&notification.update),
                },

                // ── BackgroundHolding phase: out-of-turn continuation ──
                HandlerPhase::BackgroundHolding {
                    replayed_tool_call_ids,
                    turn_message_id,
                    continuation,
                } => {
                    if let Some(id) = notification_tool_call_id(&notification.update) {
                        if replayed_tool_call_ids.contains(&id) {
                            return Ok(());
                        }
                    }

                    let mut action = live_action_for_update(&notification.update);
                    if !action.records_something() {
                        LiveDecision {
                            close_open_record: false,
                            action,
                        }
                    } else {
                        // Text from a different message than the open record is
                        // a second autonomous cycle: its own record, not an
                        // extension of the first.
                        let text_chunk = text_chunk_message_id(&notification.update);
                        let foreign_chunk = text_chunk.is_some_and(|chunk_id| {
                            continuation
                                .as_ref()
                                .is_some_and(|record| record.is_foreign_text_chunk(chunk_id))
                        });
                        let open_record = continuation.is_none() || foreign_chunk;
                        if open_record {
                            *continuation = Some(ContinuationRecord::new(
                                labeled_background_continuation_origin(
                                    origin_kind.as_deref(),
                                    woke_task_name.as_deref(),
                                ),
                            ));
                        }
                        let record = continuation.as_mut().expect("record opened above");
                        let boundary_id = text_chunk.map(|chunk_id| {
                            record.text_message_id(chunk_id, turn_message_id.as_deref())
                        });
                        action.attribute_to(&record.origin, boundary_id.as_deref());
                        LiveDecision {
                            close_open_record: open_record,
                            action,
                        }
                    }
                }
            }
            // phase lock is dropped here
        };

        // A new record starts by closing whatever message was open, so the
        // writer's next append lands in a row of its own.
        if decision.close_open_record {
            self.writer.finalize().await;
            response.close_message();
        }

        // Execute the live action without holding the phase lock.
        match decision.action {
            LiveAction::AppendText { text, metadata } => {
                // The provider's own id, not a continuation record's: only it
                // says whether this chunk extends the message a tool call cut.
                let chunk_id = text_chunk_message_id(&notification.update).flatten();
                if response.completed {
                    self.writer.finalize().await;
                    response.close_message();
                    response.completed = false;
                } else if response.interrupted {
                    if chunk_id.is_some() && chunk_id == response.message_id.as_deref() {
                        self.writer.resume_interrupted_text().await;
                        response.interrupted = false;
                    } else {
                        response.close_message();
                    }
                }
                response.message_id = chunk_id.map(str::to_string);
                response.text.push_str(&text);
                self.writer.append_text(&text).await;
                self.writer.record_acp_event_metadata(metadata).await;
            }
            LiveAction::RecordAcpEvent(metadata) => {
                self.writer.record_acp_event_metadata(metadata).await;
            }
            LiveAction::RecordToolCall {
                id,
                title,
                raw_input,
                metadata,
            } => {
                // Keep the streamed text: the next chunk decides whether this
                // call ended the message or interrupted it. Marked
                // unconditionally, like the writer's own flag in
                // `record_tool_call`: with an empty buffer there is no message
                // id to match, so the next chunk just closes nothing.
                response.interrupted = true;
                self.writer
                    .record_tool_call(&id, &title, raw_input.as_ref())
                    .await;
                self.writer.record_tool_call_metadata(metadata).await;
            }
            LiveAction::ToolCallUpdate {
                id,
                title,
                raw_input,
                result,
                metadata,
            } => {
                if title.is_some() || raw_input.is_some() {
                    self.writer
                        .update_tool_call_title(&id, title.as_deref(), raw_input.as_ref())
                        .await;
                }
                self.writer.record_tool_call_metadata(metadata).await;
                if let Some(preview) = result {
                    self.writer.record_tool_result(&id, &preview).await;
                }
            }
            LiveAction::Ignore => {
                log::debug!("Ignoring session update: {:?}", notification.update);
            }
            LiveAction::Drop => {}
        }
        Ok(())
    }
}

/// What one `session/update` records, decided under the handler's phase lock
/// and executed once the lock is dropped (the writer must never be called with
/// it held).
enum LiveAction {
    AppendText {
        text: String,
        metadata: AcpEventMetadata,
    },
    RecordAcpEvent(AcpEventMetadata),
    RecordToolCall {
        id: String,
        title: String,
        raw_input: Option<serde_json::Value>,
        metadata: AcpToolCallMetadata,
    },
    ToolCallUpdate {
        id: String,
        title: Option<String>,
        raw_input: Option<serde_json::Value>,
        result: Option<String>,
        metadata: AcpToolCallMetadata,
    },
    Ignore,
    Drop,
}

impl LiveAction {
    /// Whether this action writes anything at all — an update that records
    /// nothing needs neither a continuation record nor a message boundary.
    fn records_something(&self) -> bool {
        !matches!(self, LiveAction::Ignore | LiveAction::Drop)
    }

    /// Attribute what this action records to a background continuation: the
    /// origin tag on every row, plus the record's own ACP message id on
    /// streamed text so the continuation is a distinct message boundary.
    fn attribute_to(&mut self, origin: &str, message_id: Option<&str>) {
        match self {
            LiveAction::AppendText { metadata, .. } | LiveAction::RecordAcpEvent(metadata) => {
                metadata.origin = Some(origin.to_string());
                if let Some(id) = message_id {
                    metadata.message_id = Some(id.to_string());
                }
            }
            LiveAction::RecordToolCall { metadata, .. }
            | LiveAction::ToolCallUpdate { metadata, .. } => {
                metadata.origin = Some(origin.to_string());
            }
            LiveAction::Ignore | LiveAction::Drop => {}
        }
    }
}

/// The handler's decision for one update: what to record, and whether to close
/// the currently-open message record first (a message-boundary change).
struct LiveDecision {
    close_open_record: bool,
    action: LiveAction,
}

/// Map a `session/update` to what it records. Shared by the `Live` and
/// `BackgroundHolding` phases — an out-of-turn continuation streams the same
/// update kinds as a live turn, and only its attribution differs.
fn live_action_for_update(update: &SessionUpdate) -> LiveAction {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => {
            let metadata = message_chunk_metadata("agent_message_chunk", chunk);
            if let AcpContentBlock::Text(text) = &chunk.content {
                LiveAction::AppendText {
                    text: text.text.clone(),
                    metadata,
                }
            } else {
                LiveAction::RecordAcpEvent(metadata)
            }
        }
        SessionUpdate::UserMessageChunk(chunk) => {
            LiveAction::RecordAcpEvent(message_chunk_metadata("user_message_chunk", chunk))
        }
        SessionUpdate::ToolCall(tool_call) => {
            let id = tool_call.tool_call_id.0.to_string();
            LiveAction::RecordToolCall {
                id: id.clone(),
                title: tool_call.title.clone(),
                raw_input: tool_call.raw_input.clone(),
                metadata: AcpToolCallMetadata {
                    event_kind: Some("tool_call".to_string()),
                    tool_call_id: Some(id),
                    tool_kind: serialize_as_string(&tool_call.kind),
                    tool_status: serialize_as_string(&tool_call.status),
                    raw_input: tool_call.raw_input.clone(),
                    raw_output: tool_call.raw_output.clone(),
                    content: serialize_non_empty(&tool_call.content),
                    locations: serialize_non_empty(&tool_call.locations),
                    ..Default::default()
                },
            }
        }
        SessionUpdate::ToolCallUpdate(update) => {
            let tc_id = update.tool_call_id.0.to_string();
            let title = update.fields.title.clone();
            let raw_input = update.fields.raw_input.clone();
            let metadata = AcpToolCallMetadata {
                event_kind: Some("tool_call_update".to_string()),
                tool_call_id: Some(tc_id.clone()),
                tool_kind: update.fields.kind.as_ref().and_then(serialize_as_string),
                tool_status: update.fields.status.as_ref().and_then(serialize_as_string),
                raw_input: raw_input.clone(),
                raw_output: update.fields.raw_output.clone(),
                content: update
                    .fields
                    .content
                    .as_ref()
                    .and_then(|content| serialize_non_empty(content)),
                locations: update
                    .fields
                    .locations
                    .as_ref()
                    .and_then(|locations| serialize_non_empty(locations)),
                ..Default::default()
            };
            let result = update
                .fields
                .content
                .as_ref()
                .and_then(|c| extract_content_preview(c));
            if title.is_some()
                || raw_input.is_some()
                || result.is_some()
                || metadata.has_update_fields()
            {
                LiveAction::ToolCallUpdate {
                    id: tc_id,
                    title,
                    raw_input,
                    result,
                    metadata,
                }
            } else {
                LiveAction::Drop
            }
        }
        SessionUpdate::UsageUpdate(update) => {
            LiveAction::RecordAcpEvent(usage_update_metadata(update))
        }
        SessionUpdate::Plan(plan) => LiveAction::RecordAcpEvent(AcpEventMetadata {
            event_kind: Some("plan_update".to_string()),
            content: serialize_value(plan),
            ..Default::default()
        }),
        _ => LiveAction::Ignore,
    }
}

/// Whether an update streams text into a message record — and the ACP message
/// id the provider gave it, if any.
///
/// `None` for updates that stream no text: only text chunks define a message
/// boundary, because only they are appended into a message row.
fn text_chunk_message_id(update: &SessionUpdate) -> Option<Option<&str>> {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => {
            matches!(chunk.content, AcpContentBlock::Text(_))
                .then(|| chunk.message_id.as_ref().map(|id| id.0.as_ref()))
        }
        _ => None,
    }
}

/// The autonomous-cycle `origin.kind` a raw `_claude/sdkMessage` frame reveals,
/// if any.
///
/// The bridge stamps `origin` on the frames of a cycle the model ran on its own
/// (`assistant`/`result`), which is the precise attribution for a continuation.
/// A `task_notification` system frame carries no `origin` of its own, but a
/// settled background task is exactly what wakes a `task-notification` cycle,
/// so it stands in for one.
fn sdk_message_origin_kind(message: &serde_json::Value) -> Option<String> {
    if let Some(kind) = message
        .pointer("/origin/kind")
        .and_then(serde_json::Value::as_str)
    {
        return Some(kind.to_string());
    }
    let is_task_notification = message.get("type").and_then(serde_json::Value::as_str)
        == Some("system")
        && message.get("subtype").and_then(serde_json::Value::as_str)
            == Some(TASK_NOTIFICATION_SUBTYPE);
    is_task_notification.then(|| TASK_NOTIFICATION_ORIGIN.to_string())
}

#[cfg(test)]
fn permission_decision_for_options(
    options: &[SchemaPermissionOption],
    cancelled: bool,
) -> AcpPermissionDecision {
    if cancelled {
        return AcpPermissionDecision::Cancelled;
    }

    let request = AcpPermissionRequest {
        request_id: "test-request".to_string(),
        session_id: "test-session".to_string(),
        tool_call_id: "test-tool-call".to_string(),
        tool_title: None,
        tool_kind: None,
        tool_status: None,
        raw_input: None,
        raw_output: None,
        content: None,
        locations: None,
        options: options
            .iter()
            .map(acp_permission_option_from_schema)
            .collect(),
        raw_request: None,
        origin: None,
    };

    autoapprove_permission_decision(&request)
}

#[cfg(test)]
fn permission_response_for_options(
    options: &[agent_client_protocol::schema::v1::PermissionOption],
    cancelled: bool,
) -> RequestPermissionResponse {
    permission_response_for_decision(permission_decision_for_options(options, cancelled))
}

fn permission_response_for_decision(decision: AcpPermissionDecision) -> RequestPermissionResponse {
    match decision {
        AcpPermissionDecision::Cancelled => {
            RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
        }
        AcpPermissionDecision::Selected { option_id } => {
            RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(PermissionOptionId::new(option_id)),
            ))
        }
    }
}

fn acp_permission_option_from_schema(option: &SchemaPermissionOption) -> AcpPermissionOption {
    AcpPermissionOption {
        option_id: option.option_id.0.as_ref().to_string(),
        name: option.name.clone(),
        kind: option.kind.into(),
    }
}

fn acp_permission_request_from_args(args: &RequestPermissionRequest) -> AcpPermissionRequest {
    let tool = &args.tool_call;
    let tool_call_id = tool.tool_call_id.0.as_ref().to_string();
    let request_counter = PERMISSION_REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    AcpPermissionRequest {
        request_id: format!(
            "{}:{tool_call_id}:{request_counter}",
            args.session_id.0.as_ref()
        ),
        session_id: args.session_id.0.as_ref().to_string(),
        tool_call_id,
        tool_title: tool.fields.title.clone(),
        tool_kind: tool.fields.kind.as_ref().and_then(serialize_as_string),
        tool_status: tool.fields.status.as_ref().and_then(serialize_as_string),
        raw_input: tool.fields.raw_input.clone(),
        raw_output: tool.fields.raw_output.clone(),
        content: tool
            .fields
            .content
            .as_ref()
            .and_then(|content| serialize_non_empty(content)),
        locations: tool
            .fields
            .locations
            .as_ref()
            .and_then(|locations| serialize_non_empty(locations)),
        options: args
            .options
            .iter()
            .map(acp_permission_option_from_schema)
            .collect(),
        raw_request: serialize_value(args),
        // Set by the caller from the handler phase: the wire frame says
        // nothing about whether a turn is still live.
        origin: None,
    }
}

/// Extract the tool-call ID from a session update, if it carries one.
fn notification_tool_call_id(update: &SessionUpdate) -> Option<String> {
    match update {
        SessionUpdate::ToolCall(tc) => Some(tc.tool_call_id.0.to_string()),
        SessionUpdate::ToolCallUpdate(tcu) => Some(tcu.tool_call_id.0.to_string()),
        _ => None,
    }
}

fn message_chunk_metadata(event_kind: &str, chunk: &ContentChunk) -> AcpEventMetadata {
    AcpEventMetadata {
        event_kind: Some(event_kind.to_string()),
        message_id: chunk.message_id.as_ref().map(|id| id.0.to_string()),
        content: serialize_value(chunk),
        ..Default::default()
    }
}

fn usage_update_metadata<T: serde::Serialize>(update: &T) -> AcpEventMetadata {
    AcpEventMetadata {
        event_kind: Some("usage_update".to_string()),
        usage: serialize_value(update),
        content: serialize_value(update),
        ..Default::default()
    }
}

fn prompt_response_metadata(response: &PromptResponse) -> Option<AcpEventMetadata> {
    let usage = response.usage.as_ref().and_then(serialize_value);
    usage.as_ref()?;

    Some(AcpEventMetadata {
        event_kind: Some("prompt_response".to_string()),
        message_id: None,
        usage,
        content: serialize_value(response),
        origin: None,
    })
}

/// Structured prompt-failure payload. The JSON-RPC error's `data` carries
/// provider details (e.g. `errorKind`) that recovery logic needs after the
/// error has been flattened into display text.
fn prompt_error_metadata(error: &agent_client_protocol::Error) -> AcpEventMetadata {
    AcpEventMetadata {
        event_kind: Some("prompt_error".to_string()),
        message_id: None,
        usage: None,
        content: serialize_value(error),
        origin: None,
    }
}

fn send_session_cancel(
    connection: &ConnectionTo<Agent>,
    acp_session_id: &str,
) -> Result<(), String> {
    connection
        .send_notification(CancelNotification::new(acp_session_id.to_string()))
        .map_err(|e| format!("Failed to send ACP session/cancel: {e:?}"))
}

/// Serve one queued per-task stop: send `_session/async_task/stop` for the
/// task and schedule the agent's `{stopped}` answer onto the request's reply
/// channel. Never awaits the answer inline — the holding wait dispatches this
/// from its select loop, and a slow bridge must not stall the hold's other
/// exits. A caller whose reply channel drops unanswered (connection teardown
/// discards the scheduled callback) reads that as the connection closing.
fn serve_async_task_stop(
    connection: &ConnectionTo<Agent>,
    setup: &AcpSessionSetup,
    our_session_id: &str,
    request: StopAsyncTaskRequest,
) {
    let StopAsyncTaskRequest { task_id, reply } = request;
    log::info!(
        "ACP session {our_session_id}: stopping async task {task_id} (session/cancel untouched)"
    );
    let message = match async_task_stop_message(&setup.agent_session_id, &task_id) {
        Ok(message) => message,
        Err(e) => {
            let _ = reply.send(Err(format!(
                "Failed to build async task stop request: {e:?}"
            )));
            return;
        }
    };
    let session_id = our_session_id.to_string();
    let scheduled =
        connection
            .send_request(message)
            .on_receiving_result(move |result| async move {
                let outcome = async_task_stop_outcome(result);
                match &outcome {
                    Ok(stopped) => log::info!(
                        "ACP session {session_id}: async task {task_id} stop answered \
                     (stopped: {stopped})"
                    ),
                    Err(e) => {
                        log::warn!("ACP session {session_id}: async task {task_id} stop: {e}")
                    }
                }
                let _ = reply.send(outcome);
                Ok(())
            });
    if let Err(e) = scheduled {
        // The reply sender moved into the callback and drops with it, which
        // already answers the caller; the send failure is only loggable here.
        log::warn!("ACP session {our_session_id}: failed to send async task stop: {e:?}");
    }
}

/// Serve one queued steer from inside a live turn: send `_session/steering`
/// for the message and schedule the agent's answer onto the request's reply
/// channel. Never awaits the answer inline, for the same reason as
/// [`serve_async_task_stop`] — the live turn's select must stay free to see
/// the prompt resolve, the cancel, or the next control request.
///
/// The user message is persisted in the response callback, and only on
/// `injected`: the callback runs under the connection's ordered-response
/// barrier, so the assistant message open at that moment is finalized and the
/// user row written before any later frame from the agent can be dispatched
/// — the transcript reads assistant → user → assistant with no interleaving
/// window — while a `promptRequired` or failed steer leaves no row behind for
/// the caller's fallback delivery to duplicate.
///
/// The answer is bounded by [`STEER_ACK_TIMEOUT`]: the caller's reply sender
/// sits in a slot that the response callback and a timer race for, and only
/// the one that takes it answers. The timer answers
/// [`SteerError::Unacknowledged`] — the one steer failure that does not mean
/// "not delivered", so the caller knows not to re-send the text by another
/// route. A `_session/steering` answer that lands after the timer has
/// answered is logged and otherwise ignored — in particular it persists no
/// user row, because the caller has by then reported the message as possibly
/// delivered and left the transcript to the user to check.
#[allow(clippy::too_many_arguments)]
fn serve_steer(
    connection: &ConnectionTo<Agent>,
    setup: &AcpSessionSetup,
    handler: &Arc<AcpNotificationHandler>,
    our_session_id: &str,
    prompt: String,
    images: Vec<PromptImage>,
    attachment_ids: Vec<String>,
    reply: oneshot::Sender<Result<SteerOutcome, SteerError>>,
) {
    if !setup.steering_supported {
        let _ = reply.send(Err(SteerError::Refused(
            "Steering not available: agent does not advertise steering".to_string(),
        )));
        return;
    }
    log::info!("ACP session {our_session_id}: steering the turn in flight");
    let supports_images = setup.agent_capabilities.prompt_capabilities.image;
    let content_blocks = build_prompt_content_blocks(&prompt, &images, supports_images);
    let message = match steering_message(&setup.agent_session_id, content_blocks) {
        Ok(message) => message,
        Err(e) => {
            let _ = reply.send(Err(SteerError::Refused(format!(
                "Failed to build steering request: {e:?}"
            ))));
            return;
        }
    };
    let handler = Arc::clone(handler);
    let session_id = our_session_id.to_string();
    let reply_slot = Arc::new(std::sync::Mutex::new(Some(reply)));
    let timed_out_slot = Arc::clone(&reply_slot);
    let timed_out_session_id = session_id.clone();
    let scheduled =
        connection
            .send_request(message)
            .on_receiving_result(move |result| async move {
                let outcome = steer_outcome(result);
                let Some(reply) = reply_slot.lock().unwrap().take() else {
                    log::warn!(
                        "ACP session {session_id}: steer answered {outcome:?} after the \
                         {}s timeout already failed it; ignoring the late answer",
                        STEER_ACK_TIMEOUT.as_secs()
                    );
                    return Ok(());
                };
                match &outcome {
                    Ok(outcome) => {
                        log::info!("ACP session {session_id}: steer answered {outcome:?}");
                        handler.writer.finalize().await;
                        handler.response.lock().await.detach_message();
                        handler
                            .writer
                            .record_user_message(&prompt, &images, &attachment_ids)
                            .await;
                    }
                    Err(e) => log::warn!("ACP session {session_id}: steer not injected: {e}"),
                }
                let _ = reply.send(outcome);
                Ok(())
            });
    if let Err(e) = scheduled {
        // The reply sender moved into the callback and drops with it, which
        // already answers the caller; the send failure is only loggable here.
        log::warn!("ACP session {our_session_id}: failed to send steering request: {e:?}");
        return;
    }
    // The timer runs on the connection's task set, like the permission
    // handler's decision, so it is dropped with the connection: a steer the
    // teardown drain answers is not answered a second time here.
    let timer = connection.spawn(async move {
        tokio::time::sleep(STEER_ACK_TIMEOUT).await;
        if let Some(reply) = timed_out_slot.lock().unwrap().take() {
            log::warn!(
                "ACP session {timed_out_session_id}: agent did not answer the steer within {}s",
                STEER_ACK_TIMEOUT.as_secs()
            );
            let _ = reply.send(Err(SteerError::Unacknowledged {
                timeout: STEER_ACK_TIMEOUT,
            }));
        }
        Ok(())
    });
    if let Err(e) = timer {
        log::warn!("ACP session {our_session_id}: failed to arm the steer timeout: {e:?}");
    }
}

// =============================================================================
// Protocol helpers
// =============================================================================

/// How long an interrupt gives the agent to answer the in-flight
/// `session/prompt` after `session/cancel` before giving up on the re-prompt:
/// a bridge that cannot acknowledge a cancel should not be handed a second
/// prompt, so the turn then settles cancelled, as a plain cancel would.
///
/// Longer than the in-turn cancel's 5 s bound on the same response because
/// the cost of expiring is different: a plain cancel that times out loses
/// nothing the user wanted, an interrupt that times out drops the message it
/// was made for. claude-agent-acp 0.95 answered the cancel of a turn with a
/// `sleep 1` shell call in flight only after ~4 s — it lets the tool wind
/// down first — and real tool calls run longer than that.
pub const INTERRUPT_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a steer waits for the agent's `_session/steering` answer before
/// the request fails as [`SteerError::Unacknowledged`]. The same bound as
/// [`INTERRUPT_ACK_TIMEOUT`], for the same reason: a bridge that takes the
/// frame and never answers while the turn runs on must not wedge the caller's
/// tool call (which has no keepalive of its own). Expiring is not a licence
/// to re-send — the bridge may have injected the message anyway — which is
/// why the caller gets a distinct error rather than a refusal.
const STEER_ACK_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the holding wait gives the bridge to process a `session/cancel`
/// before teardown. Out-of-turn there is no prompt response to await, so this
/// bounded courtesy drain mirrors the in-turn cancel's bounded response wait
/// (which the bridge answers by aborting the turn).
const HOLDING_CANCEL_DRAIN: Duration = Duration::from_millis(500);

/// Whether the background work a hold waits for is still going, as far as
/// the connection last saw: tasks live, or a continuation cycle busy.
fn background_work_live(activity: &BackgroundActivity) -> bool {
    activity.live_tasks > 0 || activity.session_state == Some(SdkSessionState::Busy)
}

/// How long a Stop waits for the agent to answer the turn's prompt after
/// `session/cancel` before settling cancelled anyway (and reporting
/// [`SessionSettled::cancel_unacknowledged`]).
const CANCEL_ACK_DEADLINE: Duration = Duration::from_secs(5);

/// How one prompt turn ended, from the session loop's point of view.
enum TurnStep {
    /// The turn ran to its own stop reason (or the user cancelled it).
    Settled(AgentRunOutcome),
    /// The turn was cancelled on behalf of a new message, which is the next
    /// turn on this connection. A turn boundary, not a session end.
    Interrupted(QueuedSessionTurn),
}

// Hand-written for the same reason as [`HoldOutcome`]'s: the queued turn
// carries reply channels, not `Debug` types.
impl std::fmt::Debug for TurnStep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TurnStep::Settled(outcome) => f.debug_tuple("Settled").field(outcome).finish(),
            TurnStep::Interrupted(turn) => f
                .debug_struct("Interrupted")
                .field("prompt", &turn.prompt)
                .finish_non_exhaustive(),
        }
    }
}

/// Terminal decisions of the holding wait's timer core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldSettle {
    Quiescent,
    HeldUntilCap,
}

/// How a post-turn holding wait ended.
enum HoldOutcome {
    /// The caller accepted the completed response, regardless of live tasks.
    ResponseComplete,
    /// The background task set drained and the debounce elapsed — safe to
    /// tear down.
    Quiescent,
    /// The hard cap expired before quiescence could be confirmed.
    HeldUntilCap,
    /// A new prompt arrived; re-enter a live turn on this connection.
    NewTurn(QueuedSessionTurn),
    /// The user cancelled the session.
    Cancelled,
    /// The agent process exited (stderr EOF) while holding.
    ChildExited,
    /// The transport went away while holding (see [`TransportMonitor`]),
    /// including a detach.
    TransportLost,
}

// Hand-written so the queued turn (which carries a reply channel, not a
// `Debug` type) doesn't have to be printable.
impl std::fmt::Debug for HoldOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            HoldOutcome::ResponseComplete => "ResponseComplete",
            HoldOutcome::Quiescent => "Quiescent",
            HoldOutcome::HeldUntilCap => "HeldUntilCap",
            HoldOutcome::NewTurn(_) => "NewTurn",
            HoldOutcome::Cancelled => "Cancelled",
            HoldOutcome::ChildExited => "ChildExited",
            HoldOutcome::TransportLost => "TransportLost",
        })
    }
}

/// Pure decision core for the post-turn holding wait
/// ([`hold_for_background_quiescence`] drives it; unit tests exercise it
/// directly).
///
/// Tracks the two teardown clocks against the live background-task signal:
///
/// - **Quiescence** requires the mode-selected task set to be empty *and* the
///   debounce window to pass with no activity. The debounce is only ever a
///   secondary confirmation on an already-empty set — never the sole gate.
///   Any activity resets it; the set repopulating (a task re-start) disarms
///   it entirely, re-arming the hold. In raw mode the empty set is only
///   trusted once the raw-SDK stream has proven itself (at least one
///   `_claude/sdkMessage` frame this connection), and a set that actually
///   drained confirms with the full debounce — a connection that never
///   mentioned a task confirms with the short taskless one. In typed mode
///   the mirrored asyncTasks capability replaces the stream proof — it is
///   the contract that the lifecycle will be published, with terminal states
///   guaranteed even against a dying bridge — and the spawn announcement
///   rides the tool result mid-turn, so anything the turn launched was
///   announced before the prompt resolved: the short debounce always
///   suffices, absorbing only frame-ordering slop.
/// - **The idle latch** additionally refuses quiescence while the last
///   `session_state_changed` frame said busy: the task set empties on the
///   terminal edge at the very instant a continuation cycle starts, so the
///   SDK's own liveness signal — not the debounce — is what protects a
///   running continuation. Advisory in both modes: a stream that never
///   carries the frame (a non-Claude asyncTasks agent has no raw stream at
///   all) leaves it `None`, which blocks nothing. And stale-bounded: the
///   busy reading's release rides a single trailing `idle` frame, so
///   instead of blocking outright it stretches the required quiet window to
///   [`BackgroundHoldConfig::idle_latch_staleness`] — one lost release
///   costs each hold at most that window, not the cap, while a live
///   continuation keeps resetting the window with its own traffic.
/// - **The cap** bounds every hold, and in typed mode also bounds a
///   task parked in `paused`. It is assembled per task rather than armed once
///   at hold entry: each live id starts its own
///   [`BackgroundHoldConfig::hold_cap`] when this state first observes it, and
///   the hold floor is re-stamped when any task settles so the completion wake
///   has time to spawn the next batch. The effective cap is the latest of the
///   live tasks' deadlines (never earlier than `base_deadline`, never later
///   than `ceiling_deadline`). An out-of-turn continuation chain is not one
///   task — a shell spawned twenty-nine minutes in deserves the same budget as
///   the first one, and a wake landing after the original floor deserves time
///   to run its continuation — while a task hung since hold entry still keeps
///   its own deadline unless another task actually settles. In raw mode, when
///   no raw SDK frame has arrived
///   the empty set is uninformative (an older bridge or a rejected filter
///   looks identical to "no background work ever started"), so quiescence is
///   never declared and the cap is the only clock — the fallback rule: never
///   trust debounce alone. [`run_acp_session`] never enters the hold in that
///   state (an unproven stream at prompt-resolve means no frame will ever
///   come, so it skips straight to teardown); the rule remains here as
///   defense in depth.
struct HoldingState {
    config: BackgroundHoldConfig,
    /// How this connection tracks tasks — decides the quiescence predicate.
    mode: TaskTrackingMode,
    /// The floor under the effective cap: initially hold entry + `hold_cap`,
    /// then advanced to `settle time + hold_cap` whenever a task leaves the
    /// live set. It bounds a hold that never sees a task, and gives the
    /// continuation woken by a terminal task edge time to spawn the next batch
    /// even after the entry-time floor has passed.
    base_deadline: tokio::time::Instant,
    /// The absolute bound on the whole hold: hold entry + `hold_ceiling`.
    /// Without it, per-task deadlines let a chain that spawns one task per
    /// budget hold the session open forever.
    ceiling_deadline: tokio::time::Instant,
    /// Each live task's own deadline, stamped `now + hold_cap` the first time
    /// this state sees its id and dropped when the id leaves the live set.
    /// Re-observing an id never re-stamps it: that is what keeps a hung task
    /// from being reprieved by its own progress frames.
    task_deadlines: HashMap<String, tokio::time::Instant>,
    /// When the connection last showed activity (any notification).
    quiet_since: tokio::time::Instant,
    live_tasks: usize,
    sdk_frames_seen: bool,
    ever_started_task: bool,
    /// Settlement counter at entry or the last observation, independent of
    /// ordinary activity so continuation traffic cannot renew the floor.
    last_settle_seq: u64,
    session_state: Option<SdkSessionState>,
}

impl HoldingState {
    fn new(
        config: BackgroundHoldConfig,
        mode: TaskTrackingMode,
        now: tokio::time::Instant,
        initial: &BackgroundActivity,
    ) -> Self {
        let mut state = Self {
            mode,
            base_deadline: now + config.hold_cap,
            ceiling_deadline: now + config.hold_ceiling,
            task_deadlines: HashMap::new(),
            quiet_since: now,
            live_tasks: initial.live_tasks,
            sdk_frames_seen: initial.sdk_frames_seen,
            ever_started_task: initial.ever_started_task || initial.live_tasks > 0,
            last_settle_seq: initial.settlement_seq,
            session_state: initial.session_state,
            config,
        };
        state.track_task_deadlines(now, &initial.live_task_ids, false);
        state
    }

    /// Fold in a new activity observation: resets the debounce clock, gives
    /// any newly-seen task its own cap, and re-arms/disarms quiescence from
    /// the task set and the idle latch.
    fn observe(&mut self, now: tokio::time::Instant, activity: &BackgroundActivity) {
        self.quiet_since = now;
        self.live_tasks = activity.live_tasks;
        self.session_state = activity.session_state;
        let task_settled = activity.settlement_seq != self.last_settle_seq;
        self.track_task_deadlines(now, &activity.live_task_ids, task_settled);
        self.last_settle_seq = activity.settlement_seq;
        // Availability and task history latch: once frames have arrived on
        // this connection the stream is proven — and once a task has been
        // seen the taskless fast path is off — whatever later snapshots say.
        self.sdk_frames_seen |= activity.sdk_frames_seen;
        self.ever_started_task |= activity.ever_started_task || activity.live_tasks > 0;
    }

    /// Reconcile the per-task deadlines against a live set: start the clock
    /// on ids seen for the first time, forget the ones that have settled, and
    /// re-stamp the hold floor on any terminal edge. Dropping settled ids is
    /// what makes the cap collapse back toward a hung survivor's own deadline
    /// instead of trailing every task the session ever ran; advancing the
    /// floor keeps that collapse from killing the completion wake before it
    /// can spawn follow-up work.
    fn track_task_deadlines(
        &mut self,
        now: tokio::time::Instant,
        live_ids: &BTreeSet<String>,
        task_settled: bool,
    ) {
        let saw_settle =
            task_settled || self.task_deadlines.keys().any(|id| !live_ids.contains(id));
        self.task_deadlines.retain(|id, _| live_ids.contains(id));
        if saw_settle {
            self.base_deadline = self.base_deadline.max(now + self.config.hold_cap);
        }
        for id in live_ids {
            self.task_deadlines
                .entry(id.clone())
                .or_insert(now + self.config.hold_cap);
        }
    }

    /// The instant the hold is torn down regardless of quiescence: the latest
    /// live task's own deadline, floored at `base_deadline` and clamped to the
    /// absolute `ceiling_deadline`.
    fn cap_deadline(&self) -> tokio::time::Instant {
        self.task_deadlines
            .values()
            .copied()
            .fold(self.base_deadline, tokio::time::Instant::max)
            .min(self.ceiling_deadline)
    }

    /// Deadline at which quiescence is declared, when eligible. `None` while
    /// tasks are live or (raw mode only) the raw-SDK stream is unproven
    /// (hold to cap); a busy idle latch pushes the deadline out to its
    /// staleness bound rather than withholding one.
    fn quiescence_deadline(&self) -> Option<tokio::time::Instant> {
        let (set_trusted, debounce) = match self.mode {
            // Raw mode infers the set from unordered frames: the stream must
            // have proven itself, and a set that actually drained gets the
            // full debounce in case a re-spawn frame is still in flight.
            TaskTrackingMode::Raw => (
                self.sdk_frames_seen,
                if self.ever_started_task {
                    self.config.debounce
                } else {
                    self.config.taskless_debounce
                },
            ),
            // Typed mode's set is the agent's own lifecycle ledger — the
            // mirrored capability is the availability proof, and spawns are
            // announced before the prompt resolves, so an empty set needs
            // only the short frame-ordering-slop debounce.
            TaskTrackingMode::Typed => (true, self.config.taskless_debounce),
        };
        if !set_trusted || self.live_tasks != 0 {
            return None;
        }
        // A busy idle latch stretches the quiet window instead of blocking
        // outright: with no activity at all for the staleness bound, the
        // reading is stale (its release rode a single frame that may be
        // lost), while a live continuation's own traffic keeps resetting
        // `quiet_since` and with it the window.
        let quiet_window = if self.session_state == Some(SdkSessionState::Busy) {
            debounce.max(self.config.idle_latch_staleness)
        } else {
            debounce
        };
        Some(self.quiet_since + quiet_window)
    }

    /// The next instant at which [`HoldingState::poll_settle`] could decide.
    fn next_deadline(&self) -> tokio::time::Instant {
        let cap = self.cap_deadline();
        match self.quiescence_deadline() {
            Some(deadline) => deadline.min(cap),
            None => cap,
        }
    }

    /// The settle decision at `now`, if a deadline has passed. Quiescence is
    /// preferred over the cap when both have (the set was confirmed empty).
    fn poll_settle(&self, now: tokio::time::Instant) -> Option<HoldSettle> {
        match self.quiescence_deadline() {
            Some(deadline) if now >= deadline => Some(HoldSettle::Quiescent),
            _ if now >= self.cap_deadline() => Some(HoldSettle::HeldUntilCap),
            _ => None,
        }
    }
}

/// Post-turn holding wait: keep the connection alive after a completed prompt
/// until it is safe to tear the agent down — or a reason to stop holding
/// arrives (new prompt, user cancel, child exit, hard cap).
///
/// The wait also serves the connection's hold-control channel: a per-task
/// stop ([`SessionConnection::stop_async_task`]) is only meaningful against
/// the hold's live task set, so requests are dispatched here — anything
/// queued from before this hold, or still queued when it ends, is answered
/// with an error rather than left to act on a set it wasn't aimed at.
/// `hold_active` mirrors this window to [`AsyncTaskStopHandle`], which
/// rejects a stop outright while it reads false instead of queueing a
/// request nothing is serving.
#[allow(clippy::too_many_arguments)]
async fn hold_for_background_quiescence(
    config: &BackgroundHoldConfig,
    mode: TaskTrackingMode,
    handler: &Arc<AcpNotificationHandler>,
    cancel_token: &CancellationToken,
    child_exited: &CancellationToken,
    prompt_rx: &mut mpsc::UnboundedReceiver<QueuedSessionTurn>,
    hold_control_rx: &mut mpsc::UnboundedReceiver<StopAsyncTaskRequest>,
    turn_control_rx: &mut mpsc::UnboundedReceiver<TurnControlRequest>,
    hold_active: &AtomicBool,
    serve_stop: &dyn Fn(StopAsyncTaskRequest),
    our_session_id: &str,
    observer: Option<&BackgroundHoldObserver>,
) -> HoldOutcome {
    reject_queued_stop_requests(
        hold_control_rx,
        "the request predates the current background hold",
    );
    hold_active.store(true, Ordering::Relaxed);

    let mut activity_rx = handler.subscribe_background_activity();
    let initial = activity_rx.borrow_and_update().clone();
    let mut state = HoldingState::new(config.clone(), mode, tokio::time::Instant::now(), &initial);

    // Report the wait for as long as it lasts: entering the hold, every change
    // to the live-task signal while in it, and the cleared status on the way
    // out (whatever ends it). The session stays `running` throughout — holding
    // is a sub-state, not a terminal status.
    let mut reported = BackgroundHoldStatus::default();
    let mut report = |status: BackgroundHoldStatus| {
        if status != reported {
            if let Some(observer) = observer {
                observer(status.clone());
            }
            reported = status;
        }
    };
    report(BackgroundHoldStatus::for_lifetime(
        SessionLifetime::BackgroundHolding,
        state.live_tasks,
        initial.tasks,
    ));

    match mode {
        TaskTrackingMode::Typed => log::info!(
            "ACP session {our_session_id}: holding after turn ({} live async task(s), typed \
             lifecycle)",
            initial.live_tasks
        ),
        TaskTrackingMode::Raw if initial.sdk_frames_seen => log::info!(
            "ACP session {our_session_id}: holding after turn ({} live background task(s))",
            initial.live_tasks
        ),
        TaskTrackingMode::Raw => log::warn!(
            "ACP session {our_session_id}: holding after turn, but no raw SDK frames have \
             arrived — can't confirm background state, holding up to the {}s cap",
            config.hold_cap.min(config.hold_ceiling).as_secs()
        ),
    }

    // Closed channels disable their branch instead of busy-looping the select.
    let mut prompts_open = true;
    let mut control_open = true;
    let mut turn_control_open = true;
    let mut activity_open = true;
    let outcome = loop {
        if activity_rx.borrow().finish_requested {
            break HoldOutcome::ResponseComplete;
        }
        if let Some(settle) = state.poll_settle(tokio::time::Instant::now()) {
            break match settle {
                HoldSettle::Quiescent => HoldOutcome::Quiescent,
                HoldSettle::HeldUntilCap => HoldOutcome::HeldUntilCap,
            };
        }
        tokio::select! {
            _ = cancel_token.cancelled() => break HoldOutcome::Cancelled,
            // A remote session's `child_exited` is its leased proxy's exit,
            // which the proxy's thread announces before its routed stream
            // ends: the transport went, and the agent's background work may
            // run on behind it.
            _ = child_exited.cancelled() => break if handler.transport.through_lease() {
                HoldOutcome::TransportLost
            } else {
                HoldOutcome::ChildExited
            },
            _ = handler.transport.lost().cancelled() => break HoldOutcome::TransportLost,
            turn = prompt_rx.recv(), if prompts_open => match turn {
                Some(turn) => break HoldOutcome::NewTurn(turn),
                // All connection handles dropped: no further prompts can
                // arrive, but the hold itself continues — background work is
                // still worth draining before teardown.
                None => prompts_open = false,
            },
            request = hold_control_rx.recv(), if control_open => match request {
                // Dispatched without awaiting the agent's answer, so a slow
                // (or dead) bridge can't stall the hold's other exits.
                Some(request) => serve_stop(request),
                None => control_open = false,
            },
            // No turn is in flight to steer or interrupt (the bridge has no
            // unsettled prompt by construction), so a message delivered now
            // is simply the next turn — never a `_session/steering` frame,
            // which Claude would answer `promptRequired` and codex-acp would
            // turn into a prompt this client is not awaiting. Unlike per-task
            // stops, these are not aimed at this hold and are never rejected
            // at its boundaries.
            request = turn_control_rx.recv(), if turn_control_open => match request {
                Some(request) => break HoldOutcome::NewTurn(request.into_turn()),
                None => turn_control_open = false,
            },
            changed = activity_rx.changed(), if activity_open => match changed {
                Ok(()) => {
                    let activity = activity_rx.borrow_and_update().clone();
                    state.observe(tokio::time::Instant::now(), &activity);
                    report(BackgroundHoldStatus::for_lifetime(
                        SessionLifetime::BackgroundHolding,
                        state.live_tasks,
                        activity.tasks,
                    ));
                }
                Err(_) => activity_open = false,
            },
            _ = tokio::time::sleep_until(state.next_deadline()) => {}
        }
    };

    // Whatever ended the hold, the wait is over: the next state carries its own
    // presentation (a live turn, or the session's terminal status), and a stop
    // still queued has no hold left to serve it. The flag drops before the
    // drain so a stop racing this boundary is either answered here or
    // rejected at the handle — never left queued unanswered.
    hold_active.store(false, Ordering::Relaxed);
    reject_queued_stop_requests(
        hold_control_rx,
        "the background hold ended before it was served",
    );
    report(BackgroundHoldStatus::default());
    outcome
}

/// Answer every currently-queued per-task stop request with an error. A stop
/// is only meaningful against the hold it was aimed at, so requests found
/// queued at a hold boundary are refused instead of being carried across it.
fn reject_queued_stop_requests(
    hold_control_rx: &mut mpsc::UnboundedReceiver<StopAsyncTaskRequest>,
    reason: &str,
) {
    while let Ok(request) = hold_control_rx.try_recv() {
        let _ = request
            .reply
            .send(Err(format!("Async task stop not served: {reason}")));
    }
}

/// Answer every currently-queued turn-control request with an error. Only
/// called at connection teardown: unlike per-task stops, a message is not
/// aimed at one phase of the connection, so one racing a turn → hold boundary
/// is left queued for whichever loop reads next.
fn reject_queued_turn_control_requests(
    turn_control_rx: &mut mpsc::UnboundedReceiver<TurnControlRequest>,
    reason: &str,
) {
    while let Ok(request) = turn_control_rx.try_recv() {
        request.reject(format!("Message not delivered: {reason}"));
    }
}

/// Session-scoped connection loop: set up the ACP session once, then serve
/// prompt turns received over `prompt_rx`.
///
/// Returning from this function ends the connection — the connection task in
/// [`AcpDriver::connect`] then finalizes the writer, gracefully stops the
/// child process, and emits the [`SessionSettled`] event with the returned
/// [`SessionSettleReason`].
#[allow(clippy::too_many_arguments)]
async fn run_acp_session(
    connection: &ConnectionTo<Agent>,
    working_dir: &Path,
    store: &Arc<dyn Store>,
    our_session_id: &str,
    acp_session_id: Option<&str>,
    config_options: &[AcpSessionConfigOptionSelection],
    handler: &Arc<AcpNotificationHandler>,
    mcp_servers: &[McpServer],
    agent_label: &str,
    cancel_token: &CancellationToken,
    auth_selection: Option<&AcpAuthenticationSelection>,
    background_hold: Option<&BackgroundHoldConfig>,
    background_hold_observer: Option<&BackgroundHoldObserver>,
    steering_disabled: bool,
    unattended_session_mode: Option<&str>,
    additional_directories: &[PathBuf],
    child_exited: &CancellationToken,
    prompt_rx: &mut mpsc::UnboundedReceiver<QueuedSessionTurn>,
    hold_control_rx: &mut mpsc::UnboundedReceiver<StopAsyncTaskRequest>,
    turn_control_rx: &mut mpsc::UnboundedReceiver<TurnControlRequest>,
    hold_active: &AtomicBool,
    pending_reply: &RefCell<Option<oneshot::Sender<SessionTurnResult>>>,
    reattached_turn: Option<remote_process::ReattachedTurn>,
    setup_step_timeout: Duration,
    setup_slot: Option<SetupSlot>,
    setup_failure: &Cell<Option<SetupFailure>>,
) -> Result<(AgentRunOutcome, SessionSettleReason), String> {
    // Setup's clock starts here: the agent is spawned, which a local one is
    // only once the session was admitted to set up (`setup_slot`).
    let timeline = SetupTimeline::start(
        our_session_id,
        ACP_SETUP_TIMEOUT_HEADLINE,
        setup_step_timeout,
    );
    // No deadline over the whole: each step has its own (see
    // `ACP_SETUP_STEP_TIMEOUT`), and a step's timeout is its error.
    let setup_task = setup_acp_session(AcpSessionSetupContext {
        connection,
        working_dir,
        store,
        handler,
        our_session_id,
        acp_session_id,
        config_options,
        mcp_servers,
        agent_label,
        auth_selection,
        unattended_session_mode,
        additional_directories,
        timeline: Some(&timeline),
    });
    let transport = &handler.transport;
    tokio::pin!(setup_task);
    let setup_result = tokio::select! {
        _ = cancel_token.cancelled() => {
            handler.cancel_pending_permissions();
            // No prompt of this connection's is in flight, but a reattached
            // turn is, on the agent, and no `session/cancel` went out for it.
            if reattached_turn.is_some() {
                transport.note_cancel_unacknowledged();
            }
            return Ok((AgentRunOutcome::Cancelled, SessionSettleReason::Cancelled));
        }
        result = &mut setup_task => result,
        // A proxy that lost its remote process keeps stdout open, so the
        // request in flight would otherwise sit out the whole setup timeout.
        // A reply already on its way still wins.
        _ = transport.lost().cancelled() => {
            match tokio::time::timeout(TRANSPORT_LOSS_REPLY_GRACE, &mut setup_task).await {
                Ok(result) => result,
                Err(_) => {
                    transport.confirm(TransportLossPhase::Setup);
                    let error = transport.lost_error("during session setup");
                    timeline.failed(&error);
                    return Err(error);
                }
            }
        }
    };
    // Setup is over, whichever way it went: the next session waiting to
    // launch may. (The returns above gave the slot back by returning.)
    drop(setup_slot);
    let mut setup = setup_result.inspect_err(|error| {
        timeline.failed(error);
        if formatted_error_is_transport_closed(error) {
            transport.confirm(TransportLossPhase::Setup);
        }
        setup_failure.set(classify_setup_failure(&timeline, error));
    })?;
    timeline.completed();
    if steering_disabled && setup.steering_supported {
        log::info!(
            "ACP session {our_session_id}: steering disabled by the driver; steers will be refused"
        );
        setup.steering_supported = false;
    }

    // If resuming, wait for replay to complete (content match OR idle timeout).
    // An absolute 10s timeout prevents a hang if the server sends zero replay
    // notifications (e.g. the remote session was garbage-collected).
    if acp_session_id.is_some() && !handler.is_replay_complete().await {
        let absolute_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            tokio::select! {
                _ = cancel_token.cancelled() => {
                    handler.cancel_pending_permissions();
                    if let Err(e) = send_session_cancel(connection, &setup.agent_session_id) {
                        log::warn!("{e}");
                    }
                    // Nothing waits for the answer, and the connection closes
                    // right after: a reattached turn may run on.
                    if reattached_turn.is_some() {
                        transport.note_cancel_unacknowledged();
                    }
                    return Ok((AgentRunOutcome::Cancelled, SessionSettleReason::Cancelled));
                }
                _ = handler.replay_done.notified() => {
                    break;
                }
                _ = transport.lost().cancelled() => {
                    transport.confirm(TransportLossPhase::Setup);
                    return Err(transport.lost_error("while the session replayed"));
                }
                _ = tokio::time::sleep_until(absolute_deadline) => {
                    log::warn!("Replay-wait absolute timeout reached (10s) — proceeding");
                    break;
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {
                    if handler.finalize_replay_if_idle(Duration::from_secs(1)).await {
                        break;
                    }
                }
            }
        }
    }
    if acp_session_id.is_some() {
        handler.transition_to_waiting_for_prompt().await;
    }
    if let Some(turn) = reattached_turn {
        // The replay is in: what follows is the turn's live stream, recorded
        // whole, behind any text held from before the load that the replay
        // never re-sent.
        handler.finish_catch_up().await;
        return observe_reattached_turn(&setup, handler, our_session_id, cancel_token, turn).await;
    }

    // Prompt loop: the connection lifetime is hoisted above the turn
    // lifetime, so turns arrive over a channel instead of being bound to the
    // process spawn. With a background hold configured, the loop re-enters a
    // live turn when a prompt arrives while holding.
    let mut lifetime: Option<SessionLifetime> = None;
    let mut next_turn: Option<QueuedSessionTurn> = None;
    let mut turn_control_open = true;
    loop {
        let mut turn = match next_turn.take() {
            // A Stop that landed while the interrupt (or the hold) was
            // handing this turn over wins: the message is not sent and its
            // caller is told so, instead of a prompt going out that the
            // next select cancels at once — with a user row persisted and
            // the caller told it was delivered.
            Some(mut turn) if cancel_token.is_cancelled() => {
                if let Some(control) = turn.control.take() {
                    control.reject("Session stopped before the message could be sent".to_string());
                }
                handler.cancel_pending_permissions();
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::Cancelled);
                return Ok((AgentRunOutcome::Cancelled, SessionSettleReason::Cancelled));
            }
            // A prompt that arrived during the holding wait (or the message
            // an interrupt was made for) re-enters a live turn on the
            // already-established session.
            Some(turn) => turn,
            None => loop {
                // Biased: a prompt already queued when nothing is in flight
                // goes first; a control request that landed next to it has
                // nothing to steer yet and becomes the turn after.
                tokio::select! {
                    biased;
                    _ = cancel_token.cancelled() => {
                        handler.cancel_pending_permissions();
                        return Ok((AgentRunOutcome::Cancelled, SessionSettleReason::Cancelled));
                    }
                    _ = transport.lost().cancelled() => {
                        transport.confirm(TransportLossPhase::Setup);
                        return Err(transport.lost_error("before the prompt was sent"));
                    }
                    turn = prompt_rx.recv() => match turn {
                        Some(turn) => break turn,
                        // Every connection handle was dropped without sending a
                        // prompt — nothing to serve, tear down.
                        None => return Ok((AgentRunOutcome::Cancelled, SessionSettleReason::Cancelled)),
                    },
                    // A message delivered while nothing is in flight has
                    // nothing to steer or interrupt: it is the next turn.
                    request = turn_control_rx.recv(), if turn_control_open => match request {
                        Some(request) => break request.into_turn(),
                        None => turn_control_open = false,
                    },
                }
            },
        };
        transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::TurnLive);

        // Stash the reply sender: unless the holding path below resolves it
        // early, the connection task resolves it after teardown, so prompt()
        // callers resume with the child already stopped, exactly like the
        // old per-turn run(). A turn the control channel started has none;
        // whatever prompt() is still pending (the interrupted turn's) keeps
        // waiting and gets the final turn's result.
        if let Some(reply) = turn.reply.take() {
            *pending_reply.borrow_mut() = Some(reply);
        }

        if let Some(control) = turn.control.take() {
            // The message came through the control channel, so no caller
            // wrote its row. Close whatever assistant message is open (the
            // interrupted turn's, or a continuation's) and persist it here,
            // before the prompt goes out, so nothing the agent says in reply
            // can land ahead of it.
            handler.writer.finalize().await;
            handler.response.lock().await.close_message();
            handler
                .writer
                .record_user_message(&turn.prompt, &turn.images, &turn.attachment_ids)
                .await;
            control.turn_started();
        }

        let prompt = run_prompt_turn(
            connection,
            &setup,
            handler,
            our_session_id,
            cancel_token,
            turn_control_rx,
            &turn.prompt,
            &turn.images,
        );
        let step = if background_hold.is_some() {
            tokio::select! {
                biased;
                result = prompt => result,
                _ = handler.wait_for_response_finish() => {
                    if cancel_token.is_cancelled() {
                        return Ok((AgentRunOutcome::Cancelled, SessionSettleReason::Cancelled));
                    }
                    transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::TornDown);
                    return Ok((AgentRunOutcome::Completed, SessionSettleReason::ResponseComplete));
                }
            }
        } else {
            prompt.await
        };
        let outcome = match step {
            // A turn boundary, not a session end: the connection stays up,
            // the lifetime stays `TurnLive`, nothing is torn down, and the
            // stashed reply keeps waiting for the turn that follows.
            Ok(TurnStep::Interrupted(turn)) => {
                next_turn = Some(turn);
                continue;
            }
            Ok(TurnStep::Settled(outcome)) => Ok(outcome),
            Err(e) => Err(e),
        };

        // Feature off: preserve the old behavior byte-for-byte — finalize()
        // + graceful_stop() fire immediately after each prompt resolves, and
        // the stashed reply resolves after that teardown.
        let Some(hold_config) = background_hold else {
            let (settled_lifetime, mapped) = match outcome {
                Ok(AgentRunOutcome::Completed) => (
                    SessionLifetime::TornDown,
                    Ok((AgentRunOutcome::Completed, SessionSettleReason::Immediate)),
                ),
                Ok(AgentRunOutcome::Cancelled) => (
                    SessionLifetime::Cancelled,
                    Ok((AgentRunOutcome::Cancelled, SessionSettleReason::Cancelled)),
                ),
                Err(e) => (SessionLifetime::Failed, Err(e)),
            };
            transition_lifetime(our_session_id, &mut lifetime, settled_lifetime);
            return mapped;
        };

        // Only a successfully completed turn enters the holding wait; a
        // cancelled or failed turn tears down immediately, as before.
        match outcome {
            Ok(AgentRunOutcome::Completed) => {}
            Ok(AgentRunOutcome::Cancelled) => {
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::Cancelled);
                return Ok((AgentRunOutcome::Cancelled, SessionSettleReason::Cancelled));
            }
            Err(e) => {
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::Failed);
                return Err(e);
            }
        }

        // A completed artifact is a successful finish even if tasks are still
        // live. This is separate from user cancellation, which also suppresses
        // queued follow-ups in callers. The normal teardown still runs.
        if handler
            .subscribe_background_activity()
            .borrow()
            .finish_requested
        {
            transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::TornDown);
            return Ok((
                AgentRunOutcome::Completed,
                SessionSettleReason::ResponseComplete,
            ));
        }

        // Only hold when there is something to wait for. In raw mode the
        // `init` availability probe re-emits at the start of every prompt
        // turn, so a raw-SDK stream that works has already proven itself by
        // the time the prompt resolves: no frame yet is proof the stream will
        // never come — an older bridge, a rejected filter, or a non-Claude
        // agent — not uncertainty. Background work is unobservable on such a
        // connection, so there is nothing a hold could drain; tear down
        // immediately instead of holding to the cap. Typed mode never skips:
        // the mirrored asyncTasks capability is the availability proof, and
        // there may be no raw stream at all (a non-Claude asyncTasks agent).
        if setup.task_tracking_mode == TaskTrackingMode::Raw
            && !handler
                .subscribe_background_activity()
                .borrow()
                .sdk_frames_seen
        {
            log::info!(
                "ACP session {our_session_id}: no raw SDK frames arrived this turn — \
                 background work is unobservable on this connection; skipping the \
                 post-turn hold"
            );
            transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::TornDown);
            return Ok((AgentRunOutcome::Completed, SessionSettleReason::Immediate));
        }

        // The turn itself is done: resolve its reply now — do NOT
        // finalize/kill and do NOT let the caller run post-completion hooks
        // (those gate on the settled event) — and hold the connection open
        // for background work.
        if let Some(reply) = pending_reply.borrow_mut().take() {
            let _ = reply.send(Ok(AgentRunOutcome::Completed));
        }
        transition_lifetime(
            our_session_id,
            &mut lifetime,
            SessionLifetime::BackgroundHolding,
        );
        // Everything the handler sees from here on is out-of-turn: recorded as
        // an attributed continuation on its own message boundary, never folded
        // into the turn that just finished (or the one that may follow).
        handler.transition_to_background_holding().await;
        transport.begin_hold();

        match hold_for_background_quiescence(
            hold_config,
            setup.task_tracking_mode,
            handler,
            cancel_token,
            child_exited,
            prompt_rx,
            hold_control_rx,
            turn_control_rx,
            hold_active,
            &|request| serve_async_task_stop(connection, &setup, our_session_id, request),
            our_session_id,
            background_hold_observer,
        )
        .await
        {
            HoldOutcome::NewTurn(turn) => {
                next_turn = Some(turn);
            }
            HoldOutcome::ResponseComplete => {
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::TornDown);
                return Ok((
                    AgentRunOutcome::Completed,
                    SessionSettleReason::ResponseComplete,
                ));
            }
            HoldOutcome::Quiescent => {
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::Quiescent);
                // Quiescent tears down immediately: returning runs finalize()
                // + graceful_stop() in the connection task, whose settled
                // event then lets the caller run post-completion hooks.
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::TornDown);
                return Ok((AgentRunOutcome::Completed, SessionSettleReason::Quiescent));
            }
            HoldOutcome::HeldUntilCap => {
                log::warn!(
                    "ACP session {our_session_id}: background hold expired with work still \
                     unconfirmed (per-task cap {}s, hold ceiling {}s) — tearing down",
                    hold_config.hold_cap.as_secs(),
                    hold_config.hold_ceiling.as_secs()
                );
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::TornDown);
                return Ok((
                    AgentRunOutcome::Completed,
                    SessionSettleReason::HeldUntilCap,
                ));
            }
            HoldOutcome::Cancelled => {
                // User-initiated close during the hold: reuse the in-turn
                // cancel ordering — session/cancel first (which also kills
                // the agent's background tasks), then a bounded drain, then
                // teardown (finalize + graceful_stop in the connection task).
                //
                // The turn itself completed before the hold began, so the
                // stop cancels only the *wait*, not the work: the session
                // settles Completed with the truncated-wait reason, and
                // callers still run post-completion hooks — a commit the turn
                // made is detected instead of being erased by the stop.
                handler.cancel_pending_permissions();
                if let Err(e) = send_session_cancel(connection, &setup.agent_session_id) {
                    log::warn!("{e}");
                }
                tokio::time::sleep(HOLDING_CANCEL_DRAIN).await;
                // Out of turn the cancel has no answer to wait for: the only
                // sign it landed is the work going away. Over a hung remote
                // transport it never arrives, and the work would run on.
                if background_work_live(&handler.subscribe_background_activity().borrow()) {
                    log::warn!(
                        "ACP session {our_session_id}: background work still live after the \
                         hold's session/cancel"
                    );
                    transport.note_background_work_left();
                }
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::TornDown);
                return Ok((AgentRunOutcome::Completed, SessionSettleReason::HoldStopped));
            }
            HoldOutcome::ChildExited => {
                // The turn's result was known good before the child died;
                // only the wait for its background work was cut short. Settle
                // the same truncated-wait completion instead of failing a
                // finished turn — with a warning, because whatever background
                // work was still live (and the continuation it would have
                // triggered) is lost.
                log::warn!(
                    "ACP agent process for session {our_session_id} exited while holding \
                     for background tasks — settling the completed turn with its wait \
                     truncated"
                );
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::Failed);
                return Ok((AgentRunOutcome::Completed, SessionSettleReason::HoldStopped));
            }
            HoldOutcome::TransportLost => {
                // Like `ChildExited`: the turn completed before the transport
                // went, so it stands with its wait truncated. A detach lands
                // here on purpose, leaving any background work running
                // remotely. Work still live is reported, so a remote session
                // is left for reconcile rather than settled under it.
                transport.confirm(TransportLossPhase::Hold);
                if background_work_live(&handler.subscribe_background_activity().borrow()) {
                    transport.note_background_work_left();
                }
                if transport.detach_requested() {
                    log::info!(
                        "ACP session {our_session_id}: detached while holding for background \
                         tasks — settling the completed turn with its wait truncated"
                    );
                } else {
                    log::warn!(
                        "ACP session {our_session_id}: {} — settling the completed turn with \
                         its wait truncated",
                        transport.lost_error("while holding for background tasks")
                    );
                }
                transition_lifetime(our_session_id, &mut lifetime, SessionLifetime::Failed);
                return Ok((AgentRunOutcome::Completed, SessionSettleReason::HoldStopped));
            }
        }
    }
}

/// Record a reattached turn (see [`AcpDriver::reattach`]) as it streams until
/// it ends. Nothing is prompted: the agent is still serving the turn, and its
/// updates for the session reach this connection now that it has loaded it.
async fn observe_reattached_turn(
    setup: &AcpSessionSetup,
    handler: &Arc<AcpNotificationHandler>,
    our_session_id: &str,
    cancel_token: &CancellationToken,
    turn: remote_process::ReattachedTurn,
) -> Result<(AgentRunOutcome, SessionSettleReason), String> {
    handler.begin_turn_permissions();
    handler.transition_to_live().await;
    handler
        .response
        .lock()
        .await
        .start_prompt(setup.agent_session_id.to_string());
    let stop = turn.stopper();
    // The turn is in flight on the agent: losing this connection, or letting
    // go of it on purpose, leaves it running there.
    let transport = &handler.transport;
    let ended = if transport.begin_turn() {
        tokio::select! {
            biased;
            _ = cancel_token.cancelled() => {
                handler.cancel_pending_permissions();
                // Nothing here waits for the agent to answer the cancel, so it
                // goes straight onto the proxy (see `ReattachedTurnStop::cancel`)
                // rather than through this connection, which is about to close.
                stop.cancel();
                // The proxy delivers what is queued before it stops — unless
                // its transport is already going, when the cancel may never
                // reach the agent.
                if transport.first_signal().is_some() {
                    transport.note_cancel_unacknowledged();
                }
                return Ok((AgentRunOutcome::Cancelled, SessionSettleReason::Cancelled));
            }
            _ = transport.lost().cancelled() => {
                Err(transport.lost_error("with the reattached turn in flight"))
            }
            ended = turn.ended() => ended,
        }
    } else {
        Err(transport.lost_error("with the reattached turn in flight"))
    };
    match ended {
        Ok(()) => {
            log::info!("Session {our_session_id}: the reattached turn has ended");
            Ok((
                AgentRunOutcome::Completed,
                SessionSettleReason::ResponseComplete,
            ))
        }
        Err(error) => {
            if transport.first_signal().is_some() {
                transport.confirm(TransportLossPhase::Turn);
            }
            Err(error)
        }
    }
}

/// Send one prompt turn over an established ACP session and map its stop
/// reason to an [`AgentRunOutcome`] — or, when a message interrupts it, hand
/// that message back as the next turn.
///
/// While the prompt is in flight the turn also serves the turn-control
/// channel: a steer is forwarded to the agent as `_session/steering` without
/// leaving the turn, an interrupt cancels the turn and ends it with
/// [`TurnStep::Interrupted`].
#[allow(clippy::too_many_arguments)]
async fn run_prompt_turn(
    connection: &ConnectionTo<Agent>,
    setup: &AcpSessionSetup,
    handler: &Arc<AcpNotificationHandler>,
    our_session_id: &str,
    cancel_token: &CancellationToken,
    turn_control_rx: &mut mpsc::UnboundedReceiver<TurnControlRequest>,
    prompt: &str,
    images: &[PromptImage],
) -> Result<TurnStep, String> {
    let supports_images = setup.agent_capabilities.prompt_capabilities.image;
    if !images.is_empty() && !supports_images {
        log::warn!(
            "ACP agent for session {our_session_id} does not advertise promptCapabilities.image; omitting {} image attachment(s)",
            images.len()
        );
    }
    let content_blocks = build_prompt_content_blocks(prompt, images, supports_images);
    let prompt_request = PromptRequest::new(setup.agent_session_id.clone(), content_blocks);

    // The prompt would go to a transport already known dead: nothing is
    // running remotely for it, so the loss is the session's, not a turn's.
    let transport = &handler.transport;
    if !transport.begin_turn() {
        transport.confirm(TransportLossPhase::Setup);
        return Err(transport.lost_error("before the prompt was sent"));
    }
    // A failure the SDK made because the transport closed is the structural
    // verdict a remote session's `disconnected` status rests on. Any other
    // failure is the agent's own answer, which no loss recorded after it
    // overrides.
    let prompt_failed = |error: agent_client_protocol::Error| {
        if agent_client_protocol::is_incoming_transport_closed(&error) {
            transport.confirm(TransportLossPhase::Turn);
        } else {
            transport.note_answered_error();
        }
        describe_prompt_error(error, &setup.auth_methods)
    };

    handler.begin_turn_permissions();
    handler.transition_to_live().await;
    handler
        .response
        .lock()
        .await
        .start_prompt(setup.agent_session_id.to_string());

    // Before the request goes out, so the writer knows the text by the time
    // anything the agent says about it can be dispatched.
    handler
        .writer
        .on_prompt_sent(&prompt_text_blocks(&prompt_request.prompt))
        .await;
    let prompt_task = connection.send_request(prompt_request).block_task();
    tokio::pin!(prompt_task);

    // A closed control channel disables its branch instead of busy-looping.
    let mut control_open = true;
    let prompt_response = loop {
        tokio::select! {
            result = &mut prompt_task => {
                match result {
                    Ok(response) => break response,
                    Err(e) => {
                        record_prompt_error(&handler.writer, &e).await;
                        return Err(prompt_failed(e));
                    }
                }
            }
            // A proxy that lost its remote process keeps stdout open, so no
            // reply (and no transport-closed failure) would ever come. A
            // reply already on its way still wins.
            _ = transport.lost().cancelled() => {
                match tokio::time::timeout(TRANSPORT_LOSS_REPLY_GRACE, &mut prompt_task).await {
                    Ok(Ok(response)) => break response,
                    Ok(Err(e)) => {
                        record_prompt_error(&handler.writer, &e).await;
                        return Err(prompt_failed(e));
                    }
                    Err(_) => {
                        transport.confirm(TransportLossPhase::Turn);
                        return Err(transport.lost_error("with the turn in flight"));
                    }
                }
            }
            _ = cancel_token.cancelled() => {
                handler.cancel_pending_permissions();
                if let Err(e) = send_session_cancel(connection, &setup.agent_session_id) {
                    log::warn!("{e}");
                }
                match await_stopped_turn(&mut prompt_task, transport, &handler.writer, our_session_id).await? {
                    Some(response) => break response,
                    None => return Ok(TurnStep::Settled(AgentRunOutcome::Cancelled)),
                }
            }
            request = turn_control_rx.recv(), if control_open => match request {
                Some(TurnControlRequest::Steer { prompt, images, attachment_ids, reply }) => {
                    serve_steer(
                        connection,
                        setup,
                        handler,
                        our_session_id,
                        prompt,
                        images,
                        attachment_ids,
                        reply,
                    );
                }
                Some(TurnControlRequest::Interrupt {
                    prompt: next_prompt,
                    images: next_images,
                    attachment_ids: next_attachment_ids,
                    reply,
                }) => {
                    log::info!(
                        "ACP session {our_session_id}: interrupting the turn in flight for a new message"
                    );
                    // Same wire sequence as the user-cancel arm above, but
                    // only *this turn's* pending permission requests are
                    // resolved `Cancelled` — the connection-wide token would
                    // auto-answer every later request and silently break the
                    // next turn. Resolving them is not optional: with a
                    // request nobody had answered still pending, the cancel
                    // went unacknowledged for the full timeout and the
                    // message was dropped (seen against Goose) — and once
                    // the turn is gone the dialog is stale anyway.
                    handler.cancel_turn_permissions();
                    if let Err(e) = send_session_cancel(connection, &setup.agent_session_id) {
                        // Like the user-cancel arm: a cancel that could not
                        // be sent is logged and the turn goes on. Only the
                        // interrupt fails — its message was not delivered,
                        // but the turn's work is not lost over it.
                        log::warn!("{e}");
                        let _ = reply.send(Err(e));
                        continue;
                    }
                    // Biased towards the acknowledgment: a Stop that is
                    // already in by the time the ack arrives is caught by
                    // the session loop before the re-prompt goes out. A Stop
                    // that lands while the ack is still outstanding ends the
                    // wait here, so the re-prompt is never sent and the
                    // caller is not told it was.
                    let acked = tokio::select! {
                        biased;
                        ack = await_cancel_ack(&mut prompt_task, INTERRUPT_ACK_TIMEOUT, transport) => Some(ack),
                        _ = cancel_token.cancelled() => None,
                    };
                    match acked {
                        // Whatever the stop reason (`cancelled`, or `end_turn`
                        // if the turn finished under the cancel), the turn is
                        // over and the message is the next one.
                        Some(CancelAck::Answered(Ok(response))) => {
                            if let Some(metadata) = prompt_response_metadata(&response) {
                                handler.writer.record_acp_event_metadata(metadata).await;
                            }
                            return Ok(TurnStep::Interrupted(QueuedSessionTurn {
                                prompt: next_prompt,
                                images: next_images,
                                attachment_ids: next_attachment_ids,
                                reply: None,
                                control: Some(TurnControlReply::Interrupt(reply)),
                            }));
                        }
                        Some(CancelAck::Answered(Err(e))) => {
                            if agent_client_protocol::is_incoming_transport_closed(&e) {
                                transport.confirm(TransportLossPhase::Turn);
                            }
                            record_prompt_error(&handler.writer, &e).await;
                            let message = format!("Prompt failed after interrupt: {e:?}");
                            let _ = reply.send(Err(message.clone()));
                            return Err(message);
                        }
                        // Lost with the turn in flight, as the wait above
                        // would be: the turn may still be running remotely.
                        Some(CancelAck::TransportLost) => {
                            transport.confirm(TransportLossPhase::Turn);
                            let message = transport
                                .lost_error("while an interrupt awaited the cancel acknowledgment");
                            let _ = reply.send(Err(message.clone()));
                            return Err(message);
                        }
                        // A wedged bridge should not get a second prompt:
                        // settle the turn cancelled, as a plain cancel would,
                        // and leave the turn to a fresh connection's cancel
                        // (the wait noted it unacknowledged).
                        Some(CancelAck::TimedOut) => {
                            log::warn!(
                                "Timed out waiting for ACP prompt response after session/cancel \
                                 for session {our_session_id}; dropping the re-prompt"
                            );
                            let _ = reply.send(Err(format!(
                                "Agent did not acknowledge session/cancel within {}s",
                                INTERRUPT_ACK_TIMEOUT.as_secs()
                            )));
                            return Ok(TurnStep::Settled(AgentRunOutcome::Cancelled));
                        }
                        // The session was stopped under the interrupt. The
                        // cancel is already on the wire; finish as the
                        // user-cancel arm does, with the message undelivered.
                        None => {
                            log::info!(
                                "ACP session {our_session_id}: stopped while an interrupt awaited \
                                 the cancel acknowledgment; dropping the re-prompt"
                            );
                            let _ = reply.send(Err(
                                "Session stopped before the message could be sent".to_string(),
                            ));
                            handler.cancel_pending_permissions();
                            match await_stopped_turn(&mut prompt_task, transport, &handler.writer, our_session_id).await? {
                                Some(response) => break response,
                                None => return Ok(TurnStep::Settled(AgentRunOutcome::Cancelled)),
                            }
                        }
                    }
                }
                None => control_open = false,
            }
        }
    };
    if let Some(metadata) = prompt_response_metadata(&prompt_response) {
        handler.writer.record_acp_event_metadata(metadata).await;
    }

    // Compatibility for agents without raw per-response results. Non-success
    // stop reasons and an already observed result cannot accept an old buffer.
    if prompt_response.stop_reason == StopReason::EndTurn
        && !handler.response.lock().await.completed
    {
        handler.finish_completed_response().await;
    }

    Ok(TurnStep::Settled(AgentRunOutcome::from_stop_reason(
        prompt_response.stop_reason,
    )))
}

/// How a wait for a cancelled turn's prompt answer ended.
// Not boxed: it lives only from the wait to the match on it, once per Stop or
// interrupt.
#[allow(clippy::large_enum_variant)]
enum CancelAck {
    /// The agent answered the prompt.
    Answered(agent_client_protocol::Result<PromptResponse>),
    /// The deadline passed with no answer.
    TimedOut,
    /// The transport was lost first (a proxy that lost its remote process
    /// keeps stdout open), and no reply came within the usual grace.
    TransportLost,
}

/// Wait up to `deadline` for the prompt of a turn just sent `session/cancel`
/// to be answered. A wait that gets no answer notes the cancel
/// unacknowledged: over a remote connection the cancel may never have
/// reached the turn, which a fresh connection's cancel can still stop (see
/// [`SessionSettled::cancel_unacknowledged`]).
async fn await_cancel_ack<F>(
    prompt_task: &mut std::pin::Pin<&mut F>,
    deadline: Duration,
    transport: &TransportMonitor,
) -> CancelAck
where
    F: std::future::Future<Output = agent_client_protocol::Result<PromptResponse>>,
{
    let ack = tokio::select! {
        result = tokio::time::timeout(deadline, prompt_task.as_mut()) => match result {
            Ok(result) => CancelAck::Answered(result),
            Err(_) => CancelAck::TimedOut,
        },
        _ = transport.lost().cancelled() => {
            match tokio::time::timeout(TRANSPORT_LOSS_REPLY_GRACE, prompt_task.as_mut()).await {
                Ok(result) => CancelAck::Answered(result),
                Err(_) => CancelAck::TransportLost,
            }
        }
    };
    if matches!(ack, CancelAck::TimedOut | CancelAck::TransportLost) {
        transport.note_cancel_unacknowledged();
    }
    ack
}

/// Wait out a Stop's cancel for [`CANCEL_ACK_DEADLINE`]: the turn's prompt
/// response, or `None` to settle the turn cancelled without one. A Stop always
/// ends the turn locally, so losing the transport under it is no
/// disconnect; like a cancel that times out, it is noted unacknowledged, so
/// the turn is cancelled again over a fresh connection.
async fn await_stopped_turn<F>(
    prompt_task: &mut std::pin::Pin<&mut F>,
    transport: &TransportMonitor,
    writer: &Arc<dyn MessageWriter>,
    our_session_id: &str,
) -> Result<Option<PromptResponse>, String>
where
    F: std::future::Future<Output = agent_client_protocol::Result<PromptResponse>>,
{
    match await_cancel_ack(prompt_task, CANCEL_ACK_DEADLINE, transport).await {
        CancelAck::Answered(Ok(response)) => Ok(Some(response)),
        CancelAck::Answered(Err(e)) => {
            record_prompt_error(writer, &e).await;
            if agent_client_protocol::is_incoming_transport_closed(&e)
                || transport.first_signal().is_some()
            {
                log::warn!(
                    "ACP session {our_session_id}: the transport closed before session/cancel \
                     was acknowledged"
                );
                transport.note_cancel_unacknowledged();
            }
            Err(format!("Prompt failed after cancellation: {e:?}"))
        }
        CancelAck::TimedOut => {
            log::warn!(
                "Timed out waiting for ACP prompt response after session/cancel for session \
                 {our_session_id}"
            );
            Ok(None)
        }
        CancelAck::TransportLost => {
            log::warn!(
                "ACP session {our_session_id}: {} — settling the stopped turn cancelled",
                transport.lost_error("before session/cancel was acknowledged")
            );
            Ok(None)
        }
    }
}

/// Persist a failed `session/prompt`'s structured payload before the error is
/// flattened into display text: recovery (a rate-limit pause, say) reads the
/// provider's details from it.
async fn record_prompt_error(
    writer: &Arc<dyn MessageWriter>,
    error: &agent_client_protocol::Error,
) {
    writer
        .record_acp_event_metadata(prompt_error_metadata(error))
        .await;
}

/// How the driver's error text begins when the agent answered `session/prompt`
/// with an error other than `auth_required` (see [`describe_prompt_error`]).
/// Display text only: a caller that needs to know a run failed on the prompt
/// reads [`SessionSettled::prompt_failed`].
const PROMPT_FAILED_PREFIX: &str = "Prompt failed:";

/// The text a failed `session/prompt` surfaces to the user.
///
/// amp, claude, and goose with a native provider accept `session/new` while
/// signed out and raise ACP `auth_required` only here, so this is the
/// `session/prompt` counterpart of the `auth_required` arm in
/// [`send_session_setup_request`]: the same one sentence from
/// [`AcpAuthenticationRequired::describe`] instead of a nested Debug dump, and
/// the same inventory in the log. There is no authenticate-and-retry: a prompt
/// may already have streamed output, and the user's remedy is the same sign-in
/// either way. Every other error keeps its Debug rendering.
fn describe_prompt_error(
    error: agent_client_protocol::Error,
    auth_methods: &[AuthMethod],
) -> String {
    if error.code == ErrorCode::AuthRequired {
        let operation = "run the prompt";
        let required =
            AcpAuthenticationRequired::from_auth_methods(auth_methods).with_agent_detail(&error);
        required.log_methods(&format!("required to {operation}"));
        return required.describe(operation);
    }
    format!("{PROMPT_FAILED_PREFIX} {error:?}")
}

/// What an agent said on a `-32000` beyond the schema's stock text, if anything.
///
/// `message` and a string `data` are both kept, once each and in that order,
/// skipping either when it is empty or just the stock "Authentication required"
/// (that comparison ignores case and a trailing period). Each part is made to
/// end a sentence and internal whitespace is collapsed, so two parts read as
/// two sentences and a multi-line `data` does not break the alert's one
/// paragraph. Structured `data` is not rendered; it was never meant for a
/// person to read.
fn agent_auth_required_detail(error: &agent_client_protocol::Error) -> Option<String> {
    let stock = ErrorCode::AuthRequired.to_string();
    let is_stock = |text: &str| text.trim_end_matches('.').eq_ignore_ascii_case(&stock);
    let mut parts: Vec<String> = Vec::new();
    for candidate in [
        Some(error.message.as_str()),
        error.data.as_ref().and_then(serde_json::Value::as_str),
    ]
    .into_iter()
    .flatten()
    {
        let text = candidate.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.is_empty() || is_stock(&text) {
            continue;
        }
        let sentence = if text.ends_with(['.', '!', '?']) {
            text
        } else {
            format!("{text}.")
        };
        if !parts.contains(&sentence) {
            parts.push(sentence);
        }
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Whether the agent advertises support for the transport an MCP server needs.
/// Stdio is always supported per the ACP spec.
fn mcp_server_transport_supported(server: &McpServer, caps: &McpCapabilities) -> bool {
    match server {
        McpServer::Http(_) => caps.http,
        McpServer::Sse(_) => caps.sse,
        McpServer::Stdio(_) => true,
        // `McpServer` is non_exhaustive. A transport we don't recognize can't be
        // reasoned about, so we conservatively treat it as unsupported, which
        // fails the session rather than silently shipping an unvalidated server.
        _ => false,
    }
}

// Fragments shared by the config-selection error producers below and
// [`is_config_selection_unavailable_error`]. Consumers persist selections and
// clear them when the matcher fires, so producer and matcher must stay on the
// same strings — reword these constants, never the format! call sites.
const CONFIG_SELECTION_MISSING_OPTIONS_PREFIX: &str =
    "Agent did not return ACP config options needed to apply selected";
const CONFIG_SELECTION_STALE_PREFIX: &str = "Selected ACP ";
const CONFIG_SELECTION_STALE_UNAVAILABLE: &str = " is no longer available";
const CONFIG_SELECTION_STALE_NOT_SELECT: &str = " is not a select option";

/// Whether an error from applying stored session config selections means the
/// selection itself is stale or unavailable, rather than a transport or
/// protocol failure. Callers that persist selections use this to clear the
/// stored value so the next run falls back to provider defaults.
pub fn is_config_selection_unavailable_error(error: &str) -> bool {
    error.contains(CONFIG_SELECTION_MISSING_OPTIONS_PREFIX)
        || (error.contains(CONFIG_SELECTION_STALE_PREFIX)
            && (error.contains(CONFIG_SELECTION_STALE_UNAVAILABLE)
                || error.contains(CONFIG_SELECTION_STALE_NOT_SELECT)))
}

/// Starts the error a session ends with when its remote agent process was
/// lost under it — bloxlet reports it stopped, or the output of a proxy with
/// no bloxlet to ask ended — followed by the cause.
const REMOTE_AGENT_LOST_PREFIX: &str = "Remote agent lost: ";

/// Whether a session error means its remote agent process was lost under it,
/// rather than the agent failing the session.
pub fn is_remote_agent_lost_error(error: &str) -> bool {
    error.contains(REMOTE_AGENT_LOST_PREFIX)
}

/// Starts the error a session ends with when the `sq` proxy connecting it to
/// its remote agent went while bloxlet still runs (or cannot say whether it
/// runs) the agent process, followed by the cause. The turn may still be
/// going there; [`AcpDriver::reattach`] can pick it back up.
const REMOTE_AGENT_DETACHED_PREFIX: &str = "Remote agent detached: ";

/// Whether a session error means it lost its connection to a remote agent
/// that may still be serving its turn.
pub fn is_remote_agent_detached_error(error: &str) -> bool {
    error.contains(REMOTE_AGENT_DETACHED_PREFIX)
}

/// Starts the error a session ends with when it stopped taking its remote
/// agent's output and fell so far behind that it was cut off (see
/// `remote_routing::MAX_CLIENT_BACKLOG_BYTES`), followed by the cause.
/// Nothing went wrong on the workstation, unlike a lost or detached agent:
/// the session's connection was let go, and any turn it had in flight
/// cancelled there, so the session fails as an ordinary crash.
const REMOTE_SESSION_CUT_OFF_PREFIX: &str = "Remote session cut off: ";

/// Whether a session error means it was cut off from its remote agent for
/// falling behind its output: its turn was cancelled on the workstation, so
/// unlike a lost transport there is nothing left running to come back for.
pub fn is_remote_session_cut_off_error(error: &str) -> bool {
    error.contains(REMOTE_SESSION_CUT_OFF_PREFIX)
}

/// The turn [`AcpDriver::reattach`] picks back up.
#[derive(Clone, Debug)]
pub struct ReattachTurn {
    /// The agent's id for the session the turn is on.
    pub agent_session_id: String,
    /// When the turn was prompted, in ms since the epoch. The prompt is
    /// recorded before its connection starts, and so before any agent
    /// process that connection launched.
    pub prompted_at: i64,
    /// When the connection that prompted the turn had initialized with the
    /// agent, in ms since the epoch, when known: the agent process that ran
    /// the turn was running by then. A process bloxlet says started later is
    /// a different one. Without it, the latest the connection could have
    /// initialized after `prompted_at` stands in.
    pub connected_at: Option<i64>,
    /// The pid of the app instance that prompted the turn, when known. The
    /// agent broadcasts its answer to that `session/prompt` to every
    /// attachment, under a request id that names the instance but not the
    /// session.
    pub owner_pid: Option<u32>,
    /// Whether this was `owner_pid`'s only turn on the agent process, so
    /// that the agent answering any of its prompts marks exactly when this
    /// turn ended. Otherwise only bloxlet reporting the whole process idle
    /// does, or the turn's session going quiet for long enough.
    pub sole_turn_of_owner: bool,
}

// Fragment shared by `setup_acp_session`'s required-transport check and
// [`is_missing_mcp_transport_error`] — the same producer/matcher contract as
// the config-selection constants above.
const MISSING_MCP_TRANSPORT_PREFIX: &str = "Agent does not support required MCP transports";

/// Whether a session-establishment error means the agent lacks a transport
/// required by the session's MCP servers (e.g. no HTTP MCP support), rather
/// than the run failing for its own reasons. Callers that pin work to a
/// specific agent use this to reroute to one that can host the servers.
pub fn is_missing_mcp_transport_error(error: &str) -> bool {
    error.contains(MISSING_MCP_TRANSPORT_PREFIX)
}

/// Starts the error a session setup ends with when the agent said it has no
/// session by the id it was asked for, typically on `session/load` of an id
/// that was stored for a session the agent never kept (it never got a
/// prompt).
const SESSION_NOT_FOUND_PREFIX: &str = "The agent has no session by that id";

/// What a failed setup can be started over from, if anything. `error` is
/// setup's own error, before the SDK wraps it in "ACP protocol failed: …" on
/// its way to the caller: matching the text after that is what kept a
/// timed-out setup from ever being retried. A step's timeout is told by the
/// timeline itself; a refused load by the prefix its producer
/// (`send_session_setup_request`) put on the error.
fn classify_setup_failure(timeline: &SetupTimeline, error: &str) -> Option<SetupFailure> {
    if timeline.timed_out() {
        Some(SetupFailure::TimedOut)
    } else if error.starts_with(SESSION_NOT_FOUND_PREFIX) {
        Some(SetupFailure::SessionNotFound)
    } else {
        None
    }
}

/// Whether `store` holds anything the agent said in `session_id`: a replay
/// boundary that is not a user row. Without one, no prompt of the session's
/// is known to have reached the agent (or it never answered one), so a
/// `session/load` the agent refuses as not found has nothing to restore, and
/// a fresh `session/new` loses no conversation.
pub fn agent_output_recorded(store: &dyn Store, session_id: &str) -> Result<bool, String> {
    Ok(store
        .get_session_replay_boundaries(session_id)?
        .iter()
        .any(|boundary| boundary.role != "user"))
}

/// Apply each selection with `session/set_config_option`, then store the
/// options the agent ends up with; with no selections, store the options the
/// agent opened with. Under a setup `timeline`, each request is a step with
/// its own deadline, so a late `session/new` leaves the model and effort
/// their full time.
async fn apply_or_record_session_config_options(
    connection: &ConnectionTo<Agent>,
    agent_session_id: &str,
    initial_options: Option<&[SessionConfigOption]>,
    selections: &[AcpSessionConfigOptionSelection],
    writer: &Arc<dyn MessageWriter>,
    resuming: bool,
    timeline: Option<&SetupTimeline>,
) -> Result<(), String> {
    if selections.is_empty() {
        if let Some(options) = initial_options {
            timed(
                timeline,
                SetupStep::RecordConfigOptions,
                writer.on_config_option_update(options),
            )
            .await?;
        }
        return Ok(());
    }

    let Some(initial_options) = initial_options else {
        let labels = selections
            .iter()
            .map(|selection| config_selection_label(&selection.category))
            .collect::<Vec<_>>()
            .join("/");
        if resuming {
            // Some agents advertise config options on session/new but omit
            // them from session/load. The config applied when the session was
            // created lives in the agent's own session state, so skip the
            // re-apply rather than failing the first follow-up after an app
            // restart. A selection changed since creation is skipped too —
            // the warning is the only trace of that.
            log::warn!(
                "Agent returned no ACP config options on session/load; skipping selected {labels}"
            );
            return Ok(());
        }
        return Err(format!(
            "{CONFIG_SELECTION_MISSING_OPTIONS_PREFIX} {labels} before prompting"
        ));
    };
    let mut latest_options = initial_options.to_vec();

    let mut model_selection_applied = false;
    for selection in selections {
        let resolved = match resolve_session_config_option_selection(&latest_options, selection) {
            Ok(resolved) => resolved,
            Err(e)
                if model_selection_applied
                    && selection.category == SessionConfigOptionCategory::ThoughtLevel =>
            {
                log::warn!("Skipping stale ACP effort selection after model change: {e}");
                continue;
            }
            Err(e) => return Err(e),
        };
        let label = config_selection_label(&selection.category);
        let response = timed(
            timeline,
            SetupStep::SetConfigOption(label),
            connection
                .send_request(SetSessionConfigOptionRequest::new(
                    agent_session_id.to_string(),
                    resolved.config_id,
                    resolved.value.value_id.as_str(),
                ))
                .block_task(),
        )
        .await?
        .map_err(|e| format!("Failed to set selected ACP {label} config option: {e:?}"))?;
        // Announced only once the agent has accepted the substitute, so the
        // transcript never claims a fallback that did not take effect.
        if let Some(notice) = resolved.value.fallback_notice {
            timed(
                timeline,
                SetupStep::RecordConfigOptions,
                writer.on_config_option_fallback(&notice),
            )
            .await?;
        }
        latest_options = response.config_options;
        if selection.category == SessionConfigOptionCategory::Model {
            model_selection_applied = true;
        }
    }

    timed(
        timeline,
        SetupStep::RecordConfigOptions,
        writer.on_config_option_update(&latest_options),
    )
    .await
}

/// A stored selection matched against the agent's live config options: the
/// option to set, and the value to set it to. The value can differ from the
/// stored one when [`resolve_config_option_value`] falls back to a
/// hint-stripped or digit-insensitive match.
#[derive(Debug)]
struct ResolvedConfigSelection {
    config_id: String,
    value: ResolvedConfigValue,
}

/// The value a stored selection resolves to, plus the announcement owed to the
/// transcript when the agent is about to run something other than what was
/// pinned.
#[derive(Debug)]
struct ResolvedConfigValue {
    value_id: String,
    /// User-facing notice, set only for the digit-insensitive fallback — the
    /// one case where the pin lands on a genuinely different value. See
    /// [`resolve_config_option_value`].
    fallback_notice: Option<String>,
}

impl ResolvedConfigValue {
    fn exact(value_id: &str) -> Self {
        Self {
            value_id: value_id.to_string(),
            fallback_notice: None,
        }
    }
}

fn resolve_session_config_option_selection(
    options: &[SessionConfigOption],
    selection: &AcpSessionConfigOptionSelection,
) -> Result<ResolvedConfigSelection, String> {
    let label = config_selection_label(&selection.category);

    if let Some(option) = options
        .iter()
        .find(|option| option.id.to_string() == selection.config_id)
    {
        let value = resolve_config_option_value(option, &selection.value_id, label)?;
        return Ok(ResolvedConfigSelection {
            config_id: option.id.to_string(),
            value,
        });
    }

    let Some(option) = options.iter().find(|option| {
        option.category.as_ref() == Some(&selection.category) && is_select_option(option)
    }) else {
        return Err(format!(
            "{CONFIG_SELECTION_STALE_PREFIX}{label} config option '{}'{CONFIG_SELECTION_STALE_UNAVAILABLE} for this provider",
            selection.config_id
        ));
    };

    let value = resolve_config_option_value(option, &selection.value_id, label)?;
    Ok(ResolvedConfigSelection {
        config_id: option.id.to_string(),
        value,
    })
}

/// Which of `option`'s values a stored `value_id` selects.
///
/// Three tiers, tried in order.
///
/// 1. An exact match.
/// 2. A stored value carrying a bracketed hint suffix falls back to the row for
///    its base id: Claude Code advertises Fable as `claude-fable-5[1m]` on
///    `session/new` but resolves it to the bare `claude-fable-5`, and
///    `session/load` rebuilds the picker around that resolved id — so the value
///    we pinned is gone from the list on the first follow-up, and the turn dies
///    before `session/prompt`. Matching the base id keeps the pin an explicit
///    assertion rather than leaving the model to whatever the agent restores
///    from its own transcript. This one fires on every follow-up of such a
///    session, so it stays log-only; the same model is still being run.
/// 3. The unique row from the pin's family — same letters once digits,
///    punctuation and any bracketed hint are dropped, see
///    [`config_value_family`]. Model generations get renamed underneath a
///    stable pin (`claude-fable-5[1m]` became `claude-fable-5-1[1m]` when Fable
///    5.1 rolled out, and the catalog served both for a while), which strands
///    every stored selection naming the old id. Dropping the hint before
///    comparing letters is what lets one rung cover both catalog shapes a
///    renamed generation is served under: `session/new`'s
///    `claude-fable-5-1[1m]` and the bare `claude-fable-5-1` that
///    `session/load` rebuilds the picker around, which tier 2 cannot reach once
///    the id itself has moved. This tier does land on a different value, so it
///    is announced in the transcript rather than only the log.
///
/// Tiers 2 and 3 are deliberately one-way with respect to the bracketed hint. A
/// stored bare id never matches a hinted row, since that would promote a pin to
/// a context window the user never chose. Tier 3 enforces that as an explicit
/// condition on the row's hint — it has to, having just dropped the hint from
/// the letters it compares.
fn resolve_config_option_value(
    option: &SessionConfigOption,
    value_id: &str,
    label: &str,
) -> Result<ResolvedConfigValue, String> {
    match select_option_has_value(option, value_id) {
        Some(true) => return Ok(ResolvedConfigValue::exact(value_id)),
        Some(false) => {}
        None => {
            return Err(format!(
                "{CONFIG_SELECTION_STALE_PREFIX}{label} config option '{}'{CONFIG_SELECTION_STALE_NOT_SELECT}",
                option.id
            ))
        }
    }

    if let Some(base_value_id) = strip_config_value_hint(value_id) {
        if select_option_has_value(option, base_value_id) == Some(true) {
            log::warn!(
                "Selected ACP {label} value '{value_id}' is no longer offered by config option \
                 '{}'; falling back to '{base_value_id}'",
                option.id
            );
            return Ok(ResolvedConfigValue::exact(base_value_id));
        }
    }

    if let Some((fallback_value_id, fallback_label)) =
        sole_config_value_family_match(option, value_id)
    {
        log::warn!(
            "Selected ACP {label} value '{value_id}' is no longer offered by config option '{}'; \
             falling back to '{fallback_value_id}'",
            option.id
        );
        let named = if fallback_label.is_empty() || fallback_label == fallback_value_id {
            fallback_value_id.clone()
        } else {
            format!("{fallback_value_id} ({fallback_label})")
        };
        return Ok(ResolvedConfigValue {
            value_id: fallback_value_id,
            fallback_notice: Some(format!(
                "Selected {label} {value_id} was not available, falling back to {named}."
            )),
        });
    }

    Err(format!(
        "{CONFIG_SELECTION_STALE_PREFIX}{label} value '{value_id}'{CONFIG_SELECTION_STALE_UNAVAILABLE} for config option '{}'",
        option.id
    ))
}

/// A config value split into its base id and trailing bracketed hint, e.g.
/// `("claude-fable-5", Some("1m"))` for `claude-fable-5[1m]`. The hint is
/// `None` when there is no such suffix, and also when stripping it would leave
/// nothing behind — an id that is only a hint is its own base.
fn split_config_value_hint(value_id: &str) -> (&str, Option<&str>) {
    let Some((base, hint)) = value_id
        .strip_suffix(']')
        .and_then(|rest| rest.rsplit_once('['))
        .filter(|(base, _)| !base.is_empty())
    else {
        return (value_id, None);
    };
    (base, Some(hint))
}

/// The base id of a config value carrying a trailing bracketed hint, e.g.
/// `claude-fable-5` for `claude-fable-5[1m]`. `None` when there is no such
/// suffix, or when stripping it would leave nothing behind.
pub fn strip_config_value_hint(value_id: &str) -> Option<&str> {
    let (base, hint) = split_config_value_hint(value_id);
    hint.map(|_| base)
}

/// The hint-less `requested` id wearing `pinned`'s bracketed hint, when both
/// name the same family: `claude-fable-5-1` against a `claude-fable-5[1m]` pin
/// is `claude-fable-5-1[1m]`. The write-side twin of tier 3 in
/// [`resolve_config_option_value`]: a hint-less request from a picker that
/// `session/load` rebuilt around the pin's resolved id is the pin's current
/// spelling, not a choice of a different model, so the hint travels with it.
///
/// `None` when `pinned` has no hint, when `requested` already carries one (a
/// real choice from a `session/new`-shaped catalog), or when the families
/// differ (`opus` against a Fable pin). A same-base request returns `pinned`'s
/// own spelling.
///
/// Any hint-less same-family request carries the hint, including one naming a
/// different generation than the pin's. Today's `session/load` catalog only
/// lists the pin's resolved id, so that can only be an echo; if several bare
/// generations are ever listed, carrying the hint is still the direction tier 3
/// takes at run time, and strictly more resolvable than persisting a bare id.
pub fn carry_config_value_hint(pinned: &str, requested: &str) -> Option<String> {
    let (_, Some(hint)) = split_config_value_hint(pinned) else {
        return None;
    };
    let (_, None) = split_config_value_hint(requested) else {
        return None;
    };
    let family = config_value_family(pinned);
    if family.is_empty() || family != config_value_family(requested) {
        return None;
    }
    Some(format!("{requested}[{hint}]"))
}

/// The one value of `option` from the same family as `value_id`, as
/// `(value id, display name)`. See [`sole_config_value_family_match_in`].
fn sole_config_value_family_match(
    option: &SessionConfigOption,
    value_id: &str,
) -> Option<(String, String)> {
    sole_config_value_family_match_in(select_option_values(option)?, value_id)
}

/// The one of `values` from the same family as `value_id`, as
/// `(value id, display name)`.
///
/// A family is the base id's letters ([`config_value_family`]), so a renamed
/// generation matches its pin whether the catalog still carries the hint
/// (`claude-fable-5-1[1m]`, what `session/new` advertises) or has resolved it
/// away (`claude-fable-5-1`, what `session/load` rebuilds the picker around).
///
/// Dropping the hint from the letters means the one-way rule the caller
/// documents has to be stated outright: a row may only match a pin when it
/// carries the pin's hint or no hint at all. A bare pin therefore still never
/// reaches a hinted row — and now that holds for a letterless hint like `[200]`
/// too, which the letters alone could never have caught.
///
/// A catalog serving both shapes of the same renamed generation yields two
/// allowed matches, so hint-exact rows win over hint-less ones; the user's
/// `[1m]` survives a catalog that offers it. Beyond that, `None` when nothing
/// matches and — importantly — also when more than one row in the preferred
/// group does. Two candidates mean the rename is not a rename we can read (say,
/// Fable 5.1 and 5.2 both on offer for a pin naming Fable 5), so the caller
/// reports the pin as unavailable instead of guessing which generation was
/// meant. There is no looser rung below this one to fall through to.
pub fn sole_config_value_family_match_in(
    values: impl IntoIterator<Item = (String, String)>,
    value_id: &str,
) -> Option<(String, String)> {
    let (_, pinned_hint) = split_config_value_hint(value_id);
    let family = config_value_family(value_id);
    if family.is_empty() {
        return None;
    }

    let mut hint_exact = Vec::new();
    let mut hint_less = Vec::new();
    for (candidate, name) in values {
        let (base, hint) = split_config_value_hint(&candidate);
        if alphabetic_skeleton(base) != family {
            continue;
        }
        let matches_pinned_hint = hint == pinned_hint;
        let is_hint_less = hint.is_none();

        if matches_pinned_hint {
            hint_exact.push((candidate, name));
        } else if is_hint_less {
            hint_less.push((candidate, name));
        }
    }

    let preferred = if hint_exact.is_empty() {
        hint_less
    } else {
        hint_exact
    };
    let mut preferred = preferred.into_iter();
    let sole = preferred.next()?;
    preferred.next().is_none().then_some(sole)
}

/// The letters of a config value's base id, ignoring any bracketed hint, so
/// that ids naming the same model generation compare equal:
/// `claude-fable-5[1m]`, `claude-fable-5-1[1m]` and `claude-fable-5-1` all
/// become `claudefable`.
fn config_value_family(value_id: &str) -> String {
    alphabetic_skeleton(split_config_value_hint(value_id).0)
}

/// A config value reduced to its lowercase ASCII letters, so that ids differing
/// only in digits and punctuation compare equal: `claude-fable-5` and
/// `claude-fable-5-1` both become `claudefable`.
fn alphabetic_skeleton(value_id: &str) -> String {
    value_id
        .chars()
        .filter(|c| c.is_ascii_alphabetic())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Every selectable `(value id, display name)` of a select-style option, across
/// both the grouped and ungrouped shapes.
fn select_option_values(
    option: &SessionConfigOption,
) -> Option<impl Iterator<Item = (String, String)> + '_> {
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };

    let values: Vec<_> = match &select.options {
        SessionConfigSelectOptions::Ungrouped(options) => options.iter().collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .collect(),
        _ => Vec::new(),
    };

    Some(
        values
            .into_iter()
            .map(|option| (option.value.to_string(), option.name.to_string())),
    )
}

fn is_select_option(option: &SessionConfigOption) -> bool {
    matches!(&option.kind, SessionConfigKind::Select(_))
}

fn select_option_has_value(option: &SessionConfigOption, value_id: &str) -> Option<bool> {
    select_option_values(option).map(|mut values| values.any(|(value, _)| value == value_id))
}

fn config_selection_label(category: &SessionConfigOptionCategory) -> &'static str {
    match category {
        SessionConfigOptionCategory::Model => "model",
        SessionConfigOptionCategory::ThoughtLevel => "effort",
        _ => "configuration",
    }
}

struct AcpSessionSetup {
    agent_session_id: String,
    agent_capabilities: AgentCapabilities,
    /// How this connection tracks background tasks, negotiated at initialize
    /// (see [`task_tracking_mode_from_initialize`]).
    task_tracking_mode: TaskTrackingMode,
    /// The authentication methods the agent advertised at initialize, kept so
    /// an `auth_required` raised at `session/prompt` can log the same
    /// inventory the setup path logs (see [`describe_prompt_error`]).
    auth_methods: Vec<AuthMethod>,
    /// Whether the agent advertised `_session/steering` at initialize (see
    /// [`steering_supported_from_initialize`]).
    steering_supported: bool,
}

struct AcpSessionSetupContext<'a> {
    connection: &'a ConnectionTo<Agent>,
    working_dir: &'a Path,
    store: &'a Arc<dyn Store>,
    /// Setup owns mode selection: the negotiated tracking mode must be set on
    /// the handler after `initialize` resolves but before `session/new` or
    /// `session/load` is sent, so no `session/update` can race it.
    handler: &'a Arc<AcpNotificationHandler>,
    our_session_id: &'a str,
    acp_session_id: Option<&'a str>,
    config_options: &'a [AcpSessionConfigOptionSelection],
    mcp_servers: &'a [McpServer],
    agent_label: &'a str,
    auth_selection: Option<&'a AcpAuthenticationSelection>,
    /// See [`AcpDriver::with_unattended_session_mode`].
    unattended_session_mode: Option<&'a str>,
    /// Records each setup step for the log and a timeout's error; `None`
    /// where setup is not under the setup budget (an attach-cancel's
    /// catch-up, tests).
    timeline: Option<&'a SetupTimeline>,
    /// See [`AcpDriver::with_additional_directories`].
    additional_directories: &'a [PathBuf],
}

/// `_meta` for `session/new` and `session/load` asking the Claude bridge to
/// forward raw SDK frames (`_meta.claudeCode.emitRawSDKMessages`).
///
/// In raw mode, the filters carry the whole task-tracking burden: one filter
/// per subtype in [`BACKGROUND_TASK_SUBTYPES`], plus the
/// [`AVAILABILITY_PROBE_SUBTYPE`] `init` frame that proves the stream works
/// even on task-less turns, plus the [`SESSION_STATE_SUBTYPE`] frame feeding
/// the holding wait's idle latch, and the `assistant` frames of an autonomous
/// cycle, matched on the bridge's own `origin.kind`, which name what a
/// background continuation belongs to (see [`sdk_message_origin_kind`]). The
/// origin filter only ever matches autonomous cycles, so it costs nothing on
/// an ordinary turn.
///
/// In typed mode the `async_task_*` session updates replace the `task_*`
/// frames and the `init` availability probe (the mirrored capability is the
/// availability proof), so only the idle-latch frame and the continuation
/// origin filter remain requested, alongside response results.
///
/// Agents MUST NOT make assumptions about unrecognized `_meta` keys per the
/// ACP spec, so this is safe to send regardless of provider — non-Claude
/// agents ignore it.
fn background_task_tracking_meta(mode: TaskTrackingMode) -> Meta {
    let task_subtypes: &[&str] = match mode {
        TaskTrackingMode::Raw => &BACKGROUND_TASK_SUBTYPES,
        TaskTrackingMode::Typed => &[],
    };
    let system_subtypes: &[&str] = match mode {
        TaskTrackingMode::Raw => &[AVAILABILITY_PROBE_SUBTYPE, SESSION_STATE_SUBTYPE],
        TaskTrackingMode::Typed => &[SESSION_STATE_SUBTYPE],
    };
    let filters: Vec<serde_json::Value> = task_subtypes
        .iter()
        .chain(system_subtypes)
        .map(|subtype| serde_json::json!({ "type": "system", "subtype": subtype }))
        .chain(std::iter::once(serde_json::json!({
            "type": "assistant",
            "origin": TASK_NOTIFICATION_ORIGIN,
        })))
        .chain(std::iter::once(serde_json::json!({ "type": "result" })))
        .collect();
    let mut meta = Meta::new();
    meta.insert(
        "claudeCode".to_string(),
        serde_json::json!({ "emitRawSDKMessages": filters }),
    );
    meta
}

/// `initialize`, and what must follow its answer before any session request:
/// recording it, the protocol and MCP transport checks, and fixing the
/// connection's task-tracking mode on the handler, so no `session/update`
/// can race the selection.
async fn initialize_connection(
    connection: &ConnectionTo<Agent>,
    handler: &AcpNotificationHandler,
    our_session_id: &str,
    agent_label: &str,
    mcp_servers: &[McpServer],
    timeline: Option<&SetupTimeline>,
) -> Result<(InitializeResponse, TaskTrackingMode), String> {
    let writer = &handler.writer;
    let init_request = build_initialize_request();

    let init_response = timed(
        timeline,
        SetupStep::Initialize,
        connection.send_request(init_request).block_task(),
    )
    .await?
    .map_err(|e| format!("ACP init failed: {e:?}"))?;

    log_initialize_response(agent_label, &init_response);
    timed(
        timeline,
        SetupStep::RecordInitialize,
        writer.on_initialize(&initialize_metadata(&init_response)),
    )
    .await?;

    if init_response.protocol_version != ProtocolVersion::V1 {
        return Err(format!(
            "Agent negotiated unsupported ACP protocol version {} (expected {})",
            init_response.protocol_version,
            ProtocolVersion::V1
        ));
    }

    // Authentication methods are capabilities, not proof that authentication
    // is currently required. Existing provider credentials (for example a
    // persisted ChatGPT login) may already make session setup succeed.

    // Required servers must all have a supported transport, or the session
    // fails. Route the decision through mcp_server_transport_supported so the
    // transport->capability mapping lives in exactly one place: a newly added
    // transport stays validated here instead of silently slipping through.
    let mcp_caps = &init_response.agent_capabilities.mcp_capabilities;
    if mcp_servers
        .iter()
        .any(|server| !mcp_server_transport_supported(server, mcp_caps))
    {
        let requires_http = mcp_servers
            .iter()
            .any(|server| matches!(server, McpServer::Http(_)));
        let requires_sse = mcp_servers
            .iter()
            .any(|server| matches!(server, McpServer::Sse(_)));

        return Err(format!(
            "{MISSING_MCP_TRANSPORT_PREFIX} (required: http={}, sse={}; agent: http={}, sse={}). Select a provider that supports MCP over HTTP/SSE.",
            requires_http, requires_sse, mcp_caps.http, mcp_caps.sse
        ));
    }

    // Negotiation resolves here, before session/new or session/load is sent:
    // any `session/update` this connection ever delivers is dispatched with
    // the mode already set, so a typed async-task update can't race the
    // selection.
    let task_tracking_mode = task_tracking_mode_from_initialize(init_response.meta.as_ref());
    log::debug!(
        "ACP session {our_session_id}: task tracking mode {task_tracking_mode:?} \
         (asyncTasks mirrored: {})",
        task_tracking_mode == TaskTrackingMode::Typed
    );
    handler.set_task_tracking_mode(task_tracking_mode);
    Ok((init_response, task_tracking_mode))
}

/// `session/load` `existing_id` on a connection `initialize` answered with
/// `init_response`, then apply the session's modes and config options. The
/// handler must already have the session named, so the replay passes the
/// own-session gate.
async fn load_acp_session(
    context: &AcpSessionSetupContext<'_>,
    existing_id: &str,
    init_response: &InitializeResponse,
    task_tracking_mode: TaskTrackingMode,
) -> Result<(), String> {
    let AcpSessionSetupContext {
        connection,
        working_dir,
        handler,
        our_session_id,
        config_options,
        mcp_servers,
        agent_label,
        auth_selection,
        unattended_session_mode,
        timeline,
        additional_directories,
        ..
    } = *context;
    let writer = &handler.writer;
    if !init_response.agent_capabilities.load_session {
        return Err("Agent does not support load_session — cannot resume conversation".to_string());
    }

    log::info!("Resuming ACP session {existing_id} via load_session for session {our_session_id}");
    let additional_directories = additional_directories_to_send(
        additional_directories,
        &init_response.agent_capabilities,
        agent_label,
    );
    let load_request = || {
        LoadSessionRequest::new(existing_id.to_string(), working_dir.to_path_buf())
            // The complete list for the loaded session: a load without one
            // leaves the session with its working directory alone.
            .additional_directories(additional_directories.clone())
            .mcp_servers(mcp_servers.to_vec())
            // The Claude bridge recreates the session on load and reads
            // `_meta.claudeCode.emitRawSDKMessages` there too, so resumed
            // sessions keep the raw background-task frames flowing.
            .meta(background_task_tracking_meta(task_tracking_mode))
    };
    let load_response = timed(
        timeline,
        SetupStep::LoadSession,
        send_session_setup_request(
            connection,
            load_request,
            &init_response.auth_methods,
            auth_selection,
            "load ACP session",
            Some(existing_id),
        ),
    )
    .await??;

    if let Some(ref modes) = load_response.modes {
        timed(
            timeline,
            SetupStep::RecordModes,
            writer.on_model_state_update(modes),
        )
        .await?;
    }
    apply_unattended_session_mode_timed(
        timeline,
        connection,
        existing_id,
        load_response.modes.as_ref(),
        unattended_session_mode,
        agent_label,
    )
    .await?;
    apply_or_record_session_config_options(
        connection,
        existing_id,
        load_response.config_options.as_deref(),
        config_options,
        writer,
        true,
        timeline,
    )
    .await
}

/// [`apply_unattended_session_mode`], timed as a setup step with its own
/// deadline only when there is a mode to apply, so the log shows no empty
/// step. The error is the step's timeout; the agent refusing the mode is
/// logged and setup goes on.
async fn apply_unattended_session_mode_timed(
    timeline: Option<&SetupTimeline>,
    connection: &ConnectionTo<Agent>,
    agent_session_id: &str,
    modes: Option<&SessionModeState>,
    unattended_session_mode: Option<&str>,
    agent_label: &str,
) -> Result<(), String> {
    let apply = apply_unattended_session_mode(
        connection,
        agent_session_id,
        modes,
        unattended_session_mode,
        agent_label,
    );
    if unattended_session_mode.is_some() {
        timed(timeline, SetupStep::SetMode, apply).await
    } else {
        apply.await;
        Ok(())
    }
}

async fn setup_acp_session(context: AcpSessionSetupContext<'_>) -> Result<AcpSessionSetup, String> {
    let AcpSessionSetupContext {
        connection,
        working_dir,
        store,
        handler,
        our_session_id,
        acp_session_id,
        config_options,
        mcp_servers,
        agent_label,
        auth_selection,
        unattended_session_mode,
        timeline,
        additional_directories,
    } = context;
    let writer = &handler.writer;
    let (init_response, task_tracking_mode) = initialize_connection(
        connection,
        handler,
        our_session_id,
        agent_label,
        mcp_servers,
        timeline,
    )
    .await?;
    let agent_capabilities = init_response.agent_capabilities.clone();
    let steering_supported = steering_supported_from_initialize(init_response.meta.as_ref());
    log::debug!("ACP session {our_session_id}: steering advertised: {steering_supported}");

    match acp_session_id {
        Some(existing_id) => {
            // Before the load goes out: its replay streams `session/update`s
            // ahead of the response, and they must pass the own-session gate.
            timed(
                timeline,
                SetupStep::NameSession,
                handler.name_session(existing_id),
            )
            .await?;
            load_acp_session(&context, existing_id, &init_response, task_tracking_mode).await?;
            Ok(AcpSessionSetup {
                agent_session_id: existing_id.to_string(),
                agent_capabilities,
                task_tracking_mode,
                auth_methods: init_response.auth_methods.clone(),
                steering_supported,
            })
        }
        None => {
            let additional_directories = additional_directories_to_send(
                additional_directories,
                &agent_capabilities,
                agent_label,
            );
            let new_session_request = || {
                NewSessionRequest::new(working_dir.to_path_buf())
                    .additional_directories(additional_directories.clone())
                    .mcp_servers(mcp_servers.to_vec())
                    .meta(background_task_tracking_meta(task_tracking_mode))
            };
            let session_response = timed(
                timeline,
                SetupStep::NewSession,
                send_session_setup_request(
                    connection,
                    new_session_request,
                    &init_response.auth_methods,
                    auth_selection,
                    "create ACP session",
                    None,
                ),
            )
            .await??;

            let new_id = session_response.session_id.to_string();
            timed(
                timeline,
                SetupStep::NameSession,
                handler.name_session(&new_id),
            )
            .await?;

            if let Some(ref modes) = session_response.modes {
                timed(
                    timeline,
                    SetupStep::RecordModes,
                    writer.on_model_state_update(modes),
                )
                .await?;
            }
            apply_unattended_session_mode_timed(
                timeline,
                connection,
                &new_id,
                session_response.modes.as_ref(),
                unattended_session_mode,
                agent_label,
            )
            .await?;
            apply_or_record_session_config_options(
                connection,
                &new_id,
                session_response.config_options.as_deref(),
                config_options,
                writer,
                false,
                timeline,
            )
            .await?;
            // Stored last, once nothing in setup can fail any more: a stored
            // id is what makes the next run resume with `session/load`, and
            // the agent keeps no conversation for a session that never got a
            // prompt, so a setup that failed after `session/new` answered
            // must leave the next run to start fresh.
            timed(
                timeline,
                SetupStep::SaveAgentSessionId,
                store.set_agent_session_id(our_session_id, &new_id),
            )
            .await?
            .map_err(|e| format!("Failed to save agent session ID: {e}"))?;

            Ok(AcpSessionSetup {
                agent_session_id: new_id,
                agent_capabilities,
                task_tracking_mode,
                auth_methods: init_response.auth_methods.clone(),
                steering_supported,
            })
        }
    }
}

/// What goes in `additionalDirectories` on a `session/new` or `session/load`
/// (see [`AcpDriver::with_additional_directories`]): the `wanted` paths that
/// are absolute, for an agent that advertised the session capability, and
/// nothing for one that did not. An empty list leaves the field off the
/// request.
fn additional_directories_to_send(
    wanted: &[PathBuf],
    capabilities: &AgentCapabilities,
    agent_label: &str,
) -> Vec<PathBuf> {
    if wanted.is_empty() {
        return Vec::new();
    }
    if capabilities
        .session_capabilities
        .additional_directories
        .is_none()
    {
        // Goose, for one: it keeps a session to no directory at all.
        log::info!(
            "{agent_label}: agent does not advertise additional directories; not sent: \
             {wanted:?}"
        );
        return Vec::new();
    }
    let (absolute, relative): (Vec<PathBuf>, Vec<PathBuf>) =
        wanted.iter().cloned().partition(|path| path.is_absolute());
    if !relative.is_empty() {
        log::warn!(
            "{agent_label}: additional directories must be absolute; left out: {relative:?}"
        );
    }
    if !absolute.is_empty() {
        log::info!("{agent_label}: session additional directories: {absolute:?}");
    }
    absolute
}

/// The `initialize` request every connection opens with.
///
/// Advertises the AIR asyncTasks capability through `_meta` — the spec's
/// extension point; agents that don't recognize the namespace ignore it, and
/// one that does mirrors the accepted list back in the response's `_meta`,
/// which selects typed tracking. It deliberately advertises *no* `fs/*` or
/// `terminal/*` client capabilities: the agent works on its own machine
/// (local or a Blox workstation), and a remote agent must never route file or
/// terminal access through a laptop that may disconnect mid-turn.
fn build_initialize_request() -> InitializeRequest {
    let client_info = Implementation::new("acp-client", env!("CARGO_PKG_VERSION"));
    InitializeRequest::new(ProtocolVersion::V1)
        .client_info(client_info)
        .client_capabilities(ClientCapabilities::new().meta(air_client_capabilities_meta()))
}

/// Which mode, if any, [`apply_unattended_session_mode`] should switch to:
/// the requested one when the agent lists it and isn't already in it.
fn unattended_mode_switch(
    modes: Option<&SessionModeState>,
    wanted: Option<&str>,
) -> Option<SessionModeId> {
    let wanted = wanted?;
    let modes = modes?;
    let available = modes
        .available_modes
        .iter()
        .find(|mode| mode.id.0.as_ref() == wanted)?;
    (modes.current_mode_id != available.id).then(|| available.id.clone())
}

/// Best-effort `session/set_mode` to the driver's unattended mode (see
/// [`AcpDriver::with_unattended_session_mode`]). Never fails the session:
/// a provider that lacks the mode keeps answering permission requests through
/// the client, which is the status quo.
async fn apply_unattended_session_mode(
    connection: &ConnectionTo<Agent>,
    agent_session_id: &str,
    modes: Option<&SessionModeState>,
    wanted: Option<&str>,
    agent_label: &str,
) {
    let Some(wanted) = wanted else {
        return;
    };
    let Some(mode_id) = unattended_mode_switch(modes, Some(wanted)) else {
        match modes {
            Some(modes) if modes.current_mode_id.0.as_ref() == wanted => {
                log::debug!("{agent_label}: session already in mode '{wanted}'");
            }
            _ => log::info!(
                "{agent_label}: session mode '{wanted}' not offered; permission requests \
                 stay routed through the client"
            ),
        }
        return;
    };
    match connection
        .send_request(SetSessionModeRequest::new(
            agent_session_id.to_string(),
            mode_id.clone(),
        ))
        .block_task()
        .await
    {
        Ok(_) => log::info!("{agent_label}: switched session to mode '{mode_id}'"),
        Err(e) => log::warn!(
            "{agent_label}: failed to switch session to mode '{mode_id}' (continuing): {e:?}"
        ),
    }
}

fn initialize_metadata(init_response: &InitializeResponse) -> AcpInitializeMetadata {
    AcpInitializeMetadata {
        protocol_version: init_response.protocol_version.to_string(),
        agent_capabilities: serde_json::to_value(&init_response.agent_capabilities).ok(),
        auth_methods: serde_json::to_value(&init_response.auth_methods).ok(),
        agent_info: init_response
            .agent_info
            .as_ref()
            .and_then(|info| serde_json::to_value(info).ok()),
    }
}

fn log_initialize_response(agent_label: &str, init_response: &InitializeResponse) {
    let agent_name = init_response
        .agent_info
        .as_ref()
        .map(|info| info.name.as_str())
        .unwrap_or(agent_label);
    let agent_version = init_response
        .agent_info
        .as_ref()
        .map(|info| info.version.as_str())
        .unwrap_or("unknown");
    let capabilities = serde_json::to_string(&init_response.agent_capabilities)
        .unwrap_or_else(|_| "<unserializable>".to_string());
    let auth_methods = describe_auth_methods(&init_response.auth_methods);

    let meta = init_response
        .meta
        .as_ref()
        .map(|meta| serde_json::to_string(meta).unwrap_or_else(|_| "<unserializable>".to_string()))
        .unwrap_or_else(|| "null".to_string());

    log::debug!(
        "ACP initialized provider={agent_label} agent={agent_name} version={agent_version} protocol={} capabilities={} auth_methods=[{}] _meta={meta}",
        init_response.protocol_version,
        capabilities,
        auth_methods
    );
}

fn describe_auth_methods(auth_methods: &[AuthMethod]) -> String {
    auth_methods
        .iter()
        .map(|method| format!("{} ({})", method.name(), method.id()))
        .collect::<Vec<_>>()
        .join(", ")
}

async fn send_session_setup_request<Req, MakeRequest>(
    connection: &ConnectionTo<Agent>,
    make_request: MakeRequest,
    auth_methods: &[AuthMethod],
    auth_selection: Option<&AcpAuthenticationSelection>,
    operation: &str,
    loading_session: Option<&str>,
) -> Result<Req::Response, String>
where
    Req: JsonRpcRequest,
    MakeRequest: Fn() -> Req,
{
    match connection.send_request(make_request()).block_task().await {
        Ok(response) => Ok(response),
        Err(error) if error.code == ErrorCode::AuthRequired => {
            let required = AcpAuthenticationRequired::from_auth_methods(auth_methods)
                .with_agent_detail(&error);
            let Some(selection) = auth_selection else {
                required.log_methods(&format!("required to {operation}"));
                return Err(required.describe(operation));
            };

            authenticate_with_explicit_method(connection, auth_methods, selection).await?;
            let attempted = selection.method_id.clone();
            match connection.send_request(make_request()).block_task().await {
                Ok(response) => Ok(response),
                Err(error) if error.code == ErrorCode::AuthRequired => {
                    let required = required
                        .after_authentication_attempt(attempted)
                        .with_agent_detail(&error);
                    required.log_methods(&format!(
                        "still required to {operation} after authenticating with '{}'",
                        selection.method_id
                    ));
                    Err(required.describe(operation))
                }
                Err(error) => Err(format!(
                    "Failed to {operation} after authentication with explicitly selected method '{}': {error:?}",
                    selection.method_id
                )),
            }
        }
        Err(error)
            if loading_session
                .is_some_and(|session_id| is_session_not_found_answer(&error, session_id)) =>
        {
            Err(format!(
                "{SESSION_NOT_FOUND_PREFIX} (failed to {operation}): {error:?}"
            ))
        }
        Err(error) => Err(format!("Failed to {operation}: {error:?}")),
    }
}

/// Whether the agent answered a `session/load` of `session_id` by saying it
/// has no such session: `-32002` (resource not found), which the Claude
/// bridge answers a load of an unknown session with, or an error whose
/// message says "session not found" or "session <that id> not found".
///
/// The error's `data` is read the same way when it is a string. An agent
/// that follows the SDK convention keeps the standard message ("Internal
/// error") and puts what went wrong there: goose's reads "Failed to load
/// session: Session not found: <id>". Structured `data` is not searched.
///
/// Only asked about a load (`loading_session` in
/// [`send_session_setup_request`]): `session/new` asks for no session, so
/// nothing it is refused with means one is missing. And only those two
/// phrasings, so that an error which merely mentions a session and
/// something not found ("MCP session config not found", "session file not
/// found") stays the plain failure it is.
fn is_session_not_found_answer(error: &agent_client_protocol::Error, session_id: &str) -> bool {
    if error.code == ErrorCode::ResourceNotFound {
        return true;
    }
    let detail = error.data.as_ref().and_then(|data| data.as_str());
    says_session_not_found(&error.message, session_id)
        || detail.is_some_and(|detail| says_session_not_found(detail, session_id))
}

/// Whether `text` says "session not found" or "session <session_id> not
/// found", ignoring case and the punctuation around each word.
fn says_session_not_found(text: &str, session_id: &str) -> bool {
    let text = text.to_ascii_lowercase();
    let session_id = session_id.to_ascii_lowercase();
    let words: Vec<&str> = text
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_ascii_alphanumeric()))
        .collect();
    let not_found = |rest: &[&str]| rest.starts_with(&["not", "found"]);
    words.iter().enumerate().any(|(index, word)| {
        *word == "session"
            && (not_found(&words[index + 1..])
                || (words.get(index + 1) == Some(&session_id.as_str())
                    && not_found(&words[index + 2..])))
    })
}

async fn authenticate_with_explicit_method(
    connection: &ConnectionTo<Agent>,
    auth_methods: &[AuthMethod],
    selection: &AcpAuthenticationSelection,
) -> Result<(), String> {
    let method = auth_methods
        .iter()
        .find(|method| method.id().to_string() == selection.method_id)
        .ok_or_else(|| {
            // Both of these are integration bugs rather than something the user
            // can fix, so the inventory that proves it goes to the log and the
            // error stays the one sentence that reaches the session alert.
            AcpAuthenticationRequired::from_auth_methods(auth_methods)
                .log_methods("method selected explicitly but not advertised");
            format!(
                "ACP authentication method '{}' was selected explicitly, but the agent did not advertise it.",
                selection.method_id,
            )
        })?;
    let details = auth_method_details(method);
    if !details.can_handle {
        AcpAuthenticationRequired::from_auth_methods(auth_methods)
            .log_methods("selected method cannot be handled by this client");
        return Err(format!(
            "ACP authentication method '{}' ({}) cannot be handled by this client because it is {}.",
            details.display_name,
            details.id,
            details.category.label(),
        ));
    }

    log::debug!(
        "ACP authentication required; using explicitly selected method {} ({})",
        method.name(),
        method.id()
    );

    connection
        .send_request(AuthenticateRequest::new(method.id().clone()))
        .block_task()
        .await
        .map_err(|error| {
            format!(
                "ACP authentication failed with explicitly selected method {} ({}): {error:?}",
                method.name(),
                method.id()
            )
        })?;

    Ok(())
}

/// An image attached to a prompt. Only `image/*` data is accepted by the ACP
/// agents (neither claude-agent-acp nor codex-acp forwards blob resources to
/// the model), so other attachments are rendered to images before they get
/// here; `label` carries the caption that says which page of what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptImage {
    /// Base64 of the image bytes.
    pub data: String,
    pub mime_type: String,
    /// Sent as a text block immediately before the image.
    pub label: Option<String>,
}

impl PromptImage {
    pub fn new(data: impl Into<String>, mime_type: impl Into<String>) -> Self {
        Self {
            data: data.into(),
            mime_type: mime_type.into(),
            label: None,
        }
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }
}

fn build_prompt_content_blocks(
    prompt: &str,
    images: &[PromptImage],
    supports_images: bool,
) -> Vec<AcpContentBlock> {
    let mut content_blocks = vec![AcpContentBlock::Text(TextContent::new(prompt))];

    if supports_images {
        for image in images {
            if let Some(label) = &image.label {
                content_blocks.push(AcpContentBlock::Text(TextContent::new(label.as_str())));
            }
            content_blocks.push(AcpContentBlock::Image(ImageContent::new(
                image.data.as_str(),
                image.mime_type.as_str(),
            )));
        }
    } else if !images.is_empty() {
        // Blocks, not attachments: one PDF arrives as one image per page.
        content_blocks.push(AcpContentBlock::Text(TextContent::new(format!(
            "[{} image block(s) omitted because this ACP provider does not advertise promptCapabilities.image]",
            images.len()
        ))));
    }

    content_blocks
}

/// The text blocks of a prompt's content, in order: everything in it an
/// agent reads as text (see [`MessageWriter::on_prompt_sent`]).
fn prompt_text_blocks(content_blocks: &[AcpContentBlock]) -> Vec<&str> {
    content_blocks
        .iter()
        .filter_map(|block| match block {
            AcpContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

/// Strip outer markdown code fences from tool-result content.
/// Agents often wrap results in ``` fences which are redundant in our `<pre>` display.
/// The closing fence may be absent when content was truncated by the preview limit.
pub fn strip_code_fences(content: &str) -> String {
    let trimmed = content.trim();
    if let Some(after_open) = trimmed.strip_prefix("```") {
        if let Some(nl) = after_open.find('\n') {
            let body = after_open[nl + 1..].trim_end();
            return body
                .strip_suffix("```")
                .unwrap_or(body)
                .trim_end()
                .to_string();
        }
    }
    content.to_string()
}

fn extract_content_preview(content: &[ToolCallContent]) -> Option<String> {
    for item in content {
        match item {
            ToolCallContent::Content(c) => {
                if let AcpContentBlock::Text(text) = &c.content {
                    let preview: String = text.text.chars().take(500).collect();
                    return Some(if text.text.len() > 500 {
                        format!("{preview}…")
                    } else {
                        preview
                    });
                }
            }
            ToolCallContent::Diff(d) => {
                return Some(format!(
                    "{}{}",
                    d.path.display(),
                    if d.old_text.is_some() {
                        " (modified)"
                    } else {
                        " (new)"
                    }
                ));
            }
            ToolCallContent::Terminal(t) => {
                return Some(format!("Terminal: {}", t.terminal_id.0));
            }
            _ => {}
        }
    }
    None
}

// =============================================================================
// Basic MessageWriter implementation
// =============================================================================

/// Simple in-memory message writer for basic usage.
///
/// Only agent *text* is recorded. Tool calls and tool results are deliberately
/// dropped: this writer backs one-shot prompting ([`crate::run_acp_prompt`]),
/// whose callers parse the accumulated text as machine-readable output (JSON).
/// Interleaving tool markers would corrupt that payload.
pub struct BasicMessageWriter {
    text: Mutex<String>,
    last_flush_at: Mutex<Instant>,
}

impl BasicMessageWriter {
    pub fn new() -> Self {
        Self {
            text: Mutex::new(String::new()),
            last_flush_at: Mutex::new(Instant::now()),
        }
    }

    pub async fn get_text(&self) -> String {
        self.text.lock().await.clone()
    }
}

impl Default for BasicMessageWriter {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl MessageWriter for BasicMessageWriter {
    async fn append_text(&self, text: &str) {
        let mut current = self.text.lock().await;
        current.push_str(text);
        *self.last_flush_at.lock().await = Instant::now();
    }

    async fn finalize(&self) {
        // Nothing to do for basic implementation
    }

    async fn record_tool_call(
        &self,
        _tool_call_id: &str,
        _title: &str,
        _raw_input: Option<&serde_json::Value>,
    ) {
        // Intentionally ignored: see the type-level docs. Tool activity must not
        // land in the buffer that one-shot callers parse.
    }

    async fn update_tool_call_title(
        &self,
        _tool_call_id: &str,
        _title: Option<&str>,
        _raw_input: Option<&serde_json::Value>,
    ) {
        // Nothing to do for basic implementation
    }

    async fn record_tool_result(&self, _tool_call_id: &str, _content: &str) {
        // Intentionally ignored: see the type-level docs.
    }
}

#[cfg(test)]
mod tests {
    mod additional_directories;
    mod attach;
    mod real_bridge;
    mod recorded_tool_calls;
    mod remote_liveness;
    #[cfg(unix)]
    mod remote_process;
    mod remote_routing;
    mod response_completion;
    mod session_isolation;
    mod settlement;
    #[cfg(unix)]
    mod setup_failure;
    #[cfg(unix)]
    mod setup_gate;
    mod transport_loss;
    mod turn_control;

    use std::collections::BTreeSet;

    use super::{
        acp_spawn_command, additional_directories_to_send, agent_auth_required_detail,
        air_client_capabilities_meta, apply_or_record_session_config_options,
        async_task_stop_message, async_task_stop_outcome, autoapprove_permission_decision,
        background_continuation_origin, background_task_tracking_meta, blox_acp_env_vars,
        blox_unattended_session_mode, build_initialize_request, build_prompt_content_blocks,
        carry_config_value_hint, consume_remote_acp_line, decode_remote_acp_line,
        defensive_permission_decision, describe_prompt_error, hold_for_background_quiescence,
        is_config_selection_unavailable_error, is_missing_mcp_transport_error,
        is_transport_loss_error, labeled_background_continuation_origin,
        mcp_server_transport_supported, origin_task_name_label, permission_response_for_decision,
        permission_response_for_options, reject_queued_stop_requests, remote_acp_segments,
        resolve_acp_working_dir, resolve_session_config_option_selection,
        resolve_spawn_working_dir, run_prompt_turn, sanitize_remote_acp_chunk,
        sdk_message_mentions_task, sdk_message_origin_kind, sdk_message_session_state,
        sdk_message_settles_task, send_session_setup_request, setup_acp_session, shell_exec_line,
        shell_exec_line_seed_name, shell_extra_env_seeds, shell_quote,
        task_tracking_mode_from_initialize, unattended_mode_switch,
        AcpAuthenticationMethodCategory, AcpAuthenticationRequired, AcpAuthenticationSelection,
        AcpDriver, AcpEventMetadata, AcpNotificationHandler, AcpPermissionDecision,
        AcpPermissionOption, AcpPermissionOptionKind, AcpPermissionRequest,
        AcpSessionConfigOptionSelection, AcpSessionSetup, AcpSessionSetupContext,
        AcpToolCallMetadata, AgentRunOutcome, AsyncTaskNotification, AsyncTaskState,
        AsyncTaskStopHandle, AsyncTaskUpdate, BackgroundActivity, BackgroundHoldConfig,
        BackgroundHoldObserver, BackgroundHoldStatus, BackgroundHoldTask, BackgroundTaskSet,
        BasicMessageWriter, HoldOutcome, HoldSettle, HoldingState, IncomingSessionUpdate,
        LoginShellExec, MessageWriter, OutOfTurnPermissionPolicy, PromptImage, QueuedSessionTurn,
        RemoteLineOutcome, ReplayBoundary, ReplayBuffer, ReplayEvent, SdkSessionState,
        SessionLifetime, SessionSettleReason, SessionSettled, StopAsyncTaskRequest, Store,
        TaskTrackingMode, TypedAsyncTaskSet, ASYNC_TASK_STOP_METHOD, AVAILABILITY_PROBE_SUBTYPE,
        BACKGROUND_CONTINUATION_ORIGIN, BACKGROUND_TASK_SUBTYPES, CLAUDE_SDK_MESSAGE_METHOD,
        CONTINUATION_MESSAGE_ID_PREFIX, ORIGIN_TASK_NAME_MAX_CHARS, PERMISSION_ANNOUNCEMENT_GRACE,
        SESSION_STATE_SUBTYPE, TASK_NOTIFICATION_ORIGIN,
    };
    use agent_client_protocol::schema::v1::{
        AgentCapabilities, AuthMethod, AuthMethodAgent, AuthenticateRequest, AuthenticateResponse,
        ContentBlock as AcpContentBlock, ContentChunk, ExtNotification, LoadSessionRequest,
        McpCapabilities, McpServer, McpServerHttp, McpServerSse, McpServerStdio, NewSessionRequest,
        NewSessionResponse, PermissionOption, PermissionOptionKind, Plan, PlanEntry,
        PlanEntryPriority, PlanEntryStatus, PromptRequest, RequestPermissionOutcome,
        RequestPermissionRequest, SessionConfigOption, SessionConfigOptionCategory,
        SessionConfigSelectOption, SessionInfoUpdate, SessionNotification, SessionUpdate,
        SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, StopReason, TextContent,
        ToolCall, ToolCallUpdate, ToolCallUpdateFields,
    };
    use agent_client_protocol::JsonRpcMessage;
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};
    use tokio::sync::{mpsc, oneshot};
    use tokio_util::sync::CancellationToken;

    #[derive(Default)]
    struct RecordingStore {
        agent_session_ids: Mutex<Vec<(String, String)>>,
    }

    #[async_trait::async_trait]
    impl Store for RecordingStore {
        async fn set_agent_session_id(
            &self,
            session_id: &str,
            agent_session_id: &str,
        ) -> Result<(), String> {
            self.agent_session_ids
                .lock()
                .unwrap()
                .push((session_id.to_string(), agent_session_id.to_string()));
            Ok(())
        }
    }

    #[test]
    fn auth_method_metadata_does_not_guess_from_provider_names() {
        let methods = vec![
            AuthMethod::Agent(AuthMethodAgent::new("api-key", "API Key")),
            AuthMethod::Agent(AuthMethodAgent::new("chat-gpt", "ChatGPT")),
            AuthMethod::Agent(AuthMethodAgent::new("arbitrary", "Arbitrary")),
        ];

        let required = AcpAuthenticationRequired::from_auth_methods(&methods);

        assert_eq!(required.methods.len(), 3);
        assert!(required.methods.iter().all(|method| method.can_handle));
        assert!(required
            .methods
            .iter()
            .all(|method| method.category == AcpAuthenticationMethodCategory::AgentManaged));
        assert_eq!(required.methods[0].id, "api-key");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_setup_returns_auth_required_without_guessing_a_method() {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_for_auth = Arc::clone(&calls);
        let calls_for_session = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async move |request: AuthenticateRequest, responder, _cx| {
                    calls_for_auth
                        .lock()
                        .unwrap()
                        .push(format!("authenticate:{}", request.method_id));
                    responder.respond(AuthenticateResponse::new())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_request: NewSessionRequest, responder, _cx| {
                    calls_for_session.lock().unwrap().push("session/new".into());
                    responder.respond_with_error(agent_client_protocol::Error::auth_required())
                },
                agent_client_protocol::on_receive_request!(),
            );
        let methods = vec![
            AuthMethod::Agent(AuthMethodAgent::new("api-key", "API Key")),
            AuthMethod::Agent(AuthMethodAgent::new("chat-gpt", "ChatGPT")),
        ];

        let error = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                send_session_setup_request(
                    &connection,
                    || NewSessionRequest::new(PathBuf::from("/tmp")),
                    &methods,
                    None,
                    "create ACP session",
                    None,
                )
                .await
                .map(|_| ())
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect_err("auth_required should be surfaced without authenticate");

        assert!(format!("{error:?}").contains("ACP authentication is required"));
        // The exact string the session alert shows once `run` has wrapped it;
        // `authRecovery.test.ts` pins the same bytes on the frontend side.
        assert_eq!(
            format!("ACP protocol failed: {error:?}"),
            r#"ACP protocol failed: Error { code: -32603: Internal error, message: "Internal error", data: Some(String("ACP authentication is required to create ACP session. Sign this agent in, then retry.")) }"#
        );
        assert_eq!(calls.lock().unwrap().as_slice(), &["session/new"]);
    }

    /// The bridges that accept `session/new` signed out (amp, claude, goose
    /// with a native provider) raise `-32000` at `session/prompt` instead. The
    /// user must read the same one sentence the setup path produces, not the
    /// Debug rendering of the ACP error.
    #[tokio::test(flavor = "current_thread")]
    async fn prompt_auth_required_reads_like_the_session_setup_error() {
        let auth_required = agent_client_protocol::Error::auth_required();
        assert_eq!(i32::from(auth_required.code), -32000);
        let agent = agent_client_protocol::Agent.builder().on_receive_request(
            async move |_request: PromptRequest, responder, _cx| {
                responder.respond_with_error(auth_required.clone())
            },
            agent_client_protocol::on_receive_request!(),
        );
        let setup = AcpSessionSetup {
            agent_session_id: "session-1".to_string(),
            agent_capabilities: AgentCapabilities::default(),
            task_tracking_mode: TaskTrackingMode::Raw,
            auth_methods: vec![AuthMethod::Agent(AuthMethodAgent::new(
                "api-key", "API Key",
            ))],
            steering_supported: false,
        };
        let handler = Arc::new(
            AcpNotificationHandler::new(
                Arc::new(BasicMessageWriter::new()),
                false,
                vec![],
                CancellationToken::new(),
            )
            .named("sess-1"),
        );

        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let outcome = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                Ok(run_prompt_turn(
                    &connection,
                    &setup,
                    &handler,
                    "local-session",
                    &CancellationToken::new(),
                    &mut turn_control_rx,
                    "hello",
                    &[],
                )
                .await)
            })
            .await
            .expect("the connection itself stays healthy");

        let error = outcome.expect_err("auth_required should fail the prompt");
        assert_eq!(
            error,
            "ACP authentication is required to run the prompt. Sign this agent in, then retry."
        );
        assert!(error.contains("authentication"));

        // `run` wraps every protocol failure the same way before it reaches
        // the session alert; `authRecovery.test.ts` pins this exact string on
        // the frontend side, so the two must agree byte for byte.
        let wrapped = format!(
            "ACP protocol failed: {:?}",
            agent_client_protocol::util::internal_error(error)
        );
        assert_eq!(
            wrapped,
            r#"ACP protocol failed: Error { code: -32603: Internal error, message: "Internal error", data: Some(String("ACP authentication is required to run the prompt. Sign this agent in, then retry.")) }"#
        );
    }

    #[test]
    fn prompt_errors_other_than_auth_required_keep_their_debug_shape() {
        let methods = vec![AuthMethod::Agent(AuthMethodAgent::new(
            "api-key", "API Key",
        ))];

        let error = describe_prompt_error(agent_client_protocol::Error::internal_error(), &methods);

        assert_eq!(
            error,
            r#"Prompt failed: Error { code: -32603: Internal error, message: "Internal error", data: None }"#
        );
    }

    /// [`SessionSettled::prompt_failed`] is read off the transport monitor,
    /// which the turn marks when the agent itself answers the prompt with an
    /// error. The session runner classifies a failed run from that flag, so
    /// it must be set by a real answered error and by nothing before it.
    #[tokio::test(flavor = "current_thread")]
    async fn an_answered_prompt_error_marks_the_prompt_failed() {
        let provider_error = agent_client_protocol::Error::internal_error()
            .data(serde_json::json!({ "errorKind": "server_error" }));
        let agent = agent_client_protocol::Agent.builder().on_receive_request(
            async move |_request: PromptRequest, responder, _cx| {
                responder.respond_with_error(provider_error.clone())
            },
            agent_client_protocol::on_receive_request!(),
        );
        let setup = AcpSessionSetup {
            agent_session_id: "session-1".to_string(),
            agent_capabilities: AgentCapabilities::default(),
            task_tracking_mode: TaskTrackingMode::Raw,
            auth_methods: vec![],
            steering_supported: false,
        };
        let handler = Arc::new(
            AcpNotificationHandler::new(
                Arc::new(BasicMessageWriter::new()),
                false,
                vec![],
                CancellationToken::new(),
            )
            .named("sess-1"),
        );
        assert!(!handler.transport.answered_error());

        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let outcome = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                Ok(run_prompt_turn(
                    &connection,
                    &setup,
                    &handler,
                    "local-session",
                    &CancellationToken::new(),
                    &mut turn_control_rx,
                    "hello",
                    &[],
                )
                .await)
            })
            .await
            .expect("the connection itself stays healthy");

        let error = outcome.expect_err("the agent's error should fail the prompt");
        assert!(error.starts_with("Prompt failed: "), "{error}");
        assert!(handler.transport.answered_error());
    }

    /// A `-32000` with the bridge's own sentence on it, as pi-acp sends at
    /// `session/new`; the stock `auth_required` is what every other surveyed
    /// bridge sends.
    fn auth_required_saying(message: &str) -> agent_client_protocol::Error {
        let mut error = agent_client_protocol::Error::auth_required();
        error.message = message.to_string();
        error
    }

    /// pi-acp answers `session/new` signed out with "Configure an API key or log
    /// in with an OAuth provider." on the `-32000`, which names the remedy
    /// where the stock text does not. It is appended after the one sentence the
    /// user already read, so the frontend's match on "authentication" holds.
    #[tokio::test(flavor = "current_thread")]
    async fn session_setup_auth_required_appends_the_agents_own_message() {
        let agent = agent_client_protocol::Agent.builder().on_receive_request(
            async move |_request: NewSessionRequest, responder, _cx| {
                responder.respond_with_error(auth_required_saying(
                    "Configure an API key or log in with an OAuth provider.",
                ))
            },
            agent_client_protocol::on_receive_request!(),
        );
        let methods = vec![AuthMethod::Agent(AuthMethodAgent::new(
            "api-key", "API Key",
        ))];

        let error = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                Ok(send_session_setup_request(
                    &connection,
                    || NewSessionRequest::new(PathBuf::from("/tmp")),
                    &methods,
                    None,
                    "create ACP session",
                    None,
                )
                .await
                .map(|_| ()))
            })
            .await
            .expect("the connection itself stays healthy")
            .expect_err("auth_required should fail the setup");

        assert_eq!(
            error,
            "ACP authentication is required to create ACP session. Sign this agent in, then retry. The agent said: Configure an API key or log in with an OAuth provider."
        );
        assert!(error.to_lowercase().contains("authentication"));
    }

    /// The prompt path appends the same detail the same way, so a bridge that
    /// says more at `session/prompt` reads like one that says it at `session/new`.
    #[test]
    fn prompt_auth_required_appends_the_agents_own_message() {
        let methods = vec![AuthMethod::Agent(AuthMethodAgent::new(
            "api-key", "API Key",
        ))];

        let error = describe_prompt_error(
            auth_required_saying("Configure an API key or log in with an OAuth provider."),
            &methods,
        );

        assert_eq!(
            error,
            "ACP authentication is required to run the prompt. Sign this agent in, then retry. The agent said: Configure an API key or log in with an OAuth provider."
        );
    }

    /// The stock `auth_required` — which is what amp, claude, codex and goose
    /// send — must keep producing exactly the strings pinned in
    /// `authRecovery.test.ts`; only text the agent added is appended.
    #[test]
    fn auth_required_detail_keeps_only_what_the_agent_added() {
        let stock = agent_client_protocol::Error::auth_required();
        assert_eq!(stock.message, "Authentication required");
        assert_eq!(agent_auth_required_detail(&stock), None);

        // The stock text restated in `data`, or with different case and a
        // period, is still nothing the user has not already been told.
        let mut restated = auth_required_saying("authentication required.");
        restated.data = Some(serde_json::Value::String("Authentication required".into()));
        assert_eq!(agent_auth_required_detail(&restated), None);

        // Blank and structured data are not rendered.
        let mut blank = agent_client_protocol::Error::auth_required();
        blank.data = Some(serde_json::json!({ "reason": "expired" }));
        assert_eq!(agent_auth_required_detail(&blank), None);
        blank.data = Some(serde_json::Value::String("   \n".into()));
        assert_eq!(agent_auth_required_detail(&blank), None);

        // A remedy in `data` alone is kept.
        let mut in_data = agent_client_protocol::Error::auth_required();
        in_data.data = Some(serde_json::Value::String("Run `amp login` first".into()));
        assert_eq!(
            agent_auth_required_detail(&in_data).as_deref(),
            Some("Run `amp login` first.")
        );

        // `message` and `data` both kept, in order, once each, as sentences;
        // a multi-line `data` collapses onto the alert's one paragraph.
        let mut both = auth_required_saying("Not signed in");
        both.data = Some(serde_json::Value::String(
            "Run `amp login`\n  first.".into(),
        ));
        assert_eq!(
            agent_auth_required_detail(&both).as_deref(),
            Some("Not signed in. Run `amp login` first.")
        );
        let mut same = auth_required_saying("Not signed in.");
        same.data = Some(serde_json::Value::String("Not signed in".into()));
        assert_eq!(
            agent_auth_required_detail(&same).as_deref(),
            Some("Not signed in.")
        );

        // And the sentence the user reads is unchanged for the stock error.
        let required = AcpAuthenticationRequired::from_auth_methods(&[]).with_agent_detail(&stock);
        assert_eq!(
            required.describe("create ACP session"),
            "ACP authentication is required to create ACP session. Sign this agent in, then retry."
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_setup_authenticates_explicit_method_and_retries_once() {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_for_auth = Arc::clone(&calls);
        let calls_for_session = Arc::clone(&calls);
        let session_attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let session_attempts_for_handler = Arc::clone(&session_attempts);
        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async move |request: AuthenticateRequest, responder, _cx| {
                    calls_for_auth
                        .lock()
                        .unwrap()
                        .push(format!("authenticate:{}", request.method_id));
                    responder.respond(AuthenticateResponse::new())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_request: NewSessionRequest, responder, _cx| {
                    calls_for_session.lock().unwrap().push("session/new".into());
                    if session_attempts_for_handler
                        .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                        == 0
                    {
                        responder.respond_with_error(agent_client_protocol::Error::auth_required())
                    } else {
                        responder.respond(NewSessionResponse::new("session-1"))
                    }
                },
                agent_client_protocol::on_receive_request!(),
            );
        let methods = vec![
            AuthMethod::Agent(AuthMethodAgent::new("api-key", "API Key")),
            AuthMethod::Agent(AuthMethodAgent::new("chat-gpt", "ChatGPT")),
        ];
        let selection = AcpAuthenticationSelection::new("chat-gpt");

        agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                send_session_setup_request(
                    &connection,
                    || NewSessionRequest::new(PathBuf::from("/tmp")),
                    &methods,
                    Some(&selection),
                    "create ACP session",
                    None,
                )
                .await
                .map(|_| ())
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect("protocol should succeed");

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &["session/new", "authenticate:chat-gpt", "session/new"]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn session_setup_stops_after_second_auth_required() {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_for_auth = Arc::clone(&calls);
        let calls_for_session = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async move |request: AuthenticateRequest, responder, _cx| {
                    calls_for_auth
                        .lock()
                        .unwrap()
                        .push(format!("authenticate:{}", request.method_id));
                    responder.respond(AuthenticateResponse::new())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_request: NewSessionRequest, responder, _cx| {
                    calls_for_session.lock().unwrap().push("session/new".into());
                    responder.respond_with_error(agent_client_protocol::Error::auth_required())
                },
                agent_client_protocol::on_receive_request!(),
            );
        let methods = vec![AuthMethod::Agent(AuthMethodAgent::new(
            "chat-gpt", "ChatGPT",
        ))];
        let selection = AcpAuthenticationSelection::new("chat-gpt");

        let error = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                send_session_setup_request(
                    &connection,
                    || NewSessionRequest::new(PathBuf::from("/tmp")),
                    &methods,
                    Some(&selection),
                    "create ACP session",
                    None,
                )
                .await
                .map(|_| ())
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect_err("a second auth_required should terminate the setup");

        let error = format!("{error:?}");
        // The user-facing sentence has to name the method that was tried, so
        // "sign in again" doesn't read as a suggestion to repeat what just
        // failed. The full advertised-method inventory stays in the debug log.
        assert!(
            error.contains("Signing in with 'chat-gpt' did not clear it"),
            "error should say the selected method was already tried; got {error}",
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &["session/new", "authenticate:chat-gpt", "session/new"]
        );
    }

    #[test]
    fn terminal_methods_are_reported_unsupported() {
        use agent_client_protocol::schema::v1::AuthMethodTerminal;

        let methods = vec![AuthMethod::Terminal(AuthMethodTerminal::new(
            "terminal-login",
            "Terminal Login",
        ))];
        let required = AcpAuthenticationRequired::from_auth_methods(&methods);

        assert_eq!(
            required.methods[0].category,
            AcpAuthenticationMethodCategory::Terminal
        );
        assert!(!required.methods[0].can_handle);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn terminal_methods_are_never_sent_to_authenticate() {
        use agent_client_protocol::schema::v1::AuthMethodTerminal;

        let auth_called = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let auth_called_for_handler = Arc::clone(&auth_called);
        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async move |_request: AuthenticateRequest, responder, _cx| {
                    auth_called_for_handler.store(true, std::sync::atomic::Ordering::SeqCst);
                    responder.respond(AuthenticateResponse::new())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_request: NewSessionRequest, responder, _cx| {
                    responder.respond_with_error(agent_client_protocol::Error::auth_required())
                },
                agent_client_protocol::on_receive_request!(),
            );
        let methods = vec![AuthMethod::Terminal(AuthMethodTerminal::new(
            "terminal-login",
            "Terminal Login",
        ))];
        let selection = AcpAuthenticationSelection::new("terminal-login");

        let error = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                send_session_setup_request(
                    &connection,
                    || NewSessionRequest::new(PathBuf::from("/tmp")),
                    &methods,
                    Some(&selection),
                    "create ACP session",
                    None,
                )
                .await
                .map(|_| ())
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect_err("terminal auth is unsupported");

        assert!(format!("{error:?}").contains("terminal"));
        assert!(!auth_called.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn full_session_setup_uses_existing_login_without_eager_authentication() {
        use agent_client_protocol::schema::v1::{InitializeRequest, InitializeResponse};

        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_for_auth = Arc::clone(&calls);
        let calls_for_session = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async |request: InitializeRequest, responder, _cx| {
                    responder.respond(
                        InitializeResponse::new(request.protocol_version).auth_methods(vec![
                            AuthMethod::Agent(AuthMethodAgent::new("api-key", "API Key")),
                            AuthMethod::Agent(AuthMethodAgent::new("chat-gpt", "ChatGPT")),
                        ]),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: AuthenticateRequest, responder, _cx| {
                    calls_for_auth
                        .lock()
                        .unwrap()
                        .push(format!("authenticate:{}", request.method_id));
                    responder.respond_with_error(agent_client_protocol::Error::internal_error())
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_request: NewSessionRequest, responder, _cx| {
                    calls_for_session.lock().unwrap().push("session/new".into());
                    responder.respond(NewSessionResponse::new("session-1"))
                },
                agent_client_protocol::on_receive_request!(),
            );
        let store: Arc<dyn Store> = Arc::new(RecordingStore::default());
        let handler = Arc::new(AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        ));

        agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                setup_acp_session(AcpSessionSetupContext {
                    connection: &connection,
                    working_dir: Path::new("/tmp"),
                    store: &store,
                    handler: &handler,
                    our_session_id: "local-session",
                    acp_session_id: None,
                    config_options: &[],
                    mcp_servers: &[],
                    agent_label: "Codex",
                    auth_selection: None,
                    unattended_session_mode: None,
                    timeline: None,
                    additional_directories: &[],
                })
                .await
                .map(|_| ())
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect("existing login should create a session without authenticate");

        assert_eq!(calls.lock().unwrap().as_slice(), &["session/new"]);
    }

    /// The `session/load` counterpart of the `session/new` and `session/prompt`
    /// assertions: a resumed session on a bridge that raises `-32000` at load
    /// reads the same sentence with its own operation. `authRecovery.test.ts`
    /// pins this exact wrapped string on the frontend side, so the two must
    /// agree byte for byte.
    #[tokio::test(flavor = "current_thread")]
    async fn full_session_setup_surfaces_auth_required_at_session_load() {
        use agent_client_protocol::schema::v1::{InitializeRequest, InitializeResponse};

        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_for_load = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async |request: InitializeRequest, responder, _cx| {
                    responder.respond(
                        InitializeResponse::new(request.protocol_version)
                            .agent_capabilities(AgentCapabilities::default().load_session(true))
                            .auth_methods(vec![AuthMethod::Agent(AuthMethodAgent::new(
                                "claude-login",
                                "Log in with Claude Code",
                            ))]),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: LoadSessionRequest, responder, _cx| {
                    calls_for_load
                        .lock()
                        .unwrap()
                        .push(format!("session/load:{}", request.session_id));
                    responder.respond_with_error(agent_client_protocol::Error::auth_required())
                },
                agent_client_protocol::on_receive_request!(),
            );
        let store: Arc<dyn Store> = Arc::new(RecordingStore::default());
        let handler = Arc::new(AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        ));

        let error = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                setup_acp_session(AcpSessionSetupContext {
                    connection: &connection,
                    working_dir: Path::new("/tmp"),
                    store: &store,
                    handler: &handler,
                    our_session_id: "local-session",
                    acp_session_id: Some("session-1"),
                    config_options: &[],
                    mcp_servers: &[],
                    agent_label: "Claude",
                    auth_selection: None,
                    unattended_session_mode: None,
                    timeline: None,
                    additional_directories: &[],
                })
                .await
                .map(|_| ())
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect_err("auth_required at session/load should fail the setup");

        assert_eq!(
            format!("ACP protocol failed: {error:?}"),
            r#"ACP protocol failed: Error { code: -32603: Internal error, message: "Internal error", data: Some(String("ACP authentication is required to load ACP session. Sign this agent in, then retry.")) }"#
        );
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &["session/load:session-1"]
        );
    }

    /// An id stored for a session the agent never kept (setup failed after
    /// `session/new` answered, before this fix stored ids only at the end)
    /// is refused at `session/load` as not found. The error says so in a
    /// form the runner can match, to start fresh instead.
    #[tokio::test(flavor = "current_thread")]
    async fn a_session_load_the_agent_does_not_know_reads_as_not_found() {
        use agent_client_protocol::schema::v1::{InitializeRequest, InitializeResponse};

        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async |request: InitializeRequest, responder, _cx| {
                    responder.respond(
                        InitializeResponse::new(request.protocol_version)
                            .agent_capabilities(AgentCapabilities::default().load_session(true)),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |_request: LoadSessionRequest, responder, _cx| {
                    responder
                        .respond_with_error(agent_client_protocol::Error::resource_not_found(None))
                },
                agent_client_protocol::on_receive_request!(),
            );
        let store: Arc<dyn Store> = Arc::new(RecordingStore::default());
        let handler = Arc::new(AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        ));

        let error = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                Ok(setup_acp_session(AcpSessionSetupContext {
                    connection: &connection,
                    working_dir: Path::new("/tmp"),
                    store: &store,
                    handler: &handler,
                    our_session_id: "local-session",
                    acp_session_id: Some("never-prompted"),
                    config_options: &[],
                    mcp_servers: &[],
                    agent_label: "Claude",
                    auth_selection: None,
                    unattended_session_mode: None,
                    timeline: None,
                    additional_directories: &[],
                })
                .await
                .map(|_| ()))
            })
            .await
            .expect("protocol should succeed")
            .expect_err("an unknown session should fail the load");

        assert!(
            error.starts_with("The agent has no session by that id (failed to load ACP session): "),
            "{error}"
        );
        // What the runner starts fresh from (see `SessionSettled::setup_failure`).
        let timeline = super::SetupTimeline::start(
            "local-session",
            super::ACP_SETUP_TIMEOUT_HEADLINE,
            super::ACP_SETUP_STEP_TIMEOUT,
        );
        assert_eq!(
            super::classify_setup_failure(&timeline, &error),
            Some(super::SetupFailure::SessionNotFound)
        );
    }

    #[test]
    fn a_not_found_answer_is_recognised_by_code_or_by_message() {
        use super::ErrorCode;
        use agent_client_protocol::Error;

        let not_found = |error: &Error| super::is_session_not_found_answer(error, "abc-123");
        let internal = |message: &str| Error::new(ErrorCode::InternalError.into(), message);

        assert!(not_found(&Error::resource_not_found(None)));
        // An agent that says so in an internal error instead.
        assert!(not_found(&internal("Session not found: abc-123")));
        assert!(not_found(&internal("session not found")));
        assert!(not_found(&internal("Session abc-123 not found")));
        assert!(not_found(&internal(
            "No session: session 'ABC-123' not found."
        )));

        assert!(!not_found(&Error::internal_error()));
        assert!(!not_found(&internal("model not found")));
        // A session and something not found, but not the session.
        assert!(!not_found(&internal("MCP session config not found")));
        assert!(!not_found(&internal("session file not found")));
        assert!(!not_found(&internal("Session other-id not found")));
        assert!(!not_found(&internal(
            "session abc-123: working directory not found"
        )));
    }

    /// An agent that keeps the standard message and puts the detail in the
    /// error's `data`, as the SDK's helpers do. Goose's `session/load`
    /// failure has this shape. The match on `data` is as tight as the one
    /// on the message.
    #[test]
    fn a_not_found_answer_is_recognised_in_string_data() {
        use agent_client_protocol::Error;

        let not_found = |error: &Error| super::is_session_not_found_answer(error, "abc-123");
        let with_data = |data: serde_json::Value| Error::internal_error().data(data);

        let goose = with_data("Failed to load session: Session not found: abc-123".into());
        assert_eq!(goose.message, "Internal error");
        assert!(not_found(&goose));
        assert!(not_found(&with_data("Session abc-123 not found".into())));

        // A session and something not found, but not the session.
        assert!(!not_found(&with_data(
            "Failed to load session: session file not found".into()
        )));
        assert!(!not_found(&with_data(
            "Failed to load session abc-123: model not found".into()
        )));
        assert!(!not_found(&with_data("Session other-id not found".into())));
        // Only a string is read: structured data is the agent's own shape.
        assert!(!not_found(&with_data(serde_json::json!({
            "details": "Session not found: abc-123"
        }))));
        assert!(!not_found(&with_data(serde_json::Value::Null)));
    }

    /// `session/new` asks for no session, so a refusal that reads like one
    /// being missing is an ordinary failure, not something to start fresh
    /// from: neither by code nor by message.
    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_session_new_never_reads_as_session_not_found() {
        use agent_client_protocol::schema::v1::{InitializeRequest, InitializeResponse};
        use agent_client_protocol::Error;

        for refusal in [
            Error::resource_not_found(None),
            Error::new(super::ErrorCode::InternalError.into(), "Session not found"),
        ] {
            let agent = agent_client_protocol::Agent
                .builder()
                .on_receive_request(
                    async |request: InitializeRequest, responder, _cx| {
                        responder.respond(InitializeResponse::new(request.protocol_version))
                    },
                    agent_client_protocol::on_receive_request!(),
                )
                .on_receive_request(
                    {
                        let refusal = refusal.clone();
                        async move |_request: NewSessionRequest, responder, _cx| {
                            responder.respond_with_error(refusal.clone())
                        }
                    },
                    agent_client_protocol::on_receive_request!(),
                );
            let store: Arc<dyn Store> = Arc::new(RecordingStore::default());
            let handler = Arc::new(AcpNotificationHandler::new(
                Arc::new(BasicMessageWriter::new()),
                false,
                vec![],
                CancellationToken::new(),
            ));

            let error = agent_client_protocol::Client
                .connect_with(agent, async |connection| {
                    Ok(setup_acp_session(AcpSessionSetupContext {
                        connection: &connection,
                        working_dir: Path::new("/tmp"),
                        store: &store,
                        handler: &handler,
                        our_session_id: "local-session",
                        acp_session_id: None,
                        config_options: &[],
                        mcp_servers: &[],
                        agent_label: "Claude",
                        auth_selection: None,
                        unattended_session_mode: None,
                        timeline: None,
                        additional_directories: &[],
                    })
                    .await
                    .map(|_| ()))
                })
                .await
                .expect("protocol should succeed")
                .expect_err("a refused session/new fails setup");

            assert!(
                error.starts_with("Failed to create ACP session: "),
                "{error}"
            );
            let timeline = super::SetupTimeline::start(
                "local-session",
                super::ACP_SETUP_TIMEOUT_HEADLINE,
                super::ACP_SETUP_STEP_TIMEOUT,
            );
            assert_eq!(super::classify_setup_failure(&timeline, &error), None);
        }
    }

    /// A store holding `boundaries` as its replay boundaries.
    struct BoundaryStore(Vec<ReplayBoundary>);

    #[async_trait::async_trait]
    impl Store for BoundaryStore {
        async fn set_agent_session_id(&self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }

        fn get_session_replay_boundaries(&self, _: &str) -> Result<Vec<ReplayBoundary>, String> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn agent_output_is_recorded_only_once_the_agent_has_said_something() {
        let user = ReplayBoundary::legacy("user".to_string(), "do the thing".to_string());
        let assistant = ReplayBoundary::legacy("assistant".to_string(), "on it".to_string());
        let tool = ReplayBoundary::legacy("tool_call".to_string(), "Read".to_string());

        let recorded = |boundaries: Vec<ReplayBoundary>| {
            super::agent_output_recorded(&BoundaryStore(boundaries), "local-session")
                .expect("boundaries should load")
        };
        assert!(!recorded(vec![]));
        // The prompt rows of runs whose setup never finished.
        assert!(!recorded(vec![user.clone(), user.clone()]));
        assert!(recorded(vec![user.clone(), assistant]));
        assert!(recorded(vec![user, tool]));
    }

    /// `setup_acp_session` as `run_acp_session` runs it: a fresh session,
    /// each step under its own deadline. Returns the agent session id.
    async fn run_timed_setup(
        connection: &super::ConnectionTo<super::Agent>,
        store: &Arc<dyn Store>,
        handler: &Arc<AcpNotificationHandler>,
        config_options: &[AcpSessionConfigOptionSelection],
    ) -> Result<String, String> {
        let timeline = super::SetupTimeline::start(
            "local-session",
            super::ACP_SETUP_TIMEOUT_HEADLINE,
            super::ACP_SETUP_STEP_TIMEOUT,
        );
        let setup = setup_acp_session(AcpSessionSetupContext {
            connection,
            working_dir: Path::new("/tmp"),
            store,
            handler,
            our_session_id: "local-session",
            acp_session_id: None,
            config_options,
            mcp_servers: &[],
            agent_label: "Claude",
            auth_selection: None,
            unattended_session_mode: None,
            timeline: Some(&timeline),
            additional_directories: &[],
        })
        .await
        .inspect_err(|error| timeline.failed(error))?;
        timeline.completed();
        Ok(setup.agent_session_id)
    }

    /// The model and effort options a fake agent offers, with `model` and
    /// `effort` current.
    fn model_and_effort_options(model: &str, effort: &str) -> Vec<SessionConfigOption> {
        vec![
            SessionConfigOption::select(
                "model",
                "Model",
                model.to_string(),
                vec![
                    SessionConfigSelectOption::new("sonnet", "Sonnet"),
                    SessionConfigSelectOption::new("opus", "Opus"),
                ],
            )
            .category(SessionConfigOptionCategory::Model),
            SessionConfigOption::select(
                "reasoning",
                "Reasoning",
                effort.to_string(),
                vec![
                    SessionConfigSelectOption::new("low", "Low"),
                    SessionConfigSelectOption::new("high", "High"),
                ],
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
        ]
    }

    fn opus_high_selections() -> Vec<AcpSessionConfigOptionSelection> {
        vec![
            AcpSessionConfigOptionSelection {
                category: SessionConfigOptionCategory::Model,
                config_id: "model".to_string(),
                value_id: "opus".to_string(),
            },
            AcpSessionConfigOptionSelection {
                category: SessionConfigOptionCategory::ThoughtLevel,
                config_id: "reasoning".to_string(),
                value_id: "high".to_string(),
            },
        ]
    }

    /// The failure the shared setup budget caused: `session/new` answered
    /// late but inside the budget, and the model selection that followed
    /// then failed the start for the time `session/new` had used. Each step
    /// now has its own deadline, so setup completes, well past 90s in all.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_late_session_new_still_leaves_model_and_effort_their_own_deadline() {
        use agent_client_protocol::schema::v1::{
            InitializeRequest, InitializeResponse, NewSessionResponse,
        };

        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_for_handler = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async |request: InitializeRequest, responder, _cx| {
                    responder.respond(InitializeResponse::new(request.protocol_version))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |_request: NewSessionRequest, responder, _cx| {
                    // Just inside `session/new`'s own deadline.
                    tokio::time::sleep(Duration::from_secs(89)).await;
                    responder.respond(
                        NewSessionResponse::new("agent-1")
                            .config_options(model_and_effort_options("sonnet", "low")),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                    let value = request
                        .value
                        .as_value_id()
                        .expect("selected config value should be a value ID")
                        .to_string();
                    calls_for_handler
                        .lock()
                        .unwrap()
                        .push((request.config_id.to_string(), value));
                    // Slow too, each inside its own deadline.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    responder.respond(SetSessionConfigOptionResponse::new(
                        model_and_effort_options("opus", "high"),
                    ))
                },
                agent_client_protocol::on_receive_request!(),
            );
        let recording_store = Arc::new(RecordingStore::default());
        let store: Arc<dyn Store> = recording_store.clone();
        let writer = Arc::new(RecordingMessageWriter::default());
        let handler = Arc::new(AcpNotificationHandler::new(
            writer.clone(),
            false,
            vec![],
            CancellationToken::new(),
        ));
        let selections = opus_high_selections();
        let started = tokio::time::Instant::now();

        let agent_session_id = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                Ok(run_timed_setup(&connection, &store, &handler, &selections).await)
            })
            .await
            .expect("protocol should succeed")
            .expect("a late session/new should not fail the start");

        assert_eq!(agent_session_id, "agent-1");
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[
                ("model".to_string(), "opus".to_string()),
                ("reasoning".to_string(), "high".to_string()),
            ]
        );
        assert_eq!(
            recording_store.agent_session_ids.lock().unwrap().as_slice(),
            &[("local-session".to_string(), "agent-1".to_string())]
        );
        assert_eq!(
            writer.config_option_updates.lock().unwrap().as_slice(),
            &[model_and_effort_options("opus", "high")]
        );
        assert!(started.elapsed() >= Duration::from_secs(89 + 60 + 60));
    }

    /// A setup that stalls waiting on `session/new` times out on that step's
    /// deadline, naming it, the steps that finished before it, and the
    /// timer's lateness.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_setup_timeout_names_the_step_it_was_waiting_on() {
        use agent_client_protocol::schema::v1::{
            InitializeRequest, InitializeResponse, NewSessionResponse,
        };

        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async |request: InitializeRequest, responder, _cx| {
                    responder.respond(InitializeResponse::new(request.protocol_version))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |_request: NewSessionRequest, responder, _cx| {
                    // Never answers, as a stalled session thread never reads
                    // the answer.
                    std::future::pending::<()>().await;
                    responder.respond(NewSessionResponse::new("never"))
                },
                agent_client_protocol::on_receive_request!(),
            );
        let store: Arc<dyn Store> = Arc::new(RecordingStore::default());
        let handler = Arc::new(AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        ));

        let error = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                Ok(run_timed_setup(&connection, &store, &handler, &[]).await)
            })
            .await
            .expect("protocol should succeed")
            .expect_err("the setup should time out");

        let expected = "Timed out waiting for ACP protocol startup: session/new did not answer \
                        within 90s; completed: initialize 0.00s, storing initialize 0.00s; \
                        setup ran 90.0s; timer fired 0.00s late; scheduling at start: ";
        assert!(error.starts_with(expected), "{error}");
        assert!(error.contains("; at timeout: "), "{error}");
        assert!(!is_transport_loss_error(&error), "{error}");
    }

    /// A config step that stalls after a late `session/new` times out on its
    /// own deadline, and the error counts the whole setup, not one budget.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn a_stalled_model_selection_times_out_on_its_own_deadline() {
        use agent_client_protocol::schema::v1::{
            InitializeRequest, InitializeResponse, NewSessionResponse,
        };

        let agent = agent_client_protocol::Agent
            .builder()
            .on_receive_request(
                async |request: InitializeRequest, responder, _cx| {
                    responder.respond(InitializeResponse::new(request.protocol_version))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |_request: NewSessionRequest, responder, _cx| {
                    tokio::time::sleep(Duration::from_secs(89)).await;
                    responder.respond(
                        NewSessionResponse::new("agent-1")
                            .config_options(model_and_effort_options("sonnet", "low")),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async |_request: SetSessionConfigOptionRequest, responder, _cx| {
                    std::future::pending::<()>().await;
                    responder.respond(SetSessionConfigOptionResponse::new(vec![]))
                },
                agent_client_protocol::on_receive_request!(),
            );
        let recording_store = Arc::new(RecordingStore::default());
        let store: Arc<dyn Store> = recording_store.clone();
        let handler = Arc::new(AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        ));
        let selections = opus_high_selections();

        let error = agent_client_protocol::Client
            .connect_with(agent, async |connection| {
                Ok(run_timed_setup(&connection, &store, &handler, &selections).await)
            })
            .await
            .expect("protocol should succeed")
            .expect_err("the stalled model selection should time out");

        let expected = "Timed out waiting for ACP protocol startup: session/set_config_option \
                        (model) did not answer within 90s; completed: initialize 0.00s, storing \
                        initialize 0.00s, session/new 89.0s, storing held frames 0.00s; setup \
                        ran 179.0s; timer fired 0.00s late; scheduling at start: ";
        assert!(error.starts_with(expected), "{error}");
        // The agent answered `session/new`, but setup never finished: no id
        // is stored, so the next run starts fresh instead of loading a
        // session the agent kept nothing for.
        assert!(
            recording_store.agent_session_ids.lock().unwrap().is_empty(),
            "a failed setup must not store the agent session id"
        );
    }

    fn unique_test_dir(prefix: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock must be after epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create test dir");
        dir
    }

    #[test]
    fn resolves_stale_config_id_by_category() {
        let options = vec![SessionConfigOption::select(
            "model-v2",
            "Model",
            "sonnet",
            vec![
                SessionConfigSelectOption::new("sonnet", "Sonnet"),
                SessionConfigSelectOption::new("opus", "Opus"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model-v1".to_string(),
            value_id: "opus".to_string(),
        };

        let resolved =
            resolve_session_config_option_selection(&options, &selection).expect("resolved config");

        assert_eq!(resolved.config_id, "model-v2");
        assert_eq!(resolved.value.value_id, "opus");
    }

    #[test]
    fn resolves_hint_stripped_config_value_when_the_pinned_value_is_gone() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "claude-fable-5",
            vec![
                SessionConfigSelectOption::new("claude-fable-5", "Fable"),
                SessionConfigSelectOption::new("claude-opus-5[1m]", "Opus"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        };

        let resolved =
            resolve_session_config_option_selection(&options, &selection).expect("resolved config");

        assert_eq!(resolved.config_id, "model");
        assert_eq!(resolved.value.value_id, "claude-fable-5");
        // The same model is still being run, and this fires on every follow-up
        // of such a session — nothing to announce.
        assert_eq!(resolved.value.fallback_notice, None);
    }

    /// Fable 5 became Fable 5.1 under a stable pin: `claude-fable-5[1m]` left
    /// the catalog and `claude-fable-5-1[1m]` took its place. Only the digits
    /// moved, so the pin resolves to the renamed row instead of killing the
    /// turn.
    #[test]
    fn resolves_a_renamed_model_generation_by_its_digit_insensitive_match() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "default",
            vec![
                SessionConfigSelectOption::new("claude-fable-5-1[1m]", "Fable"),
                SessionConfigSelectOption::new("opus[1m]", "Opus (1M context)"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        };

        let resolved =
            resolve_session_config_option_selection(&options, &selection).expect("resolved config");

        assert_eq!(resolved.value.value_id, "claude-fable-5-1[1m]");
        assert_eq!(
            resolved.value.fallback_notice.as_deref(),
            Some(
                "Selected model claude-fable-5[1m] was not available, falling back to \
                 claude-fable-5-1[1m] (Fable)."
            )
        );
    }

    /// The rename and the hint resolution stacked: a session pinned to
    /// `claude-fable-5[1m]` is resumed after Fable 5.1 rolled out, so
    /// `session/load` offers only the bare `claude-fable-5-1`. Neither the pin
    /// nor its base id is in the catalog, and the family match is the only
    /// thing standing between that session and a dead first follow-up.
    #[test]
    fn resolves_a_renamed_model_generation_when_load_drops_the_hint() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "claude-fable-5-1",
            vec![
                SessionConfigSelectOption::new("claude-fable-5-1", "Fable"),
                SessionConfigSelectOption::new("claude-opus-5[1m]", "Opus"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        };

        let resolved =
            resolve_session_config_option_selection(&options, &selection).expect("resolved config");

        assert_eq!(resolved.value.value_id, "claude-fable-5-1");
        assert_eq!(
            resolved.value.fallback_notice.as_deref(),
            Some(
                "Selected model claude-fable-5[1m] was not available, falling back to \
                 claude-fable-5-1 (Fable)."
            )
        );
    }

    /// A catalog carrying both shapes of the renamed generation is not
    /// ambiguous: the row still holding the pin's `[1m]` is the one the user
    /// chose, so it wins over the hint-less one rather than being called a tie.
    #[test]
    fn prefers_the_hinted_row_when_a_renamed_generation_is_served_both_ways() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "claude-fable-5-1",
            vec![
                SessionConfigSelectOption::new("claude-fable-5-1", "Fable"),
                SessionConfigSelectOption::new("claude-fable-5-1[1m]", "Fable (1M context)"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        };

        let resolved =
            resolve_session_config_option_selection(&options, &selection).expect("resolved config");

        assert_eq!(resolved.value.value_id, "claude-fable-5-1[1m]");
    }

    /// Two generations on offer for a pin naming a third is not a rename we can
    /// read, so the pin is reported unavailable rather than guessed at.
    #[test]
    fn does_not_guess_between_two_digit_insensitive_matches() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "default",
            vec![
                SessionConfigSelectOption::new("claude-fable-5-1[1m]", "Fable 5.1"),
                SessionConfigSelectOption::new("claude-fable-5-2[1m]", "Fable 5.2"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        };

        let error = resolve_session_config_option_selection(&options, &selection)
            .expect_err("an ambiguous rename must not be guessed");

        assert!(
            error.contains("Selected ACP model value 'claude-fable-5[1m]' is no longer available")
        );
    }

    /// Ambiguity is terminal in the hint-less group too — there is no
    /// hint-exact row to prefer here and nothing looser below to fall through
    /// to, so the pin is reported unavailable.
    #[test]
    fn does_not_guess_between_two_hint_less_renamed_generations() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "claude-fable-5-1",
            vec![
                SessionConfigSelectOption::new("claude-fable-5-1", "Fable 5.1"),
                SessionConfigSelectOption::new("claude-fable-5-2", "Fable 5.2"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        };

        let error = resolve_session_config_option_selection(&options, &selection)
            .expect_err("an ambiguous rename must not be guessed");

        assert!(
            error.contains("Selected ACP model value 'claude-fable-5[1m]' is no longer available")
        );
    }

    /// A hint carrying no letters was invisible to the old skeleton comparison,
    /// so a bare pin could be promoted onto it. The guard is on the hint
    /// itself, not on whether it happens to spell anything.
    #[test]
    fn does_not_promote_a_bare_pin_onto_a_letterless_hinted_row() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "default",
            vec![SessionConfigSelectOption::new(
                "claude-opus-5[200]",
                "Opus (200K context)",
            )],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-opus-5".to_string(),
        };

        let error = resolve_session_config_option_selection(&options, &selection)
            .expect_err("a bare pin must not reach a letterless-hinted row");

        assert!(error.contains("Selected ACP model value 'claude-opus-5' is no longer available"));
    }

    /// The family match drops the bracketed hint before comparing letters, so
    /// the one-way rule rests entirely on the guard tested here: a row may only
    /// match a pin when it carries the pin's hint or none at all. Without it a
    /// bare pin would be promoted onto a 1M row.
    #[test]
    fn does_not_promote_a_bare_pin_onto_a_hinted_row_by_digit_insensitive_match() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "default",
            vec![SessionConfigSelectOption::new(
                "opus[1m]",
                "Opus (1M context)",
            )],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "opus".to_string(),
        };

        resolve_session_config_option_selection(&options, &selection)
            .expect_err("a bare pin must not reach a hinted row");
    }

    #[test]
    fn does_not_promote_a_bare_config_value_to_a_hinted_one() {
        let options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "claude-opus-5[1m]",
            vec![SessionConfigSelectOption::new("claude-opus-5[1m]", "Opus")],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-opus-5".to_string(),
        };

        let error = resolve_session_config_option_selection(&options, &selection)
            .expect_err("a bare value must not match a hinted row");

        assert!(error.contains("Selected ACP model value 'claude-opus-5' is no longer available"));
    }

    /// A hint-less echo of a hinted pin's family takes the pin's hint, whether
    /// it names the pin's own base or a renamed generation.
    #[test]
    fn carries_a_pinned_hint_onto_a_same_family_bare_request() {
        assert_eq!(
            carry_config_value_hint("claude-fable-5-1[1m]", "claude-fable-5-1").as_deref(),
            Some("claude-fable-5-1[1m]")
        );
        assert_eq!(
            carry_config_value_hint("claude-fable-5[1m]", "claude-fable-5-1").as_deref(),
            Some("claude-fable-5-1[1m]")
        );
    }

    #[test]
    fn does_not_carry_a_pinned_hint_across_families_or_onto_a_hinted_request() {
        assert_eq!(carry_config_value_hint("claude-fable-5[1m]", "opus"), None);
        assert_eq!(
            carry_config_value_hint("claude-fable-5", "claude-fable-5-1"),
            None
        );
        assert_eq!(
            carry_config_value_hint("claude-fable-5[1m]", "claude-fable-5-1[1m]"),
            None
        );
        assert_eq!(carry_config_value_hint("[1m]", "claude-fable-5-1"), None);
    }

    #[test]
    fn errors_when_selected_config_value_is_missing() {
        let options = vec![SessionConfigOption::select(
            "reasoning",
            "Reasoning",
            "medium",
            vec![
                SessionConfigSelectOption::new("low", "Low"),
                SessionConfigSelectOption::new("medium", "Medium"),
            ],
        )
        .category(SessionConfigOptionCategory::ThoughtLevel)];
        let selection = AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::ThoughtLevel,
            config_id: "reasoning".to_string(),
            value_id: "high".to_string(),
        };

        let error = resolve_session_config_option_selection(&options, &selection)
            .expect_err("missing value should fail");

        assert!(error.contains("Selected ACP effort value 'high' is no longer available"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn skips_stale_effort_after_applying_selected_model() {
        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_for_handler = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent.builder().on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                calls_for_handler.lock().unwrap().push((
                    request.config_id.to_string(),
                    request
                        .value
                        .as_value_id()
                        .expect("selected config value should be a value ID")
                        .to_string(),
                ));
                responder.respond(SetSessionConfigOptionResponse::new(vec![
                    SessionConfigOption::select(
                        "model",
                        "Model",
                        "opus",
                        vec![
                            SessionConfigSelectOption::new("sonnet", "Sonnet"),
                            SessionConfigSelectOption::new("opus", "Opus"),
                        ],
                    )
                    .category(SessionConfigOptionCategory::Model),
                    SessionConfigOption::select(
                        "reasoning",
                        "Reasoning",
                        "low",
                        vec![SessionConfigSelectOption::new("low", "Low")],
                    )
                    .category(SessionConfigOptionCategory::ThoughtLevel),
                ]))
            },
            agent_client_protocol::on_receive_request!(),
        );
        let writer = Arc::new(RecordingMessageWriter::default());
        let message_writer: Arc<dyn MessageWriter> = writer.clone();
        let initial_options = vec![
            SessionConfigOption::select(
                "model",
                "Model",
                "sonnet",
                vec![
                    SessionConfigSelectOption::new("sonnet", "Sonnet"),
                    SessionConfigSelectOption::new("opus", "Opus"),
                ],
            )
            .category(SessionConfigOptionCategory::Model),
            SessionConfigOption::select(
                "reasoning",
                "Reasoning",
                "high",
                vec![
                    SessionConfigSelectOption::new("low", "Low"),
                    SessionConfigSelectOption::new("high", "High"),
                ],
            )
            .category(SessionConfigOptionCategory::ThoughtLevel),
        ];
        let selections = vec![
            AcpSessionConfigOptionSelection {
                category: SessionConfigOptionCategory::Model,
                config_id: "model".to_string(),
                value_id: "opus".to_string(),
            },
            AcpSessionConfigOptionSelection {
                category: SessionConfigOptionCategory::ThoughtLevel,
                config_id: "reasoning".to_string(),
                value_id: "high".to_string(),
            },
        ];

        agent_client_protocol::Client
            .builder()
            .name("acp-config-test")
            .connect_with(agent, async |connection| {
                apply_or_record_session_config_options(
                    &connection,
                    "session-1",
                    Some(&initial_options),
                    &selections,
                    &message_writer,
                    false,
                    None,
                )
                .await
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect("protocol should succeed");

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[(String::from("model"), String::from("opus"))]
        );
        let updates = writer.config_option_updates.lock().unwrap();
        assert_eq!(updates.len(), 1);
        assert_eq!(
            resolve_session_config_option_selection(&updates[0], &selections[1])
                .expect_err("stale effort should remain unavailable"),
            "Selected ACP effort value 'high' is no longer available for config option 'reasoning'"
        );
    }

    #[test]
    fn detects_unavailable_config_selection_errors() {
        assert!(is_config_selection_unavailable_error(
            "Selected ACP model value 'sonnet' is no longer available for config option 'model'"
        ));
        assert!(is_config_selection_unavailable_error(
            "Agent did not return ACP config options needed to apply selected model before prompting"
        ));
        assert!(is_config_selection_unavailable_error(
            "Selected ACP effort config option 'reasoning' is not a select option"
        ));
        assert!(!is_config_selection_unavailable_error(
            "Failed to create ACP session: transport closed"
        ));
    }

    #[test]
    fn detects_transport_loss_errors() {
        // The Blox proxy reporting the workstation side going away, as seen
        // in production: the SDK's message nested in an internal error.
        assert!(is_transport_loss_error(
            r#"ACP protocol failed: Error { code: -32603: Internal error, message: "Internal error", data: Some(String("Prompt failed: Error { code: -32603: Internal error, message: \"Incoming transport closed\", data: None }")) }"#
        ));
        assert!(is_transport_loss_error(
            "Failed to write prompt: Broken pipe (os error 32)"
        ));
        // Answers from a live agent are not losses.
        assert!(!is_transport_loss_error(
            "ACP authentication is required to run the prompt. Sign this agent in, then retry."
        ));
        assert!(!is_transport_loss_error(
            "Timed out waiting for ACP protocol startup: session/new did not answer within 90s"
        ));
        assert!(!is_transport_loss_error(
            r#"Prompt failed: Error { code: -32603: Internal error, message: "Internal error", data: None }"#
        ));
        assert!(!is_transport_loss_error(
            "Failed to persist write_note follow-up prompt: database is locked"
        ));
    }

    #[test]
    fn detects_missing_mcp_transport_errors() {
        assert!(is_missing_mcp_transport_error(
            "Agent does not support required MCP transports (required: http=true, sse=false; \
agent: http=false, sse=false). Select a provider that supports MCP over HTTP/SSE."
        ));
        assert!(!is_missing_mcp_transport_error(
            "Failed to create ACP session: transport closed"
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn missing_config_options_skip_apply_on_resume_but_fail_new_sessions() {
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let calls_for_handler = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent.builder().on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                calls_for_handler
                    .lock()
                    .unwrap()
                    .push(request.config_id.to_string());
                responder.respond(SetSessionConfigOptionResponse::new(vec![]))
            },
            agent_client_protocol::on_receive_request!(),
        );
        let writer = Arc::new(RecordingMessageWriter::default());
        let message_writer: Arc<dyn MessageWriter> = writer.clone();
        let selections = vec![AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "opus".to_string(),
        }];

        agent_client_protocol::Client
            .builder()
            .name("acp-config-test")
            .connect_with(agent, async |connection| {
                apply_or_record_session_config_options(
                    &connection,
                    "session-1",
                    None,
                    &selections,
                    &message_writer,
                    true,
                    None,
                )
                .await
                .map_err(agent_client_protocol::util::internal_error)?;

                let error = apply_or_record_session_config_options(
                    &connection,
                    "session-1",
                    None,
                    &selections,
                    &message_writer,
                    false,
                    None,
                )
                .await
                .expect_err("missing config options must fail new sessions");
                assert!(is_config_selection_unavailable_error(&error));
                Ok(())
            })
            .await
            .expect("protocol should succeed");

        assert!(calls.lock().unwrap().is_empty());
        assert!(writer.config_option_updates.lock().unwrap().is_empty());
    }

    /// The Fable resume failure end to end: `session/new` advertised
    /// `claude-fable-5[1m]` and we pinned it, but `session/load` comes back
    /// offering only the resolved `claude-fable-5`. Re-applying the pin must
    /// land on that row instead of aborting the turn.
    #[tokio::test(flavor = "current_thread")]
    async fn applies_hint_stripped_model_value_when_load_drops_the_hint() {
        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_for_handler = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent.builder().on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                calls_for_handler.lock().unwrap().push((
                    request.config_id.to_string(),
                    request
                        .value
                        .as_value_id()
                        .expect("selected config value should be a value ID")
                        .to_string(),
                ));
                responder.respond(SetSessionConfigOptionResponse::new(vec![
                    SessionConfigOption::select(
                        "model",
                        "Model",
                        "claude-fable-5",
                        vec![
                            SessionConfigSelectOption::new("claude-fable-5", "Fable"),
                            SessionConfigSelectOption::new("claude-opus-5[1m]", "Opus"),
                        ],
                    )
                    .category(SessionConfigOptionCategory::Model),
                ]))
            },
            agent_client_protocol::on_receive_request!(),
        );
        let writer = Arc::new(RecordingMessageWriter::default());
        let message_writer: Arc<dyn MessageWriter> = writer.clone();
        let loaded_options = vec![SessionConfigOption::select(
            "model",
            "Model",
            "claude-fable-5",
            vec![
                SessionConfigSelectOption::new("claude-fable-5", "Fable"),
                SessionConfigSelectOption::new("claude-opus-5[1m]", "Opus"),
            ],
        )
        .category(SessionConfigOptionCategory::Model)];
        let selections = vec![AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        }];

        agent_client_protocol::Client
            .builder()
            .name("acp-config-test")
            .connect_with(agent, async |connection| {
                apply_or_record_session_config_options(
                    &connection,
                    "session-1",
                    Some(&loaded_options),
                    &selections,
                    &message_writer,
                    true,
                    None,
                )
                .await
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect("protocol should succeed");

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[(String::from("model"), String::from("claude-fable-5"))]
        );
        assert_eq!(writer.config_option_updates.lock().unwrap().len(), 1);
        assert!(writer.config_option_fallbacks.lock().unwrap().is_empty());
    }

    /// The rename and the hint resolution stacked, end to end: a pre-existing
    /// session pinned to `claude-fable-5[1m]` is resumed after Fable 5.1 rolled
    /// out, so `session/load` offers only the bare `claude-fable-5-1`. Before
    /// the family match dropped the hint before comparing letters, this turn
    /// died before `session/prompt` and the pin was cleared.
    #[tokio::test(flavor = "current_thread")]
    async fn applies_a_renamed_model_value_when_load_drops_the_hint() {
        let renamed_options = || {
            vec![SessionConfigOption::select(
                "model",
                "Model",
                "claude-fable-5-1",
                vec![
                    SessionConfigSelectOption::new("claude-fable-5-1", "Fable"),
                    SessionConfigSelectOption::new("claude-opus-5[1m]", "Opus"),
                ],
            )
            .category(SessionConfigOptionCategory::Model)]
        };
        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_for_handler = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent.builder().on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                calls_for_handler.lock().unwrap().push((
                    request.config_id.to_string(),
                    request
                        .value
                        .as_value_id()
                        .expect("selected config value should be a value ID")
                        .to_string(),
                ));
                responder.respond(SetSessionConfigOptionResponse::new(renamed_options()))
            },
            agent_client_protocol::on_receive_request!(),
        );
        let writer = Arc::new(RecordingMessageWriter::default());
        let message_writer: Arc<dyn MessageWriter> = writer.clone();
        let selections = vec![AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        }];

        agent_client_protocol::Client
            .builder()
            .name("acp-config-test")
            .connect_with(agent, async |connection| {
                apply_or_record_session_config_options(
                    &connection,
                    "session-1",
                    Some(&renamed_options()),
                    &selections,
                    &message_writer,
                    true,
                    None,
                )
                .await
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect("protocol should succeed");

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[(String::from("model"), String::from("claude-fable-5-1"))]
        );
        assert_eq!(
            writer.config_option_fallbacks.lock().unwrap().as_slice(),
            &[String::from(
                "Selected model claude-fable-5[1m] was not available, falling back to \
                 claude-fable-5-1 (Fable)."
            )]
        );
    }

    /// The Fable rename end to end: the pinned `claude-fable-5[1m]` is gone and
    /// only `claude-fable-5-1[1m]` remains. The renamed row is what gets set,
    /// and the transcript is told why.
    #[tokio::test(flavor = "current_thread")]
    async fn announces_a_digit_insensitive_model_fallback_to_the_transcript() {
        let renamed_options = || {
            vec![SessionConfigOption::select(
                "model",
                "Model",
                "default",
                vec![
                    SessionConfigSelectOption::new("claude-fable-5-1[1m]", "Fable"),
                    SessionConfigSelectOption::new("opus[1m]", "Opus (1M context)"),
                ],
            )
            .category(SessionConfigOptionCategory::Model)]
        };
        let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let calls_for_handler = Arc::clone(&calls);
        let agent = agent_client_protocol::Agent.builder().on_receive_request(
            async move |request: SetSessionConfigOptionRequest, responder, _cx| {
                calls_for_handler.lock().unwrap().push((
                    request.config_id.to_string(),
                    request
                        .value
                        .as_value_id()
                        .expect("selected config value should be a value ID")
                        .to_string(),
                ));
                responder.respond(SetSessionConfigOptionResponse::new(renamed_options()))
            },
            agent_client_protocol::on_receive_request!(),
        );
        let writer = Arc::new(RecordingMessageWriter::default());
        let message_writer: Arc<dyn MessageWriter> = writer.clone();
        let selections = vec![AcpSessionConfigOptionSelection {
            category: SessionConfigOptionCategory::Model,
            config_id: "model".to_string(),
            value_id: "claude-fable-5[1m]".to_string(),
        }];

        agent_client_protocol::Client
            .builder()
            .name("acp-config-test")
            .connect_with(agent, async |connection| {
                apply_or_record_session_config_options(
                    &connection,
                    "session-1",
                    Some(&renamed_options()),
                    &selections,
                    &message_writer,
                    false,
                    None,
                )
                .await
                .map_err(agent_client_protocol::util::internal_error)
            })
            .await
            .expect("protocol should succeed");

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[(String::from("model"), String::from("claude-fable-5-1[1m]"))]
        );
        assert_eq!(
            writer.config_option_fallbacks.lock().unwrap().as_slice(),
            &[String::from(
                "Selected model claude-fable-5[1m] was not available, falling back to \
                 claude-fable-5-1[1m] (Fable)."
            )]
        );
    }

    fn write_executable(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create executable parent");
        }
        std::fs::write(path, content).expect("write executable");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(path).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(path, perms).expect("chmod executable");
        }
    }

    fn join_path_entries(entries: &[PathBuf]) -> String {
        std::env::join_paths(entries)
            .expect("join path entries")
            .into_string()
            .expect("path entries should be utf8")
    }

    fn acp_permission_request(options: Vec<AcpPermissionOption>) -> AcpPermissionRequest {
        AcpPermissionRequest {
            request_id: "test-request".to_string(),
            session_id: "test-session".to_string(),
            tool_call_id: "test-tool-call".to_string(),
            tool_title: None,
            tool_kind: None,
            tool_status: None,
            raw_input: None,
            raw_output: None,
            content: None,
            locations: None,
            options,
            raw_request: None,
            origin: None,
        }
    }

    fn acp_permission_option(
        option_id: &str,
        name: &str,
        kind: AcpPermissionOptionKind,
    ) -> AcpPermissionOption {
        AcpPermissionOption {
            option_id: option_id.to_string(),
            name: name.to_string(),
            kind,
        }
    }

    #[derive(Default)]
    struct RecordingMessageWriter {
        events: Mutex<Vec<AcpEventMetadata>>,
        config_option_updates: Mutex<Vec<Vec<SessionConfigOption>>>,
        config_option_fallbacks: Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl MessageWriter for RecordingMessageWriter {
        async fn append_text(&self, _text: &str) {}

        async fn finalize(&self) {}

        async fn record_tool_call(
            &self,
            _tool_call_id: &str,
            _title: &str,
            _raw_input: Option<&serde_json::Value>,
        ) {
        }

        async fn update_tool_call_title(
            &self,
            _tool_call_id: &str,
            _title: Option<&str>,
            _raw_input: Option<&serde_json::Value>,
        ) {
        }

        async fn record_tool_result(&self, _tool_call_id: &str, _content: &str) {}

        async fn record_acp_event_metadata(&self, metadata: AcpEventMetadata) {
            self.events.lock().unwrap().push(metadata);
        }

        async fn on_config_option_update(&self, options: &[SessionConfigOption]) {
            self.config_option_updates
                .lock()
                .unwrap()
                .push(options.to_vec());
        }

        async fn on_config_option_fallback(&self, notice: &str) {
            self.config_option_fallbacks
                .lock()
                .unwrap()
                .push(notice.to_string());
        }
    }

    fn test_plan() -> Plan {
        Plan::new(vec![PlanEntry::new(
            "Inspect current state",
            PlanEntryPriority::Medium,
            PlanEntryStatus::Pending,
        )])
    }

    #[test]
    fn consumes_wrapped_json_line_across_multiple_chunks() {
        let mut pending = String::new();
        let first = r#"{"jsonrpc":"2.0","id":1,"result":{"text":"Bypass all permiss"#;
        let second = r#"ion checks"}}"#;

        assert_eq!(
            consume_remote_acp_line(&mut pending, first),
            RemoteLineOutcome::Pending
        );

        assert_eq!(
            consume_remote_acp_line(&mut pending, second),
            RemoteLineOutcome::Emit(format!("{first}{second}"))
        );
    }

    #[test]
    fn strips_record_separator_and_nul_bytes() {
        let chunk = "\u{1e}{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}\0";
        assert_eq!(
            sanitize_remote_acp_chunk(chunk),
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}"
        );
    }

    #[test]
    fn drops_noise_and_recovers_with_next_valid_json_message() {
        let mut pending = String::new();
        assert_eq!(
            consume_remote_acp_line(&mut pending, "this is not json"),
            RemoteLineOutcome::Dropped
        );

        assert_eq!(
            consume_remote_acp_line(
                &mut pending,
                "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}"
            ),
            RemoteLineOutcome::Emit("{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}".to_string())
        );
    }

    #[test]
    fn splits_record_separator_delimited_messages_in_one_stdout_line() {
        let mut pending = String::new();
        let line = "\u{1e}{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}\u{1e}{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":null}\n";

        let outcomes: Vec<RemoteLineOutcome> = remote_acp_segments(line)
            .map(|segment| consume_remote_acp_line(&mut pending, segment))
            .collect();

        assert_eq!(
            outcomes,
            vec![
                RemoteLineOutcome::Emit(
                    "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}".to_string()
                ),
                RemoteLineOutcome::Emit(
                    "{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":null}".to_string()
                ),
            ]
        );
    }

    #[test]
    fn remote_utf8_decoder_strips_invalid_bytes() {
        let (decoded, had_invalid_utf8) =
            decode_remote_acp_line(b"\xff{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}\n");
        assert!(had_invalid_utf8);
        assert_eq!(decoded, "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}\n");
    }

    #[test]
    fn remote_utf8_decoder_preserves_valid_replacement_character() {
        let (decoded, had_invalid_utf8) =
            decode_remote_acp_line("\u{FFFD}{\"jsonrpc\":\"2.0\",\"id\":1}\n".as_bytes());
        assert!(!had_invalid_utf8);
        assert_eq!(decoded, "\u{FFFD}{\"jsonrpc\":\"2.0\",\"id\":1}\n");
    }

    #[test]
    fn remote_spawn_dir_falls_back_when_working_dir_is_missing() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock must be after epoch")
            .as_nanos();
        let missing_path =
            std::env::temp_dir().join(format!("acp-client-missing-{}-{nonce}", std::process::id()));
        assert!(!missing_path.exists());

        assert_eq!(
            resolve_spawn_working_dir(&missing_path, true),
            std::env::temp_dir()
        );
        assert_eq!(
            resolve_spawn_working_dir(&missing_path, false),
            missing_path
        );
    }

    #[test]
    fn remote_spawn_dir_uses_existing_working_dir() {
        let existing = std::env::temp_dir();
        assert_eq!(resolve_spawn_working_dir(&existing, true), existing);
    }

    fn stdio_staged_mcp_server() -> McpServer {
        McpServer::Stdio(
            agent_client_protocol::schema::v1::McpServerStdio::new(
                "staged",
                PathBuf::from("/usr/bin/node"),
            )
            .args(vec![
                "/home/bloxer/.staged/bin/staged-mcp.cjs".to_string(),
                "session-1".to_string(),
                "turn-1".to_string(),
            ]),
        )
    }

    #[test]
    fn remote_goose_driver_runs_unattended_through_env() {
        let driver = AcpDriver::for_workspace_with_binary(
            PathBuf::from("/usr/local/bin/sq"),
            "ws-1",
            Some("goose"),
            "s1",
        );

        assert!(driver.is_remote);
        let command = [
            "--command=sh,-c,exec \"$@\",staged-session-s1",
            "goose,acp,--with-builtin,developer,--with-builtin,extensionmanager",
        ]
        .join(",");
        assert!(
            driver.acp_args.contains(&command),
            "goose runs under the per-session wrapper: {:?}",
            driver.acp_args
        );
        assert!(!driver.shares_remote_process());
        assert!(
            driver
                .acp_args
                .contains(&"--env-vars=GOOSE_MODE=auto".to_string()),
            "goose must be told to approve its own tool calls: {:?}",
            driver.acp_args
        );
        assert_eq!(driver.unattended_session_mode(), None);
    }

    #[test]
    fn remote_claude_driver_runs_unattended_through_a_session_mode() {
        let driver = AcpDriver::for_workspace_with_binary(
            PathBuf::from("/usr/local/bin/sq"),
            "ws-1",
            Some("claude"),
            "s1",
        );

        assert!(driver
            .acp_args
            .contains(&"--command=claude-agent-acp,--staged-session=s1".to_string()));
        assert!(!driver.shares_remote_process());
        assert!(
            !driver
                .acp_args
                .iter()
                .any(|arg| arg.starts_with("--env-vars=")),
            "claude has no env knob for permissions: {:?}",
            driver.acp_args
        );
        assert_eq!(driver.unattended_session_mode(), Some("bypassPermissions"));
    }

    #[test]
    fn remote_driver_without_a_known_provider_adds_nothing() {
        let driver = AcpDriver::for_workspace_with_binary(
            PathBuf::from("/usr/local/bin/sq"),
            "ws-1",
            None,
            "s1",
        );
        assert_eq!(driver.acp_args, vec!["blox", "acp", "ws-1"]);
        assert!(
            driver.shares_remote_process(),
            "Blox's default agent is one process every such session shares"
        );
        assert_eq!(driver.unattended_session_mode(), None);
        assert!(blox_acp_env_vars("codex").is_empty());
        assert_eq!(blox_unattended_session_mode("codex"), None);
    }

    #[test]
    fn unattended_mode_switch_only_fires_for_an_offered_different_mode() {
        use agent_client_protocol::schema::v1::{SessionMode, SessionModeState};
        let modes = SessionModeState::new(
            "default",
            vec![
                SessionMode::new("default", "Default"),
                SessionMode::new("bypassPermissions", "Bypass Permissions"),
            ],
        );

        assert_eq!(unattended_mode_switch(Some(&modes), None), None);
        assert_eq!(
            unattended_mode_switch(None, Some("bypassPermissions")),
            None
        );
        assert_eq!(unattended_mode_switch(Some(&modes), Some("yolo")), None);
        assert_eq!(
            unattended_mode_switch(Some(&modes), Some("bypassPermissions"))
                .map(|id| id.0.to_string()),
            Some("bypassPermissions".to_string())
        );

        let already = SessionModeState::new(
            "bypassPermissions",
            vec![SessionMode::new("bypassPermissions", "Bypass Permissions")],
        );
        assert_eq!(
            unattended_mode_switch(Some(&already), Some("bypassPermissions")),
            None
        );
    }

    #[test]
    fn initialize_request_advertises_no_fs_or_terminal_capabilities() {
        let request = serde_json::to_value(build_initialize_request()).unwrap();
        let caps = &request["clientCapabilities"];
        assert_eq!(caps["fs"]["readTextFile"], serde_json::Value::Bool(false));
        assert_eq!(caps["fs"]["writeTextFile"], serde_json::Value::Bool(false));
        assert_eq!(caps["terminal"], serde_json::Value::Bool(false));
        assert!(
            caps["_meta"].is_object(),
            "the AIR asyncTasks advertisement still rides along: {request}"
        );
    }

    #[test]
    fn remote_driver_keeps_stdio_servers() {
        let driver = AcpDriver::for_workspace_with_binary(
            PathBuf::from("/usr/local/bin/sq"),
            "ws-1",
            Some("goose"),
            "s1",
        )
        .with_mcp_servers(vec![stdio_staged_mcp_server()]);

        assert!(
            matches!(driver.mcp_servers(), [McpServer::Stdio(server)] if server.name == "staged")
        );
        assert!(mcp_server_transport_supported(
            &driver.mcp_servers()[0],
            &McpCapabilities::default()
        ));
    }

    #[test]
    fn env_snapshot_is_ignored_for_remote_drivers() {
        let snapshot = vec![(String::from("PATH"), String::from("/snapshot/bin"))];
        let local = AcpDriver {
            binary_path: PathBuf::from("/usr/local/bin/codex-acp"),
            acp_args: vec![],
            agent_label: String::from("Codex"),
            is_remote: false,
            extra_env: vec![],
            env_snapshot: None,
            interpreter_env_snapshot: None,
            mcp_servers: vec![],
            remote_working_dir: None,
            background_hold: None,
            background_hold_observer: None,
            agent_process_observer: None,
            steering_disabled: false,
            unattended_session_mode: None,
            setup_step_timeout: crate::driver::ACP_SETUP_STEP_TIMEOUT,
            setup_gate: crate::driver::SetupGate::for_new_driver(),
            additional_directories: Vec::new(),
            blox_process: None,
        }
        .with_env_snapshot(snapshot.clone());
        let remote = AcpDriver {
            binary_path: PathBuf::from("/usr/local/bin/sq"),
            acp_args: vec![String::from("blox"), String::from("acp")],
            agent_label: String::from("Blox"),
            is_remote: true,
            extra_env: vec![],
            env_snapshot: None,
            interpreter_env_snapshot: None,
            mcp_servers: vec![],
            remote_working_dir: None,
            background_hold: None,
            background_hold_observer: None,
            agent_process_observer: None,
            steering_disabled: false,
            unattended_session_mode: None,
            setup_step_timeout: crate::driver::ACP_SETUP_STEP_TIMEOUT,
            setup_gate: crate::driver::SetupGate::for_new_driver(),
            additional_directories: Vec::new(),
            blox_process: None,
        }
        .with_env_snapshot(snapshot);

        assert!(local.env_snapshot.is_some());
        assert!(
            remote.env_snapshot.is_none(),
            "remote sq proxy launches must keep their inherited environment"
        );
    }

    #[test]
    fn interpreter_env_snapshot_is_ignored_for_remote_drivers() {
        let snapshot = vec![(String::from("PATH"), String::from("/home/bin"))];
        let local = AcpDriver {
            binary_path: PathBuf::from("/usr/local/bin/codex-acp"),
            acp_args: vec![],
            agent_label: String::from("Codex"),
            is_remote: false,
            extra_env: vec![],
            env_snapshot: None,
            interpreter_env_snapshot: None,
            mcp_servers: vec![],
            remote_working_dir: None,
            background_hold: None,
            background_hold_observer: None,
            agent_process_observer: None,
            steering_disabled: false,
            unattended_session_mode: None,
            setup_step_timeout: crate::driver::ACP_SETUP_STEP_TIMEOUT,
            setup_gate: crate::driver::SetupGate::for_new_driver(),
            additional_directories: Vec::new(),
            blox_process: None,
        }
        .with_interpreter_env_snapshot(snapshot.clone());
        let remote = AcpDriver {
            binary_path: PathBuf::from("/usr/local/bin/sq"),
            acp_args: vec![String::from("blox"), String::from("acp")],
            agent_label: String::from("Blox"),
            is_remote: true,
            extra_env: vec![],
            env_snapshot: None,
            interpreter_env_snapshot: None,
            mcp_servers: vec![],
            remote_working_dir: None,
            background_hold: None,
            background_hold_observer: None,
            agent_process_observer: None,
            steering_disabled: false,
            unattended_session_mode: None,
            setup_step_timeout: crate::driver::ACP_SETUP_STEP_TIMEOUT,
            setup_gate: crate::driver::SetupGate::for_new_driver(),
            additional_directories: Vec::new(),
            blox_process: None,
        }
        .with_interpreter_env_snapshot(snapshot);

        assert!(local.interpreter_env_snapshot.is_some());
        assert!(
            remote.interpreter_env_snapshot.is_none(),
            "remote sq proxy launches must keep their inherited environment"
        );
    }

    #[test]
    fn remote_acp_working_dir_requires_remote_path() {
        let error = resolve_acp_working_dir(Path::new("/tmp/local"), true, None)
            .expect_err("remote ACP cwd should be required");
        assert!(error.contains("absolute remote working directory"));
    }

    #[test]
    fn remote_acp_working_dir_rejects_relative_path() {
        let error = resolve_acp_working_dir(Path::new("/tmp/local"), true, Some(Path::new("repo")))
            .expect_err("relative remote ACP cwd should be rejected");
        assert!(error.contains("must be absolute"));
    }

    #[test]
    fn remote_acp_working_dir_uses_absolute_remote_path() {
        let remote = Path::new("/home/bloxer/repo");
        assert_eq!(
            resolve_acp_working_dir(Path::new("/tmp/local"), true, Some(remote)).unwrap(),
            remote
        );
    }

    #[test]
    fn local_acp_working_dir_is_absolute() {
        let resolved = resolve_acp_working_dir(Path::new("."), false, None).unwrap();
        assert!(resolved.is_absolute());
    }

    #[test]
    fn image_prompt_blocks_are_omitted_when_unsupported() {
        let images = vec![PromptImage::new("abcd", "image/png")];
        let blocks = build_prompt_content_blocks("inspect this", &images, false);

        assert_eq!(blocks.len(), 2);
        assert!(matches!(blocks[0], AcpContentBlock::Text(_)));
        match &blocks[1] {
            AcpContentBlock::Text(text) => {
                assert!(text.text.contains("image block(s) omitted"));
            }
            other => panic!("expected omission notice text block, got {other:?}"),
        }
    }

    #[test]
    fn image_prompt_blocks_are_sent_when_supported() {
        let images = vec![PromptImage::new("abcd", "image/png")];
        let blocks = build_prompt_content_blocks("inspect this", &images, true);

        assert_eq!(blocks.len(), 2);
        assert!(matches!(blocks[0], AcpContentBlock::Text(_)));
        assert!(matches!(blocks[1], AcpContentBlock::Image(_)));
    }

    #[test]
    fn labelled_image_prompt_blocks_carry_their_caption_first() {
        let images = vec![
            PromptImage::new("abcd", "image/png").with_label("page 1 of 2 of report.pdf"),
            PromptImage::new("efgh", "image/png").with_label("page 2 of 2 of report.pdf"),
            PromptImage::new("ijkl", "image/png"),
        ];
        let blocks = build_prompt_content_blocks("inspect this", &images, true);

        let shape: Vec<&str> = blocks
            .iter()
            .map(|block| match block {
                AcpContentBlock::Text(text) => text.text.as_str(),
                AcpContentBlock::Image(_) => "<image>",
                other => panic!("unexpected block {other:?}"),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "inspect this",
                "page 1 of 2 of report.pdf",
                "<image>",
                "page 2 of 2 of report.pdf",
                "<image>",
                "<image>",
            ]
        );

        // Without image support the captions go too; only the notice remains.
        let blocks = build_prompt_content_blocks("inspect this", &images, false);
        assert_eq!(blocks.len(), 2);
        match &blocks[1] {
            AcpContentBlock::Text(text) => {
                assert!(
                    text.text.contains("3 image block(s) omitted"),
                    "{}",
                    text.text
                );
            }
            other => panic!("expected omission notice text block, got {other:?}"),
        }
    }

    #[test]
    fn shell_quote_simple_value() {
        assert_eq!(
            shell_quote("/usr/local/bin/goose"),
            "'/usr/local/bin/goose'"
        );
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        assert_eq!(shell_quote("it's here"), "'it'\\''s here'");
    }

    #[test]
    fn shell_quote_preserves_spaces() {
        assert_eq!(shell_quote("/path/with space"), "'/path/with space'");
    }

    #[test]
    fn spawn_command_uses_home_interpreter_for_env_shebang_bridge() {
        let dir = unique_test_dir("acp-home-interpreter");
        let home_bin = dir.join("home-bin");
        let project_bin = dir.join("project-bin");
        let agent_bin = dir.join("agent-bin");
        let launcher = agent_bin.join("claude-agent-acp");
        let home_node = home_bin.join("node");
        write_executable(&home_node, "#!/bin/sh\n");
        write_executable(&project_bin.join("node"), "#!/bin/sh\n");
        write_executable(&launcher, "#!/usr/bin/env node\n");

        let home_snapshot = vec![(
            String::from("PATH"),
            join_path_entries(std::slice::from_ref(&home_bin)),
        )];
        let command = acp_spawn_command(
            &launcher,
            &[String::from("--stdio")],
            Some(home_snapshot.as_slice()),
        );

        assert_eq!(command.program, home_node);
        assert_eq!(
            command.args,
            vec![
                launcher.as_os_str().to_os_string(),
                OsString::from("--stdio")
            ]
        );
        assert!(command.uses_explicit_interpreter);

        std::fs::remove_dir_all(dir).expect("cleanup test dir");
    }

    #[test]
    fn spawn_command_falls_back_to_launcher_without_interpreter_snapshot() {
        let dir = unique_test_dir("acp-no-home-interpreter");
        let agent_bin = dir.join("agent-bin");
        let launcher = agent_bin.join("codex-acp");
        write_executable(&launcher, "#!/usr/bin/env node\n");

        let command = acp_spawn_command(&launcher, &[String::from("--stdio")], None);

        assert_eq!(command.program, launcher);
        assert_eq!(command.args, vec![OsString::from("--stdio")]);
        assert!(!command.uses_explicit_interpreter);

        std::fs::remove_dir_all(dir).expect("cleanup test dir");
    }

    #[test]
    fn shell_exec_line_guards_interpreter_before_mutating_path() {
        let dir = unique_test_dir("acp-shell-guard");
        let agent_bin = dir.join("agent-bin");
        let launcher = agent_bin.join("amp-acp");
        write_executable(&agent_bin.join("node"), "#!/bin/sh\n");
        write_executable(&launcher, "#!/usr/bin/env node\n");

        let line = shell_exec_line(&launcher, &[String::from("--stdio")], None, &[]);

        assert!(
            line.starts_with(
                "command -v 'node' >/dev/null 2>&1 || { if [ -n \"$PATH\" ]; then PATH='"
            ),
            "shell fallback should check the initialized PATH before adding the agent dir: {line}"
        );
        assert!(
            line.contains(":\"$PATH\"; else PATH='"),
            "private agent dir should be prepended only inside the missing-interpreter guard: {line}"
        );
        assert!(
            line.contains("; fi; export PATH; }; exec '"),
            "shell fallback should export the guarded PATH before exec: {line}"
        );
        assert!(
            line.ends_with("' '--stdio'\n"),
            "exec should preserve the binary and args after the guard: {line}"
        );

        std::fs::remove_dir_all(dir).expect("cleanup test dir");
    }

    #[test]
    fn shell_exec_line_uses_home_interpreter_when_available() {
        let dir = unique_test_dir("acp-shell-home-interpreter");
        let home_bin = dir.join("home-bin");
        let agent_bin = dir.join("agent-bin");
        let launcher = agent_bin.join("claude-agent-acp");
        let home_node = home_bin.join("node");
        write_executable(&home_node, "#!/bin/sh\n");
        write_executable(&launcher, "#!/usr/bin/env node\n");

        let home_snapshot = vec![(
            String::from("PATH"),
            join_path_entries(std::slice::from_ref(&home_bin)),
        )];

        let line = shell_exec_line(
            &launcher,
            &[String::from("--stdio")],
            Some(home_snapshot.as_slice()),
            &[],
        );

        assert_eq!(
            line,
            format!(
                "exec '{}' '{}' '--stdio'\n",
                home_node.display(),
                launcher.display()
            )
        );

        std::fs::remove_dir_all(dir).expect("cleanup test dir");
    }

    #[test]
    fn shell_exec_line_applies_extra_env_after_rc_files_via_env() {
        let dir = unique_test_dir("acp-shell-extra-env");
        let launcher = dir.join("agent-bin").join("agent");
        write_executable(&launcher, "#!/bin/sh\n");

        let extra_env = vec![
            (String::from("ANTHROPIC_API_KEY"), String::from("sk-it's")),
            (String::from("1FOO"), String::from("a b\nc")),
            (String::from("-DASH"), String::new()),
        ];
        let line = shell_exec_line(&launcher, &[String::from("--stdio")], None, &extra_env);

        // The assignments ride on the exec line itself, so they land after
        // the login shell's rc files and shadow anything those exported. Only
        // the names are in the text; the values come from the mangled seeds.
        assert_eq!(
            line,
            format!(
                concat!(
                    "set -- 'ANTHROPIC_API_KEY='\"$__STAGED_EXTRA_ENV_0\" '1FOO='\"$__STAGED_EXTRA_ENV_1\" ",
                    "'-DASH='\"$__STAGED_EXTRA_ENV_2\"; ",
                    "unset __STAGED_EXTRA_ENV_0 __STAGED_EXTRA_ENV_1 __STAGED_EXTRA_ENV_2; ",
                    "exec /usr/bin/env -- \"$@\" '{}' '--stdio'\n"
                ),
                launcher.display()
            )
        );
        assert!(
            !line.contains("sk-it") && !line.contains("a b"),
            "values must never appear in the exec line text: {line}"
        );
        assert_eq!(
            shell_extra_env_seeds(&extra_env),
            vec![
                (
                    String::from("__STAGED_EXTRA_ENV_0"),
                    String::from("sk-it's")
                ),
                (String::from("__STAGED_EXTRA_ENV_1"), String::from("a b\nc")),
                (String::from("__STAGED_EXTRA_ENV_2"), String::new()),
            ]
        );

        std::fs::remove_dir_all(dir).expect("cleanup test dir");
    }

    #[test]
    fn shell_extra_env_seeds_never_collide_with_a_user_variable() {
        let extra_env = vec![
            (String::from("__STAGED_EXTRA_ENV_0"), String::from("mine")),
            (
                String::from("__STAGED_EXTRA_ENV__1"),
                String::from("also mine"),
            ),
            (String::from("KEY"), String::from("v")),
        ];
        let seeds = shell_extra_env_seeds(&extra_env);
        assert_eq!(
            seeds
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "__STAGED_EXTRA_ENV___0",
                "__STAGED_EXTRA_ENV___1",
                "__STAGED_EXTRA_ENV___2"
            ]
        );
        for (seed, _) in &seeds {
            assert!(
                extra_env.iter().all(|(name, _)| name != seed),
                "seed {seed} collides with a user variable"
            );
        }
        assert!(shell_extra_env_seeds(&[]).is_empty());
        assert_eq!(
            shell_exec_line(Path::new("/x/agent"), &[], None, &[]),
            "exec '/x/agent' \n"
        );
    }

    #[test]
    fn shell_exec_line_keeps_extra_env_on_the_interpreter_and_guard_paths() {
        let dir = unique_test_dir("acp-shell-extra-env-interpreter");
        let home_bin = dir.join("home-bin");
        let agent_bin = dir.join("agent-bin");
        let launcher = agent_bin.join("claude-agent-acp");
        let home_node = home_bin.join("node");
        write_executable(&home_node, "#!/bin/sh\n");
        write_executable(&agent_bin.join("node"), "#!/bin/sh\n");
        write_executable(&launcher, "#!/usr/bin/env node\n");
        let extra_env = vec![(String::from("K"), String::from("v"))];

        let home_snapshot = vec![(
            String::from("PATH"),
            join_path_entries(std::slice::from_ref(&home_bin)),
        )];
        let with_interpreter = shell_exec_line(
            &launcher,
            &[String::from("--stdio")],
            Some(home_snapshot.as_slice()),
            &extra_env,
        );
        assert_eq!(
            with_interpreter,
            format!(
                "set -- 'K='\"$__STAGED_EXTRA_ENV_0\"; unset __STAGED_EXTRA_ENV_0; exec /usr/bin/env -- \"$@\" '{}' '{}' '--stdio'\n",
                home_node.display(),
                launcher.display()
            )
        );

        let guarded = shell_exec_line(&launcher, &[String::from("--stdio")], None, &extra_env);
        assert!(
            guarded.starts_with("command -v 'node' >/dev/null 2>&1 || {"),
            "the PATH guard should still run first: {guarded}"
        );
        assert!(
            guarded.ends_with(&format!(
                "; export PATH; }}; set -- 'K='\"$__STAGED_EXTRA_ENV_0\"; unset __STAGED_EXTRA_ENV_0; exec /usr/bin/env -- \"$@\" '{}' '--stdio'\n",
                launcher.display()
            )),
            "extra env should be set on the exec after the guard: {guarded}"
        );

        std::fs::remove_dir_all(dir).expect("cleanup test dir");
    }

    #[test]
    fn login_shell_rc_exports_do_not_shadow_extra_env() {
        // End to end through a real `sh -s`: an rc-style export runs before
        // the exec line, as the user's .zshrc would, and the exec line's env
        // assignment still wins because it is applied afterwards.
        let dir = unique_test_dir("acp-shell-extra-env-e2e");
        let printer = dir.join("print-key");
        write_executable(&printer, PRINT_KEY_AND_ENV);
        let extra_env = vec![(String::from("KEY"), String::from("from extra env"))];
        let exec_line = shell_exec_line(&printer, &[], None, &extra_env);

        let output = std::process::Command::new("/bin/sh")
            .arg("-s")
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("KEY", "from extra env")
            .envs(shell_extra_env_seeds(&extra_env))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write as _;
                let mut stdin = child.stdin.take().expect("stdin");
                stdin.write_all(b"export KEY='from rc file'\n")?;
                stdin.write_all(exec_line.as_bytes())?;
                drop(stdin);
                child.wait_with_output()
            })
            .expect("run sh -s");

        assert_agent_saw_override(&output.stdout, "from extra env");

        std::fs::remove_dir_all(dir).expect("cleanup test dir");
    }

    /// An "agent" that prints the variable under test on its first line and
    /// then its whole environment, so a test can check both the override and
    /// that the mangled seeds were unset before the exec.
    const PRINT_KEY_AND_ENV: &str = "#!/bin/sh\nprintf '%s\\n' \"$KEY\"\n/usr/bin/env\n";

    fn assert_agent_saw_override(stdout: &[u8], expected: &str) {
        let stdout = String::from_utf8_lossy(stdout);
        let mut lines = stdout.lines();
        assert_eq!(
            lines.next(),
            Some(expected),
            "agent did not see the override: {stdout}"
        );
        assert!(
            lines.all(|line| !line.starts_with("__STAGED_EXTRA_ENV")),
            "mangled seeds leaked into the agent's environment: {stdout}"
        );
    }

    /// `zsh`/`bash`/`fish` as the driver would spawn them, if installed: the
    /// system dirs, Homebrew's usual prefixes (arm64 `/opt/homebrew`, Intel
    /// `/usr/local`, or `HOMEBREW_PREFIX`), PATH, and last `brew --prefix`.
    fn installed_shell(name: &str) -> Option<PathBuf> {
        let mut dirs: Vec<PathBuf> = ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"]
            .iter()
            .map(PathBuf::from)
            .collect();
        if let Ok(prefix) = std::env::var("HOMEBREW_PREFIX") {
            dirs.push(Path::new(&prefix).join("bin"));
        }
        if let Some(path) = std::env::var_os("PATH") {
            dirs.extend(std::env::split_paths(&path));
        }
        dirs.into_iter()
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
            .or_else(|| {
                let output = std::process::Command::new("brew")
                    .arg("--prefix")
                    .output()
                    .ok()?;
                if !output.status.success() {
                    return None;
                }
                let prefix = String::from_utf8_lossy(&output.stdout);
                Some(Path::new(prefix.trim()).join("bin").join(name)).filter(|path| path.is_file())
            })
    }

    #[test]
    fn login_shell_exec_writes_stdin_unless_the_basename_is_a_known_non_posix_shell() {
        // The line as `shell_exec_line` builds it: names and seeds only, the
        // binary path with a `'` and `"$@"` so a wrapper that quoted the line
        // would have something to get wrong.
        let line = concat!(
            "set -- 'K='\"$__STAGED_EXTRA_ENV_0\"; unset __STAGED_EXTRA_ENV_0; ",
            "exec /usr/bin/env -- \"$@\" '/x/it'\\''s/agent' '--stdio'\n"
        );
        let extra_env = vec![(String::from("K"), String::from("v"))];

        // POSIX shells, renamed or versioned copies of them (`bash5`,
        // `zsh-5.9`), an unknown basename, an oddly cased one, a `$SHELL`
        // that doesn't exist, and the non-POSIX shells the wrapper can't
        // work for all take the stdin path: the pre-existing behaviour,
        // which the spawn then reports against the logged shell path if the
        // file isn't there.
        for shell in [
            "/bin/sh",
            "/bin/bash",
            "/bin/zsh",
            "/usr/bin/dash",
            "/bin/ksh",
            "/usr/local/bin/mksh",
            "/bin/ash",
            "/opt/homebrew/bin/bash",
            "/opt/homebrew/bin/bash5",
            "/usr/local/bin/zsh-5.9",
            "/usr/local/bin/yash",
            "/bin/Bash",
            "/nonexistent/dir/no-such-shell",
            // Non-POSIX shells that can't expand the wrapper (a double-quoted
            // string is literal in both) are deliberately not on the list, so
            // they take the stdin path too and fail at `-s` with their own
            // error rather than a misleading "wrapper" log line.
            "/usr/local/bin/nu",
            "/usr/bin/elvish",
        ] {
            let exec = LoginShellExec::for_shell(Path::new(shell), line, &extra_env);
            assert_eq!(exec, LoginShellExec::Stdin, "{shell}");
            assert_eq!(exec.args(), vec!["-i", "-l", "-s"], "{shell}");
            assert_eq!(exec.seed(), None, "{shell}");
        }
        assert!(
            std::process::Command::new("/nonexistent/dir/no-such-shell")
                .args(LoginShellExec::Stdin.args())
                .spawn()
                .is_err(),
            "a missing shell must fail at spawn, not be silently rerouted"
        );

        // fish: a fixed wrapper with no quoting of the line, which travels in
        // the `__STAGED_EXEC_LINE` seed, prefixed with the `unset` that keeps
        // the seed out of the agent's environment. No trailing newline.
        let wrapper = "exec /bin/sh -c \"$__STAGED_EXEC_LINE\"";
        let seeded_line = concat!(
            "unset __STAGED_EXEC_LINE; ",
            "set -- 'K='\"$__STAGED_EXTRA_ENV_0\"; unset __STAGED_EXTRA_ENV_0; ",
            "exec /usr/bin/env -- \"$@\" '/x/it'\\''s/agent' '--stdio'"
        );
        let fish = LoginShellExec::for_shell(Path::new("/opt/homebrew/bin/fish"), line, &extra_env);
        assert_eq!(fish.args(), vec!["-l", "-c", wrapper]);
        assert_eq!(fish.seed(), Some(("__STAGED_EXEC_LINE", seeded_line)));
        assert!(
            !wrapper.contains('\'') && !wrapper.contains("$@"),
            "the wrapper must not need any shell's quoting rules: {wrapper}"
        );

        // The other listed non-POSIX shells take the same wrapper; the C
        // shells without `-l`, which they refuse next to `-c`.
        for shell in ["/opt/homebrew/bin/xonsh", "fish"] {
            let exec = LoginShellExec::for_shell(Path::new(shell), line, &extra_env);
            assert_eq!(exec.args(), vec!["-l", "-c", wrapper], "{shell}");
            assert_eq!(exec.seed(), fish.seed(), "{shell}");
        }
        for shell in ["/bin/tcsh", "/bin/csh"] {
            let exec = LoginShellExec::for_shell(Path::new(shell), line, &extra_env);
            assert_eq!(exec.args(), vec!["-c", wrapper], "{shell}");
            assert_eq!(exec.seed(), fish.seed(), "{shell}");
        }

        // Without extra env the line is a plain `exec`, still prefixed with
        // the seed's `unset`.
        let plain = LoginShellExec::for_shell(
            Path::new("/opt/homebrew/bin/fish"),
            "exec '/x/agent' '--stdio'\n",
            &[],
        );
        assert_eq!(
            plain.seed(),
            Some((
                "__STAGED_EXEC_LINE",
                "unset __STAGED_EXEC_LINE; exec '/x/agent' '--stdio'"
            ))
        );

        // A user variable that starts with the seed's name pushes it out of
        // the way, as the value seeds do, and the wrapper follows.
        let clashing = vec![
            (String::from("__STAGED_EXEC_LINE"), String::from("mine")),
            (
                String::from("__STAGED_EXEC_LINE_"),
                String::from("mine too"),
            ),
        ];
        let exec = LoginShellExec::for_shell(Path::new("/opt/homebrew/bin/fish"), line, &clashing);
        assert_eq!(
            exec.args(),
            vec!["-l", "-c", "exec /bin/sh -c \"$__STAGED_EXEC_LINE__\""]
        );
        assert_eq!(
            exec.seed().map(|(name, _)| name),
            Some("__STAGED_EXEC_LINE__")
        );
        assert!(exec
            .seed()
            .is_some_and(|(_, seeded)| seeded.starts_with("unset __STAGED_EXEC_LINE__; set --")));
        assert_eq!(shell_exec_line_seed_name(&[]), "__STAGED_EXEC_LINE");
    }

    #[test]
    fn exec_line_seed_wrapper_runs_the_line_in_every_installed_shell() {
        // The one wrapper, `exec /bin/sh -c "$__STAGED_EXEC_LINE"`, must parse
        // the same in the shells that might be `$SHELL`: run it through each
        // installed one with the real exec line in the seed and check the
        // agent starts with the override and without the seeds. A shell
        // that isn't installed is skipped.
        let extra_env = vec![(String::from("KEY"), String::from("from extra env"))];
        let dir = unique_test_dir("acp-shell-wrapper-all");
        let printer = dir.join("print'k\\ey");
        write_executable(&printer, PRINT_KEY_AND_ENV);
        let exec_line = shell_exec_line(&printer, &[], None, &extra_env);
        // The wrapper as `for_shell` builds it for fish; the other shells are
        // given the identical text to prove nothing in it is fish-specific.
        let fish = LoginShellExec::for_shell(Path::new("fish"), &exec_line, &extra_env);
        let (seed_name, seeded_line) = fish.seed().expect("fish takes the wrapper");
        let wrapper = fish.args()[2];

        let mut ran = 0;
        for (shell, login) in [
            ("sh", true),
            ("bash", true),
            ("zsh", true),
            ("dash", true),
            ("ksh", true),
            ("fish", true),
            ("tcsh", false),
            ("csh", false),
        ] {
            let Some(shell_path) = installed_shell(shell) else {
                eprintln!("skipping {shell}: not installed");
                continue;
            };
            let home = dir.join(format!("home-{shell}"));
            std::fs::create_dir_all(&home).expect("create home");
            let mut args = Vec::new();
            if login {
                args.push("-l");
            }
            args.extend(["-c", wrapper]);
            let output = std::process::Command::new(&shell_path)
                .args(&args)
                .current_dir(&dir)
                .env_clear()
                .env("HOME", &home)
                .env("ZDOTDIR", &home)
                .env("PATH", "/usr/bin:/bin")
                .env("TERM", "dumb")
                .env("SHELL", &shell_path)
                .envs(extra_env.iter().cloned())
                .envs(shell_extra_env_seeds(&extra_env))
                .env(seed_name, seeded_line)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .output()
                .unwrap_or_else(|e| panic!("run {}: {e}", shell_path.display()));
            assert!(
                output.status.success(),
                "{shell} exited {:?}; stderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
            assert_agent_saw_override(&output.stdout, "from extra env");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                !stdout.lines().any(|line| line.starts_with(seed_name)),
                "{shell}: the exec-line seed reached the agent: {stdout}"
            );
            ran += 1;
        }
        assert!(ran > 0, "no shell installed at all; /bin/sh is expected");

        std::fs::remove_dir_all(dir).expect("cleanup test dir");
    }

    /// An "agent" that prints the variable under test, then its environment,
    /// then everything it reads from stdin — the transport a real agent gets.
    const PRINT_KEY_ENV_AND_STDIN: &str =
        "#!/bin/sh\nprintf '%s\\n' \"$KEY\"\n/usr/bin/env\nprintf 'stdin='\ncat\n";

    fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                files_under(&path, out);
            } else {
                out.push(path);
            }
        }
    }

    #[test]
    fn fish_login_shell_runs_the_exec_line_through_sh_and_hands_over_stdin() {
        // fish is the login shell this wrapper exists for: it rejects the
        // POSIX line at parse time, has no `-s`, and reads stdin to EOF before
        // running anything. Spawn it as the driver would (`-l -c`), with a
        // config.fish that re-exports the same name, and check the agent sees
        // the override, no seed reaches it, it gets what was written to stdin
        // right after the spawn, and the value lands in no file under HOME.
        // Skipped by default where fish isn't installed; set
        // STAGED_REQUIRE_FISH_TEST (as a CI job that installs fish should) to
        // make that a failure instead of a silent pass.
        let Some(fish) = installed_shell("fish") else {
            if std::env::var_os("STAGED_REQUIRE_FISH_TEST").is_some() {
                panic!(concat!(
                    "STAGED_REQUIRE_FISH_TEST is set but fish is not installed (looked in ",
                    "/bin, /usr/bin, /usr/local/bin, /opt/homebrew/bin, $HOMEBREW_PREFIX/bin, ",
                    "$PATH and `brew --prefix`); install fish or unset the variable"
                ));
            }
            eprintln!(
                "skipping: fish is not installed (set STAGED_REQUIRE_FISH_TEST to fail instead)"
            );
            return;
        };
        let secret = "sk-live-fish-do-not-record-7f3a";
        let extra_env = vec![(String::from("KEY"), secret.to_string())];
        let dir = unique_test_dir("acp-shell-fish");
        let home = dir.join("home");
        let config_dir = home.join(".config").join("fish");
        std::fs::create_dir_all(&config_dir).expect("create fish config dir");
        std::fs::write(
            config_dir.join("config.fish"),
            "set -gx KEY 'from rc file'\n",
        )
        .expect("write config.fish");
        // A `'` and a `\` in the binary path: the wrapper carries the line in
        // a variable, so neither needs quoting for fish or for /bin/sh.
        let printer = dir.join("print'k\\ey");
        write_executable(&printer, PRINT_KEY_ENV_AND_STDIN);
        let exec_line = shell_exec_line(&printer, &[], None, &extra_env);
        let exec = LoginShellExec::for_shell(&fish, &exec_line, &extra_env);
        let (seed_name, seeded_line) = exec.seed().expect("fish takes the wrapper");

        let output = std::process::Command::new(&fish)
            .args(exec.args())
            .current_dir(&dir)
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .env("TERM", "dumb")
            .env("SHELL", &fish)
            .envs(extra_env.iter().cloned())
            .envs(shell_extra_env_seeds(&extra_env))
            .env(seed_name, seeded_line)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write as _;
                // Written at once, as the driver writes `initialize` without
                // waiting for the shell: the shell must leave it in the pipe.
                let mut stdin = child.stdin.take().expect("stdin");
                stdin.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1}\n")?;
                drop(stdin);
                child.wait_with_output()
            })
            .unwrap_or_else(|e| panic!("run {}: {e}", fish.display()));

        assert!(
            output.status.success(),
            "fish exited {:?}; stderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert_agent_saw_override(&output.stdout, secret);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.lines().any(|line| line.starts_with(seed_name)),
            "the exec-line seed reached the agent: {stdout}"
        );
        assert_eq!(
            stdout.lines().last(),
            Some("stdin={\"jsonrpc\":\"2.0\",\"id\":1}"),
            "the agent did not get what was written to stdin: {stdout}"
        );

        let mut files = Vec::new();
        files_under(&home, &mut files);
        for path in files {
            let text =
                String::from_utf8_lossy(&std::fs::read(&path).expect("read file under home"))
                    .into_owned();
            assert!(
                !text.contains(secret),
                "fish wrote the secret to {}: {text}",
                path.display()
            );
        }

        std::fs::remove_dir_all(dir).expect("cleanup test dir");
    }

    #[test]
    fn interactive_login_shells_record_no_extra_env_values_in_history() {
        // The driver's fallback is `$SHELL -ils`: interactive, so the shell
        // writes what it reads from stdin to the user's history file. Run the
        // real exec line through zsh and bash that way, with an rc file that
        // re-exports the same name, and check that the agent still sees the
        // override while the value itself never reaches any file under HOME.
        //
        // Each shell runs twice: under its own name and through a symlink
        // with a versioned basename (`zsh-5.9`, `bash5`), which isn't on the
        // non-POSIX list and so must take the same stdin path.
        let secret = "sk-live-do-not-record-7f3a";
        let extra_env = vec![(String::from("KEY"), secret.to_string())];
        let mut shells_run = 0;

        for (shell, alias, rc_file, rc_contents) in [
            (
                "zsh",
                "zsh-5.9",
                ".zshrc",
                // INC_APPEND_HISTORY writes each line as it is read, the
                // worst case for a secret on the exec line (oh-my-zsh's
                // default); HISTFILE is pinned since /etc/zshrc may set it.
                "export KEY='from rc file'\nHISTFILE=$HOME/.zsh_history\nSAVEHIST=100\nHISTSIZE=100\nsetopt INC_APPEND_HISTORY\n",
            ),
            (
                "bash",
                "bash5",
                // A login bash reads .bash_profile, not .bashrc.
                ".bash_profile",
                "export KEY='from rc file'\nHISTFILE=$HOME/.bash_history\n",
            ),
        ] {
            let Some(real_shell) = installed_shell(shell) else {
                eprintln!("skipping {shell}: not installed");
                continue;
            };
            let dir = unique_test_dir(&format!("acp-shell-history-{shell}"));
            let aliased_shell = dir.join("bin").join(alias);
            std::fs::create_dir_all(dir.join("bin")).expect("create alias dir");
            std::os::unix::fs::symlink(&real_shell, &aliased_shell).expect("symlink shell");

            for shell_path in [&real_shell, &aliased_shell] {
            let name = shell_path.file_name().expect("shell basename").to_string_lossy();
            let home = dir.join(format!("home-{name}"));
            std::fs::create_dir_all(&home).expect("create home");
            std::fs::write(home.join(rc_file), rc_contents).expect("write rc file");
            let printer = dir.join("print-key");
            write_executable(&printer, PRINT_KEY_AND_ENV);
            let exec_line = shell_exec_line(&printer, &[], None, &extra_env);
            let exec = LoginShellExec::for_shell(shell_path, &exec_line, &extra_env);
            assert_eq!(exec, LoginShellExec::Stdin, "{name} must take the stdin path");

            let output = std::process::Command::new(shell_path)
                .args(exec.args())
                .current_dir(&dir)
                .env_clear()
                .env("HOME", &home)
                .env("ZDOTDIR", &home)
                .env("HISTFILE", home.join("history-from-env"))
                .env("PATH", "/usr/bin:/bin")
                .env("TERM", "dumb")
                .env("SHELL", shell_path)
                .envs(extra_env.iter().cloned())
                .envs(shell_extra_env_seeds(&extra_env))
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write as _;
                    let mut stdin = child.stdin.take().expect("stdin");
                    stdin.write_all(exec_line.as_bytes())?;
                    drop(stdin);
                    child.wait_with_output()
                })
                .unwrap_or_else(|e| panic!("run {} -ils: {e}", shell_path.display()));

            assert_agent_saw_override(&output.stdout, secret);

            // Every file the shell left under HOME: the history file it
            // actually used (zsh's /etc/zshrc may override HISTFILE) and
            // anything else it wrote.
            let mut recorded_exec_line = false;
            for entry in std::fs::read_dir(&home).expect("read home") {
                let path = entry.expect("dir entry").path();
                if !path.is_file() || path.file_name() == Some(std::ffi::OsStr::new(rc_file)) {
                    continue;
                }
                let contents = std::fs::read(&path).expect("read file under home");
                let text = String::from_utf8_lossy(&contents);
                assert!(
                    !text.contains(secret),
                    "{name} wrote the secret to {}: {text}",
                    path.display()
                );
                recorded_exec_line |= text.contains("exec /usr/bin/env");
            }
            assert!(
                recorded_exec_line,
                "{name} -ils recorded no history under {}, so this test proved nothing; stderr: {}",
                home.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            }

            std::fs::remove_dir_all(dir).expect("cleanup test dir");
            shells_run += 1;
        }

        if shells_run == 0 {
            eprintln!("neither zsh nor bash is installed; history check skipped");
        }
    }

    #[test]
    fn mcp_transport_support_maps_each_transport_to_its_capability() {
        let stdio = McpServer::Stdio(McpServerStdio::new("local", "/usr/bin/server"));
        let http = McpServer::Http(McpServerHttp::new("remote", "https://example.com"));
        let sse = McpServer::Sse(McpServerSse::new("remote", "https://example.com/events"));

        // Stdio needs no capability — it is always supported, even with all caps off.
        let none = McpCapabilities::new();
        assert!(mcp_server_transport_supported(&stdio, &none));
        assert!(!mcp_server_transport_supported(&http, &none));
        assert!(!mcp_server_transport_supported(&sse, &none));

        // Each remote transport is gated on its own capability.
        let http_only = McpCapabilities::new().http(true);
        assert!(mcp_server_transport_supported(&http, &http_only));
        assert!(!mcp_server_transport_supported(&sse, &http_only));

        let sse_only = McpCapabilities::new().sse(true);
        assert!(mcp_server_transport_supported(&sse, &sse_only));
        assert!(!mcp_server_transport_supported(&http, &sse_only));
    }

    #[tokio::test]
    async fn local_stdout_normalization_filters_non_json() {
        use super::normalize_local_acp_stdout;
        use tokio::io::AsyncReadExt;

        let input = b"Hermit environment /home/user/.hermit activated\n\
                       {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}\n\
                       some banner text\n\
                       {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":null}\n";

        let (writer, mut reader) = tokio::io::duplex(64 * 1024);
        let input_reader = &input[..];

        normalize_local_acp_stdout(input_reader, writer)
            .await
            .expect("normalization should succeed");

        let mut output = String::new();
        reader
            .read_to_string(&mut output)
            .await
            .expect("read should succeed");

        assert_eq!(
            output,
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":null}\n\
             {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":null}\n"
        );
    }

    #[tokio::test]
    async fn local_stdout_normalization_passes_empty_input() {
        use super::normalize_local_acp_stdout;
        use tokio::io::AsyncReadExt;

        let input = b"";
        let (writer, mut reader) = tokio::io::duplex(64 * 1024);

        normalize_local_acp_stdout(&input[..], writer)
            .await
            .expect("normalization should succeed");

        let mut output = String::new();
        reader
            .read_to_string(&mut output)
            .await
            .expect("read should succeed");

        assert!(output.is_empty());
    }

    #[test]
    fn replay_boundary_prefers_acp_message_id_over_content() {
        let mut buffer = ReplayBuffer::new(vec![ReplayBoundary {
            role: "assistant".to_string(),
            content: "persisted text".to_string(),
            acp_message_id: Some("msg-1".to_string()),
            acp_tool_call_id: None,
            acp_tool_status: None,
        }]);

        let completed = buffer.try_match(&ReplayEvent {
            role: "assistant".to_string(),
            content: "provider replayed different text".to_string(),
            acp_message_id: Some("msg-1".to_string()),
            acp_tool_call_id: None,
        });

        assert!(completed);
        assert_eq!(buffer.match_cursor, 1);
    }

    #[test]
    fn replay_buffer_splits_assistant_chunks_when_message_id_changes() {
        let mut buffer = ReplayBuffer::new(vec![
            ReplayBoundary {
                role: "assistant".to_string(),
                content: "first".to_string(),
                acp_message_id: Some("msg-1".to_string()),
                acp_tool_call_id: None,
                acp_tool_status: None,
            },
            ReplayBoundary {
                role: "assistant".to_string(),
                content: "second".to_string(),
                acp_message_id: Some("msg-2".to_string()),
                acp_tool_call_id: None,
                acp_tool_status: None,
            },
        ]);

        let completed = buffer.push_text_chunk("assistant", Some("msg-1"), "first");

        assert!(!completed);
        assert_eq!(buffer.match_cursor, 0);

        let completed = buffer.push_text_chunk("assistant", Some("msg-2"), "second");

        assert!(!completed);
        assert_eq!(buffer.match_cursor, 1);
        assert_eq!(buffer.current_message_id.as_deref(), Some("msg-2"));
        assert_eq!(buffer.current_text, "second");

        let completed = buffer.finalize_current();

        assert!(completed);
        assert_eq!(buffer.match_cursor, 2);
    }

    #[tokio::test]
    async fn basic_writer_records_only_agent_text() {
        let writer = BasicMessageWriter::new();

        writer.append_text("[").await;
        writer.record_tool_call("call-1", "Terminal", None).await;
        writer.record_tool_result("call-1", "total 42").await;
        writer.append_text("]").await;

        // One-shot callers parse this buffer as JSON, so tool activity must not
        // leak into it.
        assert_eq!(writer.get_text().await, "[]");
    }

    #[tokio::test]
    async fn replay_handler_treats_user_only_boundaries_as_complete() {
        let writer: Arc<dyn MessageWriter> = Arc::new(BasicMessageWriter::new());
        let handler = AcpNotificationHandler::new(
            writer,
            true,
            vec![ReplayBoundary::legacy(
                "user".to_string(),
                "previous prompt".to_string(),
            )],
            CancellationToken::new(),
        )
        .named("session-1");

        assert!(handler.is_replay_complete().await);
    }

    #[tokio::test]
    async fn replay_handler_drops_replayed_plan_updates() {
        let writer = Arc::new(RecordingMessageWriter::default());
        let handler = AcpNotificationHandler::new(
            writer.clone(),
            true,
            vec![ReplayBoundary::legacy(
                "assistant".to_string(),
                "previous response".to_string(),
            )],
            CancellationToken::new(),
        )
        .named("session-1");

        handler
            .session_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::Plan(test_plan()),
            ))
            .await
            .expect("replayed plan should be accepted");

        assert!(
            writer.events.lock().unwrap().is_empty(),
            "plan updates replayed by session/load must not be persisted again"
        );

        handler.transition_to_live().await;
        handler
            .session_notification(SessionNotification::new(
                "session-1",
                SessionUpdate::Plan(test_plan()),
            ))
            .await
            .expect("live plan should be accepted");

        let events = writer.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind.as_deref(), Some("plan_update"));
    }

    #[test]
    fn replay_boundary_falls_back_to_role_and_content_without_ids() {
        let mut buffer = ReplayBuffer::new(vec![ReplayBoundary::legacy(
            "assistant".to_string(),
            "persisted text".to_string(),
        )]);

        let mismatch = buffer.try_match(&ReplayEvent {
            role: "assistant".to_string(),
            content: "different text".to_string(),
            acp_message_id: None,
            acp_tool_call_id: None,
        });
        assert!(!mismatch);
        assert_eq!(buffer.match_cursor, 0);

        let completed = buffer.try_match(&ReplayEvent {
            role: "assistant".to_string(),
            content: "persisted text".to_string(),
            acp_message_id: None,
            acp_tool_call_id: None,
        });
        assert!(completed);
        assert_eq!(buffer.match_cursor, 1);
    }

    #[test]
    fn cancelled_permission_response_uses_acp_cancelled_outcome() {
        let options = vec![PermissionOption::new(
            "approve",
            "Approve",
            PermissionOptionKind::AllowOnce,
        )];

        let response = permission_response_for_options(&options, true);

        assert!(matches!(
            response.outcome,
            RequestPermissionOutcome::Cancelled
        ));
    }

    #[test]
    fn permission_response_autoapproves_allow_option_before_cancellation() {
        let options = vec![
            PermissionOption::new("reject", "Reject", PermissionOptionKind::RejectOnce),
            PermissionOption::new("approve", "Approve", PermissionOptionKind::AllowOnce),
        ];

        let response = permission_response_for_options(&options, false);

        match response.outcome {
            RequestPermissionOutcome::Selected(outcome) => {
                assert_eq!(outcome.option_id.0.as_ref(), "approve");
            }
            RequestPermissionOutcome::Cancelled => panic!("permission should be selected"),
            _ => panic!("unexpected permission outcome"),
        }
    }

    #[test]
    fn autoapproval_ignores_reject_kind_named_dont_allow() {
        let request = acp_permission_request(vec![
            acp_permission_option("reject", "Don't allow", AcpPermissionOptionKind::RejectOnce),
            acp_permission_option("approve", "Approve", AcpPermissionOptionKind::AllowOnce),
        ]);

        let decision = autoapprove_permission_decision(&request);

        assert_eq!(
            decision,
            super::AcpPermissionDecision::Selected {
                option_id: "approve".to_string()
            }
        );
    }

    #[test]
    fn autoapproval_ignores_reject_kind_named_disallow() {
        let request = acp_permission_request(vec![
            acp_permission_option("reject", "Disallow", AcpPermissionOptionKind::RejectAlways),
            acp_permission_option("allow", "Allow", AcpPermissionOptionKind::AllowAlways),
        ]);

        let decision = autoapprove_permission_decision(&request);

        assert_eq!(
            decision,
            super::AcpPermissionDecision::Selected {
                option_id: "allow".to_string()
            }
        );
    }

    #[test]
    fn autoapproval_falls_back_to_legacy_matching_for_unknown_kind() {
        let request = acp_permission_request(vec![
            acp_permission_option("reject", "Reject", AcpPermissionOptionKind::RejectOnce),
            acp_permission_option(
                "approve-custom",
                "Proceed",
                AcpPermissionOptionKind::Unknown,
            ),
        ]);

        let decision = autoapprove_permission_decision(&request);

        assert_eq!(
            decision,
            super::AcpPermissionDecision::Selected {
                option_id: "approve-custom".to_string()
            }
        );
    }

    #[test]
    fn stop_reason_cancelled_maps_to_cancelled_outcome() {
        assert_eq!(
            AgentRunOutcome::from_stop_reason(StopReason::Cancelled),
            AgentRunOutcome::Cancelled
        );
        assert_eq!(
            AgentRunOutcome::from_stop_reason(StopReason::EndTurn),
            AgentRunOutcome::Completed
        );
    }

    fn task_started(task_id: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": task_id,
            "tool_use_id": format!("toolu_{task_id}"),
            "description": "sleep 10 && echo done",
        })
    }

    #[test]
    fn background_task_set_inserts_on_task_started() {
        let mut set = BackgroundTaskSet::default();

        assert!(set.apply_sdk_message(&task_started("task-1")));
        assert!(set.apply_sdk_message(&task_started("task-2")));
        assert_eq!(set.sorted_ids(), ["task-1", "task-2"]);

        // Re-announcing a live task is not a membership change.
        assert!(!set.apply_sdk_message(&task_started("task-1")));
    }

    #[test]
    fn background_tasks_changed_replaces_the_set() {
        let mut set = BackgroundTaskSet::default();
        set.apply_sdk_message(&task_started("task-1"));
        set.apply_sdk_message(&task_started("task-2"));

        // The snapshot is authoritative: task-1 vanished without a terminal
        // bookend and task-3 appears without a task_started.
        let snapshot = serde_json::json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "tasks": [
                { "task_id": "task-2", "task_type": "local_bash", "description": "a" },
                { "task_id": "task-3", "task_type": "local_bash", "description": "b" },
            ],
        });
        assert!(set.apply_sdk_message(&snapshot));
        assert_eq!(set.sorted_ids(), ["task-2", "task-3"]);

        // An identical snapshot is not a membership change.
        assert!(!set.apply_sdk_message(&snapshot));

        // An empty snapshot drains the set.
        assert!(set.apply_sdk_message(&serde_json::json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "tasks": [],
        })));
        assert!(set.sorted_ids().is_empty());
    }

    #[test]
    fn terminal_task_updated_removes_but_running_does_not() {
        let task_updated = |task_id: &str, status: &str| {
            serde_json::json!({
                "type": "system",
                "subtype": "task_updated",
                "task_id": task_id,
                "patch": { "status": status },
            })
        };
        let mut set = BackgroundTaskSet::default();
        for id in ["task-1", "task-2", "task-3", "task-4", "task-5", "task-6"] {
            set.apply_sdk_message(&task_started(id));
        }

        // Non-terminal patches keep the task live. `pending` and `paused` are
        // the other two states upstream's mapping treats as non-terminal.
        for status in ["running", "pending", "paused"] {
            assert!(!set.apply_sdk_message(&task_updated("task-1", status)));
        }
        assert_eq!(set.sorted_ids().len(), 6);

        // The terminal set matches upstream's `taskState` mapping, which folds
        // `killed`, `cancelled` and `stopped` together: a task the agent
        // reports as cancelled or stopped is dead and must not keep the hold
        // open waiting for a reconciling snapshot.
        assert!(set.apply_sdk_message(&task_updated("task-1", "completed")));
        assert!(set.apply_sdk_message(&task_updated("task-2", "failed")));
        assert!(set.apply_sdk_message(&task_updated("task-3", "killed")));
        assert!(set.apply_sdk_message(&task_updated("task-4", "cancelled")));
        assert!(set.apply_sdk_message(&task_updated("task-5", "stopped")));
        assert_eq!(set.sorted_ids(), ["task-6"]);

        // A status this client doesn't know keeps the task live — pessimistic,
        // like the typed set's `Unknown`: the cap bounds a stale entry, while
        // dropping a live task loses its continuation.
        assert!(!set.apply_sdk_message(&task_updated("task-6", "reticulating")));
        assert_eq!(set.sorted_ids(), ["task-6"]);

        // Terminal update for an unknown task is a no-op.
        assert!(!set.apply_sdk_message(&task_updated("task-9", "completed")));
    }

    #[test]
    fn task_notification_removes_the_settled_task() {
        let mut set = BackgroundTaskSet::default();
        set.apply_sdk_message(&task_started("task-1"));

        assert!(set.apply_sdk_message(&serde_json::json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": "task-1",
            "status": "completed",
            "summary": "done",
        })));
        assert!(set.sorted_ids().is_empty());
    }

    #[test]
    fn background_task_set_ignores_unrelated_frames() {
        let mut set = BackgroundTaskSet::default();
        set.apply_sdk_message(&task_started("task-1"));

        // Non-system frames never touch the set, even with a task-ish shape.
        assert!(!set.apply_sdk_message(&serde_json::json!({
            "type": "assistant",
            "subtype": "task_notification",
            "task_id": "task-1",
        })));
        // Unknown system subtypes are ignored.
        assert!(!set.apply_sdk_message(&serde_json::json!({
            "type": "system",
            "subtype": "task_progress",
            "task_id": "task-1",
        })));
        // A task_started missing its task_id is ignored.
        assert!(!set.apply_sdk_message(&serde_json::json!({
            "type": "system",
            "subtype": "task_started",
        })));
        assert_eq!(set.sorted_ids(), ["task-1"]);
    }

    #[test]
    fn session_new_meta_requests_background_task_frames() {
        let meta = background_task_tracking_meta(TaskTrackingMode::Raw);

        let filters = meta["claudeCode"]["emitRawSDKMessages"]
            .as_array()
            .expect("emitRawSDKMessages should be a filter array");
        let (system_filters, other_filters): (Vec<_>, Vec<_>) = filters
            .iter()
            .partition(|filter| filter["type"] == "system");
        let subtypes: Vec<&str> = system_filters
            .iter()
            .map(|filter| {
                filter["subtype"]
                    .as_str()
                    .expect("subtype should be a string")
            })
            .collect();

        let expected: Vec<&str> = BACKGROUND_TASK_SUBTYPES
            .iter()
            .copied()
            // The probe subtype rides along so the raw-SDK stream proves
            // itself even on a turn that starts no background tasks, and the
            // session-state subtype feeds the holding wait's idle latch.
            .chain([AVAILABILITY_PROBE_SUBTYPE, SESSION_STATE_SUBTYPE])
            .collect();
        assert_eq!(subtypes, expected);

        // Plus the origin-matched assistant filter that names the autonomous
        // cycle a continuation record belongs to, plus response boundaries.
        assert_eq!(other_filters.len(), 2);
        assert_eq!(other_filters[1]["type"], "result");
        assert_eq!(other_filters[0]["type"], "assistant");
        assert_eq!(other_filters[0]["origin"], TASK_NOTIFICATION_ORIGIN);
    }

    #[test]
    fn typed_mode_meta_drops_task_frames_but_keeps_the_idle_latch() {
        let meta = background_task_tracking_meta(TaskTrackingMode::Typed);

        let filters = meta["claudeCode"]["emitRawSDKMessages"]
            .as_array()
            .expect("emitRawSDKMessages should be a filter array");

        // The typed lifecycle replaces the task_* subtypes and the init
        // availability probe; only the idle-latch frame and the continuation
        // origin filter remain requested, alongside response results.
        assert_eq!(filters.len(), 3);
        assert_eq!(filters[2]["type"], "result");
        assert_eq!(filters[0]["type"], "system");
        assert_eq!(filters[0]["subtype"], SESSION_STATE_SUBTYPE);
        assert_eq!(filters[1]["type"], "assistant");
        assert_eq!(filters[1]["origin"], TASK_NOTIFICATION_ORIGIN);
    }

    #[test]
    fn the_advertisement_and_the_mirror_check_agree() {
        let meta = air_client_capabilities_meta();
        assert_eq!(
            serde_json::to_value(&meta).expect("meta should serialize"),
            serde_json::json!({
                "jetbrains": { "air": { "version": 1, "capabilities": ["asyncTasks"] } }
            })
        );
        // Reciprocity: an agent that mirrors the advertisement verbatim must
        // read typed, or the two sides could never negotiate.
        assert_eq!(
            task_tracking_mode_from_initialize(Some(&meta)),
            TaskTrackingMode::Typed
        );
    }

    #[test]
    fn mirror_detection_requires_version_and_capability_membership() {
        let mode = |meta: serde_json::Value| {
            let serde_json::Value::Object(meta) = meta else {
                panic!("test meta must be an object");
            };
            task_tracking_mode_from_initialize(Some(&meta))
        };

        // A mirroring bridge lists everything it accepted — sibling
        // capabilities and a newer version both still count.
        assert_eq!(
            mode(serde_json::json!({
                "jetbrains": { "air": { "version": 1, "capabilities": ["asyncTasks", "steering"] } }
            })),
            TaskTrackingMode::Typed
        );
        assert_eq!(
            mode(serde_json::json!({
                "jetbrains": { "air": { "version": 2, "capabilities": ["asyncTasks"] } }
            })),
            TaskTrackingMode::Typed
        );

        // No mirror is simply an agent without the extension: bridge 0.70.0
        // and older returns `_meta` without the namespace (or none at all),
        // and any malformed or insufficient mirror reads the same.
        assert_eq!(
            task_tracking_mode_from_initialize(None),
            TaskTrackingMode::Raw
        );
        for (label, meta) in [
            (
                "no jetbrains namespace",
                serde_json::json!({ "claudeCode": { "version": "0.70.0" } }),
            ),
            (
                "missing version",
                serde_json::json!({ "jetbrains": { "air": { "capabilities": ["asyncTasks"] } } }),
            ),
            (
                "version below 1",
                serde_json::json!({
                    "jetbrains": { "air": { "version": 0, "capabilities": ["asyncTasks"] } }
                }),
            ),
            (
                "non-integer version",
                serde_json::json!({
                    "jetbrains": { "air": { "version": "1", "capabilities": ["asyncTasks"] } }
                }),
            ),
            (
                "asyncTasks not mirrored",
                serde_json::json!({
                    "jetbrains": { "air": { "version": 1, "capabilities": ["nativeSubagentSessions"] } }
                }),
            ),
        ] {
            assert_eq!(mode(meta), TaskTrackingMode::Raw, "case: {label}");
        }
    }

    #[test]
    fn incoming_session_update_parses_standard_and_all_three_async_task_kinds() {
        let parse = |params: serde_json::Value| {
            IncomingSessionUpdate::parse_message("session/update", &params)
        };
        let async_params = |update: serde_json::Value| serde_json::json!({ "sessionId": "sess-1", "update": update });

        // The plain typed enum still takes the standard arm.
        let standard = parse(serde_json::json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "hi" },
            },
        }))
        .expect("standard update should parse");
        assert!(matches!(
            standard,
            IncomingSessionUpdate::Standard(SessionNotification {
                update: SessionUpdate::AgentMessageChunk(_),
                ..
            })
        ));

        // `async_task_spawned` as the bridge publishes it, extension-only
        // fields included.
        let spawned = parse(async_params(serde_json::json!({
            "sessionUpdate": "async_task_spawned",
            "asyncTaskId": "task-1",
            "name": "Investigate flaky test",
            "taskType": "local_agent",
            "description": "Bisecting the failure",
            "showInTranscript": false,
            "canStop": true,
            "outputFilePath": "/tmp/task-1.md",
            "toolCallId": "call-9",
        })))
        .expect("async_task_spawned should parse");
        match spawned {
            IncomingSessionUpdate::AsyncTask(notification) => {
                assert_eq!(notification.session_id, "sess-1");
                assert_eq!(
                    notification.update,
                    AsyncTaskUpdate::Spawned {
                        task_id: "task-1".into(),
                        name: Some("Investigate flaky test".into()),
                        description: Some("Bisecting the failure".into()),
                        output_file_path: Some("/tmp/task-1.md".into()),
                        tool_call_id: Some("call-9".into()),
                    }
                );
            }
            other => panic!("expected the async-task arm, got {other:?}"),
        }

        // `async_task_progress` is a presence signal; extra summary fields
        // are tolerated and ignored.
        let progress = parse(async_params(serde_json::json!({
            "sessionUpdate": "async_task_progress",
            "asyncTaskId": "task-1",
            "recentActivity": "compiling",
        })))
        .expect("async_task_progress should parse");
        assert!(matches!(
            progress,
            IncomingSessionUpdate::AsyncTask(AsyncTaskNotification {
                update: AsyncTaskUpdate::Progress { .. },
                ..
            })
        ));

        // `async_task_state_update` across the whole published lifecycle —
        // `paused` and `stopped` are states the raw path never surfaced.
        for (wire, state) in [
            ("running", AsyncTaskState::Running),
            ("paused", AsyncTaskState::Paused),
            ("completed", AsyncTaskState::Completed),
            ("failed", AsyncTaskState::Failed),
            ("stopped", AsyncTaskState::Stopped),
        ] {
            let update = parse(async_params(serde_json::json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "task-1",
                "state": wire,
            })))
            .unwrap_or_else(|e| panic!("state {wire:?} should parse: {e:?}"));
            match update {
                IncomingSessionUpdate::AsyncTask(notification) => assert_eq!(
                    notification.update,
                    AsyncTaskUpdate::StateUpdate {
                        task_id: "task-1".into(),
                        state,
                    }
                ),
                other => panic!("expected the async-task arm for {wire:?}, got {other:?}"),
            }
        }

        // Only `session/update` matches this wrapper at all.
        assert!(IncomingSessionUpdate::parse_message(
            "session/request_permission",
            &async_params(serde_json::json!({
                "sessionUpdate": "async_task_progress",
                "asyncTaskId": "task-1",
            })),
        )
        .is_err());
        // An unknown discriminator keeps the typed parse's error: the
        // dispatch layer hard-errors rather than silently dropping it — the
        // same loud failure an unadvertised extension update gets today.
        assert!(parse(async_params(serde_json::json!({
            "sessionUpdate": "subagent_spawned",
            "subagentSessionId": "child-1",
        })))
        .is_err());
        // As does an async_task_* update missing its required fields.
        assert!(parse(async_params(serde_json::json!({
            "sessionUpdate": "async_task_spawned",
            "name": "no id",
        })))
        .is_err());
        assert!(parse(async_params(serde_json::json!({
            "sessionUpdate": "async_task_state_update",
            "asyncTaskId": "task-1",
        })))
        .is_err());
    }

    #[test]
    fn async_task_states_parse_and_classify_liveness() {
        for (wire, state) in [
            ("running", AsyncTaskState::Running),
            ("paused", AsyncTaskState::Paused),
            ("completed", AsyncTaskState::Completed),
            ("failed", AsyncTaskState::Failed),
            ("stopped", AsyncTaskState::Stopped),
            ("hibernating", AsyncTaskState::Unknown),
        ] {
            assert_eq!(AsyncTaskState::parse(wire), state, "state: {wire:?}");
        }
        // `paused` parks the task without ending it, and an unknown state
        // folds to live — pessimistic, bounded by the cap.
        for live in [
            AsyncTaskState::Running,
            AsyncTaskState::Paused,
            AsyncTaskState::Unknown,
        ] {
            assert!(live.is_live(), "{live:?} should hold the wait open");
        }
        for terminal in [
            AsyncTaskState::Completed,
            AsyncTaskState::Failed,
            AsyncTaskState::Stopped,
        ] {
            assert!(!terminal.is_live(), "{terminal:?} should release the wait");
        }
    }

    #[test]
    fn typed_task_set_tracks_live_membership() {
        let spawned = |id: &str| AsyncTaskUpdate::Spawned {
            task_id: id.to_string(),
            name: None,
            description: None,
            output_file_path: None,
            tool_call_id: None,
        };
        let moved = |id: &str, state: AsyncTaskState| AsyncTaskUpdate::StateUpdate {
            task_id: id.to_string(),
            state,
        };
        let mut set = TypedAsyncTaskSet::default();

        assert!(set.apply(&spawned("task-1")));
        assert!(
            !set.apply(&spawned("task-1")),
            "a duplicate spawn is not a membership change"
        );
        // Progress is presence, deliberately not a lifecycle edge.
        assert!(!set.apply(&AsyncTaskUpdate::Progress {
            task_id: "task-1".to_string(),
        }));
        assert_eq!(set.live_ids(), ["task-1"]);

        // Pausing parks the task but keeps it live: a move between two live
        // states is not a membership change.
        assert!(!set.apply(&moved("task-1", AsyncTaskState::Paused)));
        assert_eq!(set.live_ids(), ["task-1"]);

        // A state update is authoritative even when the spawn was never seen.
        assert!(set.apply(&moved("task-2", AsyncTaskState::Running)));
        assert_eq!(set.live_ids(), ["task-1", "task-2"]);

        // An unknown state keeps the task live rather than draining early.
        assert!(!set.apply(&moved("task-2", AsyncTaskState::Unknown)));
        assert_eq!(set.live_ids(), ["task-1", "task-2"]);

        // Every terminal kind drains, `stopped` and `failed` included.
        assert!(set.apply(&moved("task-1", AsyncTaskState::Completed)));
        assert!(set.apply(&moved("task-2", AsyncTaskState::Stopped)));
        assert!(set.apply(&spawned("task-3")));
        assert!(set.apply(&moved("task-3", AsyncTaskState::Failed)));
        assert!(set.live_ids().is_empty());
    }

    #[test]
    fn typed_task_set_ignores_a_spawn_for_a_terminal_id() {
        let spawned = |id: &str| AsyncTaskUpdate::Spawned {
            task_id: id.to_string(),
            name: None,
            description: None,
            output_file_path: None,
            tool_call_id: None,
        };
        let moved = |id: &str, state: AsyncTaskState| AsyncTaskUpdate::StateUpdate {
            task_id: id.to_string(),
            state,
        };
        let mut set = TypedAsyncTaskSet::default();

        assert!(set.apply(&spawned("task-1")));
        assert!(set.apply(&moved("task-1", AsyncTaskState::Completed)));

        // A replayed announcement of the finished task must not resurrect
        // it: its terminal state was already published, no further edge is
        // guaranteed, and a resurrected entry would hold to the cap.
        assert!(!set.apply(&spawned("task-1")));
        assert!(set.live_ids().is_empty());
        assert_eq!(
            set.tasks.get("task-1").map(|task| task.state),
            Some(AsyncTaskState::Completed),
            "the terminal state stands"
        );

        // Every terminal kind is guarded, and a paused (live) task is not:
        // re-announcing it keeps it live rather than dropping it.
        assert!(set.apply(&spawned("task-2")));
        assert!(set.apply(&moved("task-2", AsyncTaskState::Stopped)));
        assert!(!set.apply(&spawned("task-2")));
        assert!(set.apply(&spawned("task-3")));
        assert!(!set.apply(&moved("task-3", AsyncTaskState::Paused)));
        assert!(!set.apply(&spawned("task-3")), "still live, not a change");
        assert_eq!(set.live_ids(), ["task-3"]);

        // A fresh id is a brand-new task as usual.
        assert!(set.apply(&spawned("task-4")));
        assert_eq!(set.live_ids(), ["task-3", "task-4"]);
    }

    #[test]
    fn typed_task_set_snapshots_live_tasks_with_their_metadata() {
        let mut set = TypedAsyncTaskSet::default();
        assert!(set.apply(&AsyncTaskUpdate::Spawned {
            task_id: "task-b".to_string(),
            name: Some("Run the tests".to_string()),
            description: Some("cargo test in the background".to_string()),
            output_file_path: Some("/tmp/tests.log".to_string()),
            tool_call_id: None,
        }));
        // A task known only from a lifecycle edge has no metadata to present.
        assert!(set.apply(&AsyncTaskUpdate::StateUpdate {
            task_id: "task-a".to_string(),
            state: AsyncTaskState::Running,
        }));

        // Sorted by id, so repeated snapshots of one set compare (and render)
        // identically.
        assert_eq!(
            set.live_snapshot(),
            [
                BackgroundHoldTask {
                    id: "task-a".to_string(),
                    name: None,
                    description: None,
                    output_file_path: None,
                },
                BackgroundHoldTask {
                    id: "task-b".to_string(),
                    name: Some("Run the tests".to_string()),
                    description: Some("cargo test in the background".to_string()),
                    output_file_path: Some("/tmp/tests.log".to_string()),
                },
            ]
        );
        assert_eq!(set.task_name("task-b").as_deref(), Some("Run the tests"));
        assert_eq!(set.task_name("task-a"), None);

        // A move between live states keeps the spawn's metadata; a terminal
        // one leaves the snapshot but keeps its name for the wake label.
        assert!(!set.apply(&AsyncTaskUpdate::StateUpdate {
            task_id: "task-b".to_string(),
            state: AsyncTaskState::Paused,
        }));
        assert_eq!(
            set.live_snapshot()[1].name.as_deref(),
            Some("Run the tests")
        );
        assert!(set.apply(&AsyncTaskUpdate::StateUpdate {
            task_id: "task-b".to_string(),
            state: AsyncTaskState::Completed,
        }));
        assert_eq!(set.live_snapshot().len(), 1);
        assert_eq!(set.task_name("task-b").as_deref(), Some("Run the tests"));
    }

    #[test]
    fn async_task_stop_frames_match_the_extension_contract() {
        let message = async_task_stop_message("acp-sess", "task-1").expect("message should build");
        assert_eq!(message.method(), ASYNC_TASK_STOP_METHOD);
        assert_eq!(
            message.params(),
            &serde_json::json!({ "sessionId": "acp-sess", "asyncTaskId": "task-1" })
        );

        // The agent's answer is its own `{stopped}` verdict...
        assert_eq!(
            async_task_stop_outcome(Ok(serde_json::json!({ "stopped": true }))),
            Ok(true)
        );
        // ...`false` for a task it did not stop (unknown id, already
        // terminal), and a malformed response reads the same way.
        assert_eq!(
            async_task_stop_outcome(Ok(serde_json::json!({ "stopped": false }))),
            Ok(false)
        );
        assert_eq!(
            async_task_stop_outcome(Ok(serde_json::json!({}))),
            Ok(false)
        );
        // An agent without the extension refuses the method rather than
        // staying silent, and that refusal must reach the caller as an error.
        let refused =
            async_task_stop_outcome(Err(agent_client_protocol::Error::method_not_found()))
                .expect_err("an agent error must surface");
        assert!(refused.contains("stop request failed"), "got: {refused}");
    }

    #[test]
    fn labeled_origin_extends_only_the_task_notification_kind() {
        assert_eq!(
            labeled_background_continuation_origin(
                Some(TASK_NOTIFICATION_ORIGIN),
                Some("Run the tests"),
            ),
            "background-continuation:task-notification:Run the tests"
        );
        // Without a name (raw mode, or a task that never announced one) the
        // kind-only tag stands.
        assert_eq!(
            labeled_background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN), None),
            background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN))
        );
        // No other cycle kind is woken by a settled task, so no other kind
        // gets the label.
        assert_eq!(
            labeled_background_continuation_origin(Some("peer"), Some("Run the tests")),
            "background-continuation:peer"
        );
        assert_eq!(
            labeled_background_continuation_origin(None, Some("Run the tests")),
            BACKGROUND_CONTINUATION_ORIGIN
        );
    }

    #[test]
    fn a_colon_in_a_task_name_survives_into_the_tag_so_the_split_must_be_limited() {
        // A background shell's name is its command, so colons in the label are
        // ordinary, not pathological — the tag is three segments, not a
        // colon-free field list.
        let origin = labeled_background_continuation_origin(
            Some(TASK_NOTIFICATION_ORIGIN),
            Some("sleep 5; echo a:b"),
        );
        assert_eq!(
            origin,
            "background-continuation:task-notification:sleep 5; echo a:b"
        );
        // The advice consumers are given — prefix-match — is unaffected.
        assert!(origin.starts_with(BACKGROUND_CONTINUATION_ORIGIN));
        // A limited split recovers the name whole; an unlimited one shreds it.
        let mut parts = origin.splitn(3, ':');
        assert_eq!(parts.next(), Some(BACKGROUND_CONTINUATION_ORIGIN));
        assert_eq!(parts.next(), Some(TASK_NOTIFICATION_ORIGIN));
        assert_eq!(parts.next(), Some("sleep 5; echo a:b"));
        assert_eq!(origin.split(':').count(), 4);
    }

    #[test]
    fn a_background_shells_command_name_is_bounded_before_it_is_persisted() {
        // A background shell's task name is the command itself: the bridge
        // falls back to the spawn description, which is `input.command`. The
        // origin is persisted as an attribution value, so a multi-line script
        // must not land in it verbatim.
        let command = "sleep 20 && echo done\n  > marker.txt\t&& \\\n  echo 'and a tail long \
                       enough to be clipped by the bound'";
        let origin =
            labeled_background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN), Some(command));

        assert!(!origin.contains('\n'), "got: {origin}");
        assert!(!origin.contains('\t'), "got: {origin}");
        assert!(
            origin.ends_with('…'),
            "a clipped label reads as clipped: {origin}"
        );
        // Consumers prefix-match, so the bound must not disturb the prefix.
        assert!(origin.starts_with(&format!(
            "{BACKGROUND_CONTINUATION_ORIGIN}:{TASK_NOTIFICATION_ORIGIN}:"
        )));
        assert!(
            origin.chars().count()
                <= BACKGROUND_CONTINUATION_ORIGIN.chars().count()
                    + TASK_NOTIFICATION_ORIGIN.chars().count()
                    + ORIGIN_TASK_NAME_MAX_CHARS
                    + "::…".chars().count()
        );
    }

    #[test]
    fn a_task_name_is_collapsed_and_clipped_but_a_short_one_is_untouched() {
        assert_eq!(
            origin_task_name_label("Run the tests"),
            Some("Run the tests".to_string())
        );
        // Newlines, tabs and runs of spaces all collapse to single spaces.
        assert_eq!(
            origin_task_name_label("  Run\n\tthe   tests  "),
            Some("Run the tests".to_string())
        );
        // Exactly at the bound is not clipped; one char past it is.
        let at_bound = "x".repeat(ORIGIN_TASK_NAME_MAX_CHARS);
        assert_eq!(origin_task_name_label(&at_bound), Some(at_bound.clone()));
        assert_eq!(
            origin_task_name_label(&format!("{at_bound}y")),
            Some(format!("{at_bound}…"))
        );
        // Multi-byte names are clipped on a char boundary, not a byte one.
        let multibyte = "é".repeat(ORIGIN_TASK_NAME_MAX_CHARS + 10);
        let clipped = origin_task_name_label(&multibyte).expect("a non-blank name labels");
        assert_eq!(clipped.chars().count(), ORIGIN_TASK_NAME_MAX_CHARS + 1);
        // A name that is only whitespace labels nothing, so the tag stays at
        // its unlabeled form rather than ending in a bare separator.
        assert_eq!(origin_task_name_label("   \n\t "), None);
        assert_eq!(origin_task_name_label(""), None);
        assert_eq!(
            labeled_background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN), Some("  \n ")),
            background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN))
        );
    }

    #[test]
    fn sdk_message_origin_kind_reads_the_frames_own_origin_first() {
        // An autonomous cycle's frame names its own origin.
        assert_eq!(
            sdk_message_origin_kind(&serde_json::json!({
                "type": "assistant",
                "origin": { "kind": TASK_NOTIFICATION_ORIGIN },
            })),
            Some(TASK_NOTIFICATION_ORIGIN.to_string())
        );
        // A non-task origin is carried through verbatim, not normalized.
        assert_eq!(
            sdk_message_origin_kind(&serde_json::json!({
                "type": "assistant",
                "origin": { "kind": "peer" },
            })),
            Some("peer".to_string())
        );
        // A settled background task carries no origin, but it is exactly what
        // wakes a task-notification cycle.
        assert_eq!(
            sdk_message_origin_kind(&serde_json::json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": "task-1",
            })),
            Some(TASK_NOTIFICATION_ORIGIN.to_string())
        );
        // Everything else says nothing about attribution.
        for frame in [
            serde_json::json!({ "type": "system", "subtype": "init" }),
            serde_json::json!({ "type": "system", "subtype": "task_started", "task_id": "t" }),
            serde_json::json!({ "type": "assistant" }),
        ] {
            assert_eq!(sdk_message_origin_kind(&frame), None, "frame: {frame}");
        }
    }

    #[tokio::test]
    async fn ext_notification_maintains_background_task_set() {
        let handler = AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        )
        .named("sess-1");

        let sdk_message = |message: serde_json::Value| {
            let params = serde_json::value::to_raw_value(&serde_json::json!({
                "sessionId": "sess-1",
                "message": message,
            }))
            .expect("params should serialize");
            ExtNotification::new(CLAUDE_SDK_MESSAGE_METHOD, params.into())
        };

        handler
            .ext_notification(sdk_message(task_started("task-1")))
            .await
            .expect("sdkMessage frame should be accepted");
        assert_eq!(
            handler.background_tasks.lock().await.sorted_ids(),
            ["task-1"]
        );

        // Frames for other extension methods are ignored, not errors.
        let unrelated = serde_json::value::to_raw_value(&serde_json::json!({}))
            .expect("params should serialize");
        handler
            .ext_notification(ExtNotification::new("claude/other", unrelated.into()))
            .await
            .expect("unknown ext methods should be dropped without error");
        assert_eq!(
            handler.background_tasks.lock().await.sorted_ids(),
            ["task-1"]
        );

        // Malformed params (no message field) are dropped without error.
        let no_message = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-1",
        }))
        .expect("params should serialize");
        handler
            .ext_notification(ExtNotification::new(
                CLAUDE_SDK_MESSAGE_METHOD,
                no_message.into(),
            ))
            .await
            .expect("malformed params should be dropped without error");
        assert_eq!(
            handler.background_tasks.lock().await.sorted_ids(),
            ["task-1"]
        );
    }

    #[tokio::test]
    async fn ext_notification_publishes_background_activity() {
        let handler = AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        )
        .named("sess-1");
        let mut activity_rx = handler.subscribe_background_activity();
        assert_eq!(
            *activity_rx.borrow_and_update(),
            BackgroundActivity::default()
        );

        let sdk_message = |message: serde_json::Value| {
            let params = serde_json::value::to_raw_value(&serde_json::json!({
                "sessionId": "sess-1",
                "message": message,
            }))
            .expect("params should serialize");
            ExtNotification::new(CLAUDE_SDK_MESSAGE_METHOD, params.into())
        };

        // An `init` frame carries no task at all, but it proves the raw-SDK
        // stream is live — the fallback rule's availability probe.
        handler
            .ext_notification(sdk_message(serde_json::json!({
                "type": "system",
                "subtype": "init",
            })))
            .await
            .expect("init frame should be accepted");
        let after_init = activity_rx.borrow_and_update().clone();
        assert!(after_init.sdk_frames_seen);
        assert_eq!(after_init.live_tasks, 0);
        assert!(
            !after_init.ever_started_task,
            "the probe mentions no task, so the taskless fast path stays available"
        );

        handler
            .ext_notification(sdk_message(task_started("task-1")))
            .await
            .expect("task_started frame should be accepted");
        let after_start = activity_rx.borrow_and_update().clone();
        assert_eq!(after_start.live_tasks, 1);
        assert!(after_start.ever_started_task);
        assert!(
            after_start.activity_seq > after_init.activity_seq,
            "every frame must bump the sequence so the debounce clock resets"
        );

        // Draining the set does not forget that a task existed: the drained
        // connection keeps the full debounce.
        handler
            .ext_notification(sdk_message(serde_json::json!({
                "type": "system",
                "subtype": "background_tasks_changed",
                "tasks": [],
            })))
            .await
            .expect("drain frame should be accepted");
        let after_drain = activity_rx.borrow_and_update().clone();
        assert_eq!(after_drain.live_tasks, 0);
        assert!(after_drain.ever_started_task);
        assert_eq!(
            after_drain.session_state, None,
            "no session_state_changed frame has arrived yet"
        );

        // The idle latch tracks the last session_state_changed frame, and
        // frames that carry no state leave it where it was.
        handler
            .ext_notification(sdk_message(serde_json::json!({
                "type": "system",
                "subtype": "session_state_changed",
                "state": "running",
            })))
            .await
            .expect("state frame should be accepted");
        assert_eq!(
            activity_rx.borrow_and_update().session_state,
            Some(SdkSessionState::Busy)
        );
        handler
            .ext_notification(sdk_message(serde_json::json!({
                "type": "system",
                "subtype": "init",
            })))
            .await
            .expect("init frame should be accepted");
        assert_eq!(
            activity_rx.borrow_and_update().session_state,
            Some(SdkSessionState::Busy),
            "a state-less frame must not clear the latch"
        );
        handler
            .ext_notification(sdk_message(serde_json::json!({
                "type": "system",
                "subtype": "session_state_changed",
                "state": "idle",
            })))
            .await
            .expect("state frame should be accepted");
        assert_eq!(
            activity_rx.borrow_and_update().session_state,
            Some(SdkSessionState::Idle)
        );
    }

    #[test]
    fn the_task_tracking_mode_cell_defaults_to_raw_until_negotiated() {
        let handler = AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        )
        .named("sess-1");
        // Raw until initialize resolves — and initialize precedes session/new,
        // so no session/update is ever dispatched against the default.
        assert_eq!(handler.task_tracking_mode(), TaskTrackingMode::Raw);
        handler.set_task_tracking_mode(TaskTrackingMode::Typed);
        assert_eq!(handler.task_tracking_mode(), TaskTrackingMode::Typed);
    }

    /// Feed the handler one typed async-task update through the real parse
    /// path — the same [`IncomingSessionUpdate`] wrapper the connection's
    /// dispatch uses.
    async fn feed_async_task_update(handler: &AcpNotificationHandler, update: serde_json::Value) {
        let params = serde_json::json!({ "sessionId": "sess-1", "update": update });
        match IncomingSessionUpdate::parse_message("session/update", &params)
            .expect("async task update should parse")
        {
            IncomingSessionUpdate::AsyncTask(notification) => handler
                .async_task_update(notification)
                .await
                .expect("async task update should be accepted"),
            IncomingSessionUpdate::Standard(other) => {
                panic!("expected the async-task arm, got {other:?}")
            }
        }
    }

    #[tokio::test]
    async fn typed_updates_publish_the_mode_selected_task_count() {
        let handler = AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        )
        .named("sess-1");
        handler.set_task_tracking_mode(TaskTrackingMode::Typed);
        let mut activity_rx = handler.subscribe_background_activity();

        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "task-1",
                "taskType": "local_agent",
                "showInTranscript": false,
                "canStop": true,
            }),
        )
        .await;
        let after_spawn = activity_rx.borrow_and_update().clone();
        assert_eq!(after_spawn.live_tasks, 1);
        assert!(after_spawn.ever_started_task);
        assert!(
            !after_spawn.sdk_frames_seen,
            "typed updates are not raw-stream proof — typed quiescence never consults it"
        );

        // The raw stream still feeds the idle latch in typed mode, but its
        // own (empty) task set must not clobber the typed count.
        let params = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-1",
            "message": {
                "type": "system",
                "subtype": "session_state_changed",
                "state": "idle",
            },
        }))
        .expect("params should serialize");
        handler
            .ext_notification(ExtNotification::new(
                CLAUDE_SDK_MESSAGE_METHOD,
                params.into(),
            ))
            .await
            .expect("state frame should be accepted");
        let after_raw = activity_rx.borrow_and_update().clone();
        assert_eq!(
            after_raw.live_tasks, 1,
            "a raw frame must not clobber the typed count"
        );
        assert_eq!(after_raw.session_state, Some(SdkSessionState::Idle));

        // The terminal edge drains the published count.
        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "task-1",
                "state": "completed",
            }),
        )
        .await;
        let after_done = activity_rx.borrow_and_update().clone();
        assert_eq!(after_done.live_tasks, 0);
        assert!(after_done.ever_started_task);
        assert!(
            after_done.activity_seq > after_spawn.activity_seq,
            "every typed update must bump the sequence so the debounce clock resets"
        );
    }

    #[tokio::test]
    async fn typed_updates_publish_named_rows_and_raw_mode_keeps_the_bare_count() {
        let handler = AcpNotificationHandler::new(
            Arc::new(BasicMessageWriter::new()),
            false,
            vec![],
            CancellationToken::new(),
        )
        .named("sess-1");
        handler.set_task_tracking_mode(TaskTrackingMode::Typed);
        let mut activity_rx = handler.subscribe_background_activity();

        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "task-1",
                "name": "Run the tests",
                "description": "cargo test in the background",
                "outputFilePath": "/tmp/tests.log",
            }),
        )
        .await;
        assert_eq!(
            activity_rx.borrow_and_update().tasks,
            [BackgroundHoldTask {
                id: "task-1".to_string(),
                name: Some("Run the tests".to_string()),
                description: Some("cargo test in the background".to_string()),
                output_file_path: Some("/tmp/tests.log".to_string()),
            }]
        );

        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "task-1",
                "state": "stopped",
            }),
        )
        .await;
        assert!(activity_rx.borrow_and_update().tasks.is_empty());

        // Raw mode only ever knows opaque task ids: the count is published,
        // the named rows stay empty.
        let raw = hold_test_handler();
        let mut raw_activity_rx = raw.subscribe_background_activity();
        feed_sdk_frame(&raw, task_started("task-1")).await;
        let activity = raw_activity_rx.borrow_and_update().clone();
        assert_eq!(activity.live_tasks, 1);
        assert!(activity.tasks.is_empty());
    }

    #[test]
    fn a_task_notification_alone_counts_as_task_history() {
        // A `task_notification` whose start frame was missed leaves the set
        // empty but still proves a task existed — the taskless fast path must
        // not fire on the very cycle a settled task is about to wake.
        assert!(sdk_message_mentions_task(&serde_json::json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": "task-1",
        })));
        // The probe and an empty authoritative snapshot mention no task.
        assert!(!sdk_message_mentions_task(&serde_json::json!({
            "type": "system",
            "subtype": "init",
        })));
        assert!(!sdk_message_mentions_task(&serde_json::json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "tasks": [],
        })));
        // Non-system frames say nothing about tasks, whatever their shape.
        assert!(!sdk_message_mentions_task(&serde_json::json!({
            "type": "assistant",
            "subtype": "task_notification",
            "task_id": "task-1",
        })));
    }

    #[test]
    fn terminal_task_frames_count_as_settles_for_the_hold_floor() {
        assert!(sdk_message_settles_task(&serde_json::json!({
            "type": "system",
            "subtype": "task_notification",
            "task_id": "task-1",
        })));
        assert!(sdk_message_settles_task(&serde_json::json!({
            "type": "system",
            "subtype": "task_updated",
            "task_id": "task-1",
            "patch": { "status": "completed" },
        })));

        assert!(!sdk_message_settles_task(&serde_json::json!({
            "type": "system",
            "subtype": "task_updated",
            "task_id": "task-1",
            "patch": { "status": "running" },
        })));
        assert!(!sdk_message_settles_task(&serde_json::json!({
            "type": "assistant",
            "subtype": "task_notification",
            "task_id": "task-1",
        })));
    }

    fn test_hold_config() -> BackgroundHoldConfig {
        BackgroundHoldConfig {
            hold_cap: Duration::from_secs(600),
            // Six per-task caps: far enough out not to interfere with the
            // per-task arithmetic, close enough to reach in a test.
            hold_ceiling: Duration::from_secs(3600),
            debounce: Duration::from_secs(10),
            taskless_debounce: Duration::from_secs(1),
            idle_latch_staleness: Duration::from_secs(120),
            out_of_turn_permissions: OutOfTurnPermissionPolicy::Prompt,
        }
    }

    /// An activity snapshot with `live_tasks` anonymous tasks live, named
    /// `task-1..=task-n` so the count and the ids the timer core caps per
    /// task describe the same set.
    fn seen_with(live_tasks: usize) -> BackgroundActivity {
        seen_with_ids((1..=live_tasks).map(|n| format!("task-{n}")))
    }

    /// An activity snapshot with exactly these ids live.
    fn seen_with_ids(ids: impl IntoIterator<Item = impl Into<String>>) -> BackgroundActivity {
        let live_task_ids: BTreeSet<String> = ids.into_iter().map(Into::into).collect();
        BackgroundActivity {
            live_tasks: live_task_ids.len(),
            ever_started_task: !live_task_ids.is_empty(),
            live_task_ids,
            sdk_frames_seen: true,
            activity_seq: 1,
            ..BackgroundActivity::default()
        }
    }

    /// A connection whose task set drained: frames seen, a task was live at
    /// some point, none is now.
    fn drained() -> BackgroundActivity {
        BackgroundActivity {
            live_tasks: 0,
            sdk_frames_seen: true,
            ever_started_task: true,
            activity_seq: 1,
            ..BackgroundActivity::default()
        }
    }

    /// [`drained`], with the idle latch reading `state`.
    fn drained_in_state(state: SdkSessionState) -> BackgroundActivity {
        BackgroundActivity {
            session_state: Some(state),
            ..drained()
        }
    }

    #[test]
    fn hold_declares_quiescence_once_the_drained_set_survives_the_debounce() {
        let start = tokio::time::Instant::now();
        let state = HoldingState::new(test_hold_config(), TaskTrackingMode::Raw, start, &drained());

        // The empty set alone is not enough: the debounce must elapse too.
        assert_eq!(state.poll_settle(start), None);
        assert_eq!(state.poll_settle(start + Duration::from_secs(9)), None);
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(10)),
            Some(HoldSettle::Quiescent)
        );
        // Waking at the debounce is cheaper than polling: the next deadline is
        // the debounce, not the far-off cap.
        assert_eq!(state.next_deadline(), start + Duration::from_secs(10));
    }

    #[test]
    fn a_turn_that_never_started_a_task_confirms_with_the_short_debounce() {
        let start = tokio::time::Instant::now();
        // Frames proven (the init probe arrived), but nothing ever mentioned
        // a task: there is nothing to drain, so quiescence needs only the
        // short taskless confirmation instead of the full 10s debounce.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &seen_with(0),
        );

        assert_eq!(state.poll_settle(start), None);
        assert_eq!(state.next_deadline(), start + Duration::from_secs(1));
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(1)),
            Some(HoldSettle::Quiescent)
        );

        // The first task ends the fast path: the hold re-arms while the task
        // lives, and the eventual drain confirms with the full debounce.
        let task = start + Duration::from_millis(500);
        state.observe(task, &seen_with(1));
        assert_eq!(state.quiescence_deadline(), None);
        let drain = start + Duration::from_secs(2);
        state.observe(drain, &seen_with(0));
        assert_eq!(state.poll_settle(drain + Duration::from_secs(9)), None);
        assert_eq!(
            state.poll_settle(drain + Duration::from_secs(10)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn hold_waits_for_the_cap_while_a_task_is_live() {
        let start = tokio::time::Instant::now();
        let state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &seen_with(1),
        );

        assert_eq!(state.quiescence_deadline(), None);
        assert_eq!(state.next_deadline(), start + Duration::from_secs(600));
        assert_eq!(state.poll_settle(start + Duration::from_secs(300)), None);
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(600)),
            Some(HoldSettle::HeldUntilCap)
        );
    }

    #[test]
    fn a_task_spawned_late_in_the_hold_gets_its_own_cap() {
        let start = tokio::time::Instant::now();
        // The out-of-turn continuation chain: `A` runs from turn end, and one
        // second before its budget would have taken the whole session down,
        // the agent spawns `B`. A cap anchored at turn end would give `B` one
        // second of the thirty minutes the config promises every task.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &seen_with_ids(["A"]),
        );
        assert_eq!(state.next_deadline(), start + Duration::from_secs(600));

        let spawn = start + Duration::from_secs(599);
        state.observe(spawn, &seen_with_ids(["A", "B"]));
        assert_eq!(state.poll_settle(start + Duration::from_secs(600)), None);
        assert_eq!(state.next_deadline(), spawn + Duration::from_secs(600));
        assert_eq!(
            state.poll_settle(spawn + Duration::from_secs(600)),
            Some(HoldSettle::HeldUntilCap)
        );
    }

    #[test]
    fn a_settled_task_restamps_the_floor_so_its_wake_can_continue() {
        let start = tokio::time::Instant::now();
        // `B` is the task spawned late in an out-of-turn continuation chain.
        // Its own wait is honored by its per-task deadline; when it settles
        // after the hold-entry floor, the terminal edge wakes the model to
        // decide what comes next. That wake must not be cut off by the old
        // floor before it can spawn `C`.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &seen_with_ids(["A"]),
        );
        let spawn = start + Duration::from_secs(310);
        state.observe(spawn, &seen_with_ids(["B"]));
        assert_eq!(state.cap_deadline(), spawn + Duration::from_secs(600));

        let settle = start + Duration::from_secs(700);
        state.observe(settle, &drained_in_state(SdkSessionState::Busy));

        assert_eq!(state.cap_deadline(), settle + Duration::from_secs(600));
        assert_eq!(
            state.quiescence_deadline(),
            Some(settle + Duration::from_secs(120)),
            "the busy completion wake gets the idle-latch staleness window"
        );
        assert_eq!(
            state.poll_settle(settle),
            None,
            "settling after the original floor must not tear the hold down immediately"
        );
    }

    #[test]
    fn a_sibling_settle_restamps_the_floor_even_with_an_older_task_live() {
        let start = tokio::time::Instant::now();
        // `OLD` is past its own deadline, but `B` was real work spawned later
        // in the chain. When `B` settles, the wake it triggers needs time to
        // run even though an older task is still live.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &seen_with_ids(["OLD"]),
        );
        let spawn = start + Duration::from_secs(310);
        state.observe(spawn, &seen_with_ids(["OLD", "B"]));
        assert_eq!(state.cap_deadline(), spawn + Duration::from_secs(600));

        let settle = start + Duration::from_secs(700);
        state.observe(settle, &seen_with_ids(["OLD"]));

        assert_eq!(state.cap_deadline(), settle + Duration::from_secs(600));
        assert_eq!(state.poll_settle(settle), None);
        assert_eq!(
            state.poll_settle(settle + Duration::from_secs(600)),
            Some(HoldSettle::HeldUntilCap),
            "without fresh work, the re-stamped floor still bounds the hold"
        );
    }

    #[test]
    fn the_ceiling_bounds_a_self_renewing_chain() {
        let start = tokio::time::Instant::now();
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &seen_with_ids(["task-0"]),
        );

        // One second before the live task's budget would fire, the agent
        // retires it and spawns a fresh one. Per-task deadlines alone would
        // carry this forever; the ceiling is the only thing that stops it.
        let mut renewals = 0u32;
        loop {
            let at = start + Duration::from_secs(599 * u64::from(renewals + 1));
            if state.poll_settle(at).is_some() {
                break;
            }
            renewals += 1;
            state.observe(at, &seen_with_ids([format!("task-{renewals}")]));
            assert_eq!(
                state.quiescence_deadline(),
                None,
                "a task is live throughout, so quiescence never applies"
            );
        }

        // Cut at the 3600s ceiling, not at the newest task's 599*6+600 cap.
        assert_eq!(renewals, 6);
        assert_eq!(state.cap_deadline(), start + Duration::from_secs(3600));
        assert_eq!(state.poll_settle(start + Duration::from_secs(3599)), None);
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(3600)),
            Some(HoldSettle::HeldUntilCap)
        );
    }

    #[test]
    fn a_ceiling_inside_the_per_task_cap_still_wins() {
        let start = tokio::time::Instant::now();
        // The ceiling bounds everything, including the taskless stretch — a
        // config whose ceiling is shorter than its cap is coherent, not a
        // contradiction to resolve in the cap's favour.
        let config = BackgroundHoldConfig {
            hold_ceiling: Duration::from_secs(60),
            ..test_hold_config()
        };
        let state = HoldingState::new(
            config,
            TaskTrackingMode::Raw,
            start,
            &seen_with_ids(["task-1"]),
        );

        assert_eq!(state.next_deadline(), start + Duration::from_secs(60));
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(60)),
            Some(HoldSettle::HeldUntilCap)
        );
    }

    #[test]
    fn an_early_task_settle_restamps_the_floor_from_the_settle_time() {
        let start = tokio::time::Instant::now();
        // The completion wake gets the same budget whether it lands before or
        // after the hold-entry floor; ordinary quiescence still wins first if
        // the wake goes idle.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &seen_with_ids(["task-1"]),
        );
        let settle = start + Duration::from_secs(5);
        state.observe(settle, &drained());

        assert_eq!(state.cap_deadline(), settle + Duration::from_secs(600));
    }

    #[test]
    fn the_idle_latch_blocks_quiescence_while_busy() {
        let start = tokio::time::Instant::now();
        // Set drained, but the SDK says a cycle is running — exactly the
        // continuation window after `task_notification` empties the set.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &drained_in_state(SdkSessionState::Busy),
        );

        // Busy stretches the quiet window from the 10s debounce to the 120s
        // staleness bound — it does not withhold the deadline outright.
        assert_eq!(
            state.quiescence_deadline(),
            Some(start + Duration::from_secs(120))
        );
        assert_eq!(state.next_deadline(), start + Duration::from_secs(120));
        assert_eq!(state.poll_settle(start + Duration::from_secs(60)), None);

        // The trailing idle releases it: quiescence confirms one debounce
        // after the release, not retroactively.
        let idle = start + Duration::from_secs(90);
        state.observe(idle, &drained_in_state(SdkSessionState::Idle));
        assert_eq!(state.poll_settle(idle + Duration::from_secs(9)), None);
        assert_eq!(
            state.poll_settle(idle + Duration::from_secs(10)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn a_busy_latch_never_released_goes_stale_after_the_bound() {
        let start = tokio::time::Instant::now();
        // The poisoned-connection case: a busy frame's trailing idle was
        // lost, so the latch reads busy at hold entry and nothing will ever
        // release it. Without a staleness bound this hold — and every later
        // hold on the connection — would run to the full hold cap.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &drained_in_state(SdkSessionState::Busy),
        );

        // With no activity at all for the full bound, the busy reading is
        // stale and quiescence proceeds — well before the cap.
        assert_eq!(state.poll_settle(start + Duration::from_secs(119)), None);
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(120)),
            Some(HoldSettle::Quiescent)
        );

        // Any traffic while busy re-arms the full staleness window, not just
        // the debounce: a live continuation keeps pushing the window with
        // its own frames, which is what makes going stale safe.
        let bump = start + Duration::from_secs(60);
        state.observe(bump, &drained_in_state(SdkSessionState::Busy));
        assert_eq!(state.poll_settle(bump + Duration::from_secs(119)), None);
        assert_eq!(
            state.poll_settle(bump + Duration::from_secs(120)),
            Some(HoldSettle::Quiescent)
        );

        // The bound never shortens the active debounce: with a staleness
        // window inside the drain debounce, the debounce still governs.
        let short_staleness = BackgroundHoldConfig {
            idle_latch_staleness: Duration::from_secs(2),
            ..test_hold_config()
        };
        let state = HoldingState::new(
            short_staleness,
            TaskTrackingMode::Raw,
            start,
            &drained_in_state(SdkSessionState::Busy),
        );
        assert_eq!(state.poll_settle(start + Duration::from_secs(9)), None);
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(10)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn a_missing_idle_latch_is_neutral() {
        let start = tokio::time::Instant::now();
        // A bridge that never emits `session_state_changed` leaves the latch
        // `None`: the hold must behave exactly as it did without the latch,
        // or every turn on such a bridge would run to the cap.
        let state = HoldingState::new(test_hold_config(), TaskTrackingMode::Raw, start, &drained());
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(10)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn session_state_frames_parse_idle_and_fold_the_rest_to_busy() {
        let state_frame = |state: &str| {
            serde_json::json!({
                "type": "system",
                "subtype": "session_state_changed",
                "state": state,
            })
        };
        assert_eq!(
            sdk_message_session_state(&state_frame("idle")),
            Some(SdkSessionState::Idle)
        );
        // `running`, `requires_action`, and anything the SDK adds later all
        // read busy — pessimistic, cleared by the next idle, capped anyway.
        for busy in ["running", "requires_action", "some_future_state"] {
            assert_eq!(
                sdk_message_session_state(&state_frame(busy)),
                Some(SdkSessionState::Busy),
                "state {busy:?} should read busy"
            );
        }
        // Every other frame says nothing about the latch, including a
        // state-less or non-system frame with the right subtype.
        for frame in [
            serde_json::json!({ "type": "system", "subtype": "session_state_changed" }),
            serde_json::json!({ "type": "assistant", "subtype": "session_state_changed", "state": "idle" }),
            serde_json::json!({ "type": "system", "subtype": "init" }),
        ] {
            assert_eq!(sdk_message_session_state(&frame), None, "frame: {frame}");
        }
    }

    #[test]
    fn activity_resets_the_debounce_clock() {
        let start = tokio::time::Instant::now();
        let mut state =
            HoldingState::new(test_hold_config(), TaskTrackingMode::Raw, start, &drained());

        // A frame at t+9s (set still empty) pushes quiescence out to t+19s.
        let bump = start + Duration::from_secs(9);
        state.observe(bump, &drained());
        assert_eq!(state.poll_settle(start + Duration::from_secs(10)), None);
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(19)),
            Some(HoldSettle::Quiescent)
        );
        // With no task to carry a deadline of its own, the cap stays where
        // hold entry put it: `observe` alone never extends it.
        assert_eq!(state.cap_deadline(), start + Duration::from_secs(600));
    }

    #[test]
    fn a_restarted_task_re_arms_the_hold() {
        let start = tokio::time::Instant::now();
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &seen_with(0),
        );
        assert!(state.quiescence_deadline().is_some());

        // A fresh task_started after we were about to declare quiescence
        // disarms it entirely — not just delays it.
        let restart = start + Duration::from_secs(9);
        state.observe(restart, &seen_with(1));
        assert_eq!(state.quiescence_deadline(), None);
        assert_eq!(state.poll_settle(start + Duration::from_secs(30)), None);

        // Draining again re-arms the debounce from the drain, not the restart.
        let drain = start + Duration::from_secs(20);
        state.observe(drain, &seen_with(0));
        assert_eq!(state.poll_settle(start + Duration::from_secs(29)), None);
        assert_eq!(
            state.poll_settle(drain + Duration::from_secs(10)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn without_raw_sdk_frames_the_hold_runs_to_the_cap() {
        let start = tokio::time::Instant::now();
        // No frame has ever arrived, so an empty task set is uninformative:
        // an older bridge (or a rejected filter) is indistinguishable from a
        // session that started no background work. Never trust the debounce
        // alone — hold to the cap.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &BackgroundActivity::default(),
        );

        assert_eq!(state.quiescence_deadline(), None);
        assert_eq!(state.poll_settle(start + Duration::from_secs(10)), None);
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(600)),
            Some(HoldSettle::HeldUntilCap)
        );

        // A `session/update` with no raw frame behind it resets the debounce
        // but still cannot unlock quiescence.
        state.observe(
            start + Duration::from_secs(5),
            &BackgroundActivity::default(),
        );
        assert_eq!(state.quiescence_deadline(), None);

        // The first raw frame proves the stream and unlocks it — and since
        // nothing ever mentioned a task, the short confirmation suffices.
        let proven = start + Duration::from_secs(30);
        state.observe(proven, &seen_with(0));
        assert_eq!(state.poll_settle(proven), None);
        assert_eq!(
            state.poll_settle(proven + Duration::from_secs(1)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn raw_sdk_availability_latches_once_proven() {
        let start = tokio::time::Instant::now();
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Raw,
            start,
            &seen_with(0),
        );

        // A later snapshot that happens to report no frames must not un-prove
        // a stream that already delivered one.
        state.observe(
            start + Duration::from_secs(1),
            &BackgroundActivity {
                activity_seq: 7,
                ..BackgroundActivity::default()
            },
        );
        assert!(state.sdk_frames_seen);
        assert!(state.quiescence_deadline().is_some());
    }

    #[test]
    fn quiescence_wins_when_both_deadlines_have_passed() {
        let start = tokio::time::Instant::now();
        let config = BackgroundHoldConfig {
            hold_cap: Duration::from_secs(10),
            ..test_hold_config()
        };
        let state = HoldingState::new(config, TaskTrackingMode::Raw, start, &drained());

        // A confirmed-empty set is the more informative outcome, so it should
        // not be reported as a truncated wait.
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(10)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn typed_mode_declares_quiescence_without_raw_stream_proof() {
        let start = tokio::time::Instant::now();
        // No raw SDK frame ever arrives — a non-Claude asyncTasks agent has
        // no raw stream at all. The mirrored capability replaces the stream
        // proof, so the empty typed set confirms with the short debounce
        // instead of raw mode's hold-to-cap fallback.
        let state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Typed,
            start,
            &BackgroundActivity::default(),
        );

        assert_eq!(state.next_deadline(), start + Duration::from_secs(1));
        assert_eq!(state.poll_settle(start), None);
        assert_eq!(
            state.poll_settle(start + Duration::from_secs(1)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn typed_mode_keeps_the_short_debounce_even_after_a_drain() {
        let start = tokio::time::Instant::now();
        let typed_activity = |live_tasks: usize| BackgroundActivity {
            // Typed mode needs no raw-stream proof, so this deliberately
            // leaves `sdk_frames_seen` false.
            sdk_frames_seen: false,
            ever_started_task: true,
            ..seen_with(live_tasks)
        };
        // A live typed task holds, exactly like a raw one.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Typed,
            start,
            &typed_activity(1),
        );
        assert_eq!(state.quiescence_deadline(), None);

        // The terminal edge is authoritative — there is no in-flight re-spawn
        // frame to absorb, so the drain confirms with the short debounce, not
        // raw mode's full 10s drain debounce.
        let drain = start + Duration::from_secs(5);
        state.observe(drain, &typed_activity(0));
        assert_eq!(state.poll_settle(drain + Duration::from_millis(999)), None);
        assert_eq!(
            state.poll_settle(drain + Duration::from_secs(1)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn typed_mode_still_defers_to_the_idle_latch() {
        let start = tokio::time::Instant::now();
        // The typed set is empty, but the SDK says a cycle is running — the
        // continuation window the latch exists for is mode-independent.
        let mut state = HoldingState::new(
            test_hold_config(),
            TaskTrackingMode::Typed,
            start,
            &drained_in_state(SdkSessionState::Busy),
        );

        // Busy stretches typed mode's short debounce to the staleness bound
        // just as it does raw mode's drain debounce.
        assert_eq!(
            state.quiescence_deadline(),
            Some(start + Duration::from_secs(120))
        );
        assert_eq!(state.poll_settle(start + Duration::from_secs(60)), None);

        // The trailing idle releases it, confirmed one short debounce later.
        let idle = start + Duration::from_secs(90);
        state.observe(idle, &drained_in_state(SdkSessionState::Idle));
        assert_eq!(state.poll_settle(idle + Duration::from_millis(999)), None);
        assert_eq!(
            state.poll_settle(idle + Duration::from_secs(1)),
            Some(HoldSettle::Quiescent)
        );
    }

    #[test]
    fn lifetime_transition_table_matches_the_state_machine() {
        use SessionLifetime::*;

        // A resolved prompt holds; teardown, cancel, and failure are the ways
        // out of a live turn.
        assert!(TurnLive.can_transition_to(BackgroundHolding));
        assert!(TurnLive.can_transition_to(TornDown));
        assert!(TurnLive.can_transition_to(Cancelled));
        assert!(TurnLive.can_transition_to(Failed));
        assert!(!TurnLive.can_transition_to(Quiescent));

        // Holding can go back to a live turn (a new prompt arrived) or settle.
        assert!(BackgroundHolding.can_transition_to(TurnLive));
        assert!(BackgroundHolding.can_transition_to(Quiescent));
        assert!(BackgroundHolding.can_transition_to(TornDown));
        assert!(BackgroundHolding.can_transition_to(Cancelled));
        assert!(BackgroundHolding.can_transition_to(Failed));

        // Quiescent tears down, unless a task_started re-arms the hold.
        assert!(Quiescent.can_transition_to(TornDown));
        assert!(Quiescent.can_transition_to(BackgroundHolding));
        assert!(!Quiescent.can_transition_to(TurnLive));

        for terminal in [TornDown, Cancelled, Failed] {
            for next in [
                TurnLive,
                BackgroundHolding,
                Quiescent,
                TornDown,
                Cancelled,
                Failed,
            ] {
                assert!(
                    !terminal.can_transition_to(next),
                    "{terminal:?} is terminal but allowed {next:?}"
                );
            }
        }
    }

    #[test]
    fn settled_outcome_overrides_a_completed_turn_but_never_a_failed_one() {
        let settled = |outcome: Result<AgentRunOutcome, String>, reason| SessionSettled {
            outcome,
            reason,
            transport_loss: None,
            cancel_unacknowledged: false,
            background_work_left: false,
            prompt_failed: false,
            setup_failure: None,
        };

        // A hold that was cancelled or failed after the turn completed is the
        // session's real outcome — the completed turn does not mask it.
        assert_eq!(
            settled(
                Ok(AgentRunOutcome::Cancelled),
                SessionSettleReason::Cancelled
            )
            .fold_turn_result(Ok(AgentRunOutcome::Completed)),
            Ok(AgentRunOutcome::Cancelled)
        );
        assert_eq!(
            settled(Err("child exited".into()), SessionSettleReason::Failed)
                .fold_turn_result(Ok(AgentRunOutcome::Completed)),
            Err("child exited".into())
        );

        // A clean settle keeps the turn's own outcome.
        assert_eq!(
            settled(
                Ok(AgentRunOutcome::Completed),
                SessionSettleReason::Quiescent
            )
            .fold_turn_result(Ok(AgentRunOutcome::Completed)),
            Ok(AgentRunOutcome::Completed)
        );
        // A truncated wait still reports the turn as completed: the hooks run
        // best-effort, the turn itself did finish. This covers the cap
        // expiring, a stop during the hold, and the child dying under it.
        for reason in [
            SessionSettleReason::HeldUntilCap,
            SessionSettleReason::HoldStopped,
        ] {
            assert_eq!(
                settled(Ok(AgentRunOutcome::Completed), reason)
                    .fold_turn_result(Ok(AgentRunOutcome::Completed)),
                Ok(AgentRunOutcome::Completed),
                "{reason:?} must not erase a completed turn"
            );
        }

        // The turn's own failure or cancellation is never upgraded by a clean
        // settle.
        assert_eq!(
            settled(
                Ok(AgentRunOutcome::Completed),
                SessionSettleReason::Quiescent
            )
            .fold_turn_result(Err("prompt failed".into())),
            Err("prompt failed".into())
        );
        assert_eq!(
            settled(
                Ok(AgentRunOutcome::Completed),
                SessionSettleReason::Quiescent
            )
            .fold_turn_result(Ok(AgentRunOutcome::Cancelled)),
            Ok(AgentRunOutcome::Cancelled)
        );
    }

    /// Handler wired for holding-wait tests, plus a helper that feeds it raw
    /// SDK frames the way the bridge would.
    fn hold_test_handler() -> Arc<AcpNotificationHandler> {
        Arc::new(
            AcpNotificationHandler::new(
                Arc::new(BasicMessageWriter::new()),
                false,
                vec![],
                CancellationToken::new(),
            )
            .named("sess-1"),
        )
    }

    async fn feed_sdk_frame(handler: &Arc<AcpNotificationHandler>, message: serde_json::Value) {
        let params = serde_json::value::to_raw_value(&serde_json::json!({
            "sessionId": "sess-1",
            "message": message,
        }))
        .expect("params should serialize");
        handler
            .ext_notification(ExtNotification::new(
                CLAUDE_SDK_MESSAGE_METHOD,
                params.into(),
            ))
            .await
            .expect("sdkMessage frame should be accepted");
    }

    fn empty_tasks_frame() -> serde_json::Value {
        serde_json::json!({
            "type": "system",
            "subtype": "background_tasks_changed",
            "tasks": [],
        })
    }

    /// Cap far enough out that only quiescence can end the hold, debounce
    /// short enough to observe. `HoldingState`'s own tests pin the exact
    /// deadline arithmetic; these loop tests only assert which branch wins, so
    /// they stay robust with real (short) durations.
    const QUIESCENCE_PROBE: BackgroundHoldConfig = BackgroundHoldConfig {
        hold_cap: Duration::from_secs(120),
        hold_ceiling: Duration::from_secs(120),
        debounce: Duration::from_millis(50),
        taskless_debounce: Duration::from_millis(50),
        idle_latch_staleness: Duration::from_secs(60),
        out_of_turn_permissions: OutOfTurnPermissionPolicy::Prompt,
    };
    /// Long enough that a slow machine can't mistake scheduling delay for a
    /// missing settle, short enough not to slow the suite down.
    const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
    /// A window many debounces wide: if the hold were going to end early it
    /// would have by now.
    const HELD_OPEN_PROBE: Duration = Duration::from_millis(500);

    #[tokio::test]
    async fn holding_wait_settles_quiescent_after_tasks_drain() {
        let handler = hold_test_handler();
        let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);

        feed_sdk_frame(&handler, task_started("task-1")).await;

        let mut hold = std::pin::pin!(hold_for_background_quiescence(
            &QUIESCENCE_PROBE,
            TaskTrackingMode::Raw,
            &handler,
            &cancel,
            &child_exited,
            &mut prompt_rx,
            &mut hold_control_rx,
            &mut turn_control_rx,
            &hold_active,
            &|_| {},
            "sess-1",
            None,
        ));

        // The live task keeps the hold open however long the debounce is.
        tokio::select! {
            _ = &mut hold => panic!("must not settle while a task is live"),
            _ = tokio::time::sleep(HELD_OPEN_PROBE) => {}
        }

        feed_sdk_frame(&handler, empty_tasks_frame()).await;
        let outcome = tokio::time::timeout(SETTLE_TIMEOUT, hold)
            .await
            .expect("drained set plus debounce should settle before the cap");
        assert!(matches!(outcome, HoldOutcome::Quiescent));
    }

    #[tokio::test]
    async fn holding_wait_does_not_trust_debounce_without_raw_sdk_frames() {
        let handler = hold_test_handler();
        let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);

        // No `_claude/sdkMessage` frame ever arrives (older bridge, or the
        // filter was rejected), so the empty task set proves nothing and the
        // debounce must not buy an early teardown.
        let mut hold = std::pin::pin!(hold_for_background_quiescence(
            &QUIESCENCE_PROBE,
            TaskTrackingMode::Raw,
            &handler,
            &cancel,
            &child_exited,
            &mut prompt_rx,
            &mut hold_control_rx,
            &mut turn_control_rx,
            &hold_active,
            &|_| {},
            "sess-1",
            None,
        ));
        tokio::select! {
            _ = &mut hold => panic!("debounce alone must not end the hold"),
            _ = tokio::time::sleep(HELD_OPEN_PROBE) => {}
        }
    }

    #[tokio::test]
    async fn holding_wait_ends_at_the_cap_with_a_task_still_live() {
        let handler = hold_test_handler();
        let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);

        // A task that never reports a terminal status — the "shell hangs or
        // gets left behind" case the cap exists for.
        feed_sdk_frame(&handler, task_started("task-1")).await;

        let config = BackgroundHoldConfig {
            hold_cap: Duration::from_millis(100),
            hold_ceiling: Duration::from_secs(60),
            debounce: Duration::from_secs(60),
            taskless_debounce: Duration::from_secs(60),
            idle_latch_staleness: Duration::from_secs(60),
            out_of_turn_permissions: OutOfTurnPermissionPolicy::Prompt,
        };
        let outcome = tokio::time::timeout(
            SETTLE_TIMEOUT,
            hold_for_background_quiescence(
                &config,
                TaskTrackingMode::Raw,
                &handler,
                &cancel,
                &child_exited,
                &mut prompt_rx,
                &mut hold_control_rx,
                &mut turn_control_rx,
                &hold_active,
                &|_| {},
                "sess-1",
                None,
            ),
        )
        .await
        .expect("the cap must bound every hold");
        assert!(matches!(outcome, HoldOutcome::HeldUntilCap));
    }

    #[tokio::test]
    async fn holding_wait_extends_the_cap_for_a_task_spawned_mid_hold() {
        let handler = hold_test_handler();
        let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);

        // Both tasks hang, so only the cap can end this hold — which makes
        // *when* it ends the whole assertion.
        feed_sdk_frame(&handler, task_started("task-1")).await;

        // Generous windows on both sides of the probe: the buggy cap fires at
        // 2s, the correct one at 3s, and the probe sits half a second clear
        // of each so scheduling slop can't decide the test.
        let config = BackgroundHoldConfig {
            hold_cap: Duration::from_secs(2),
            hold_ceiling: Duration::from_secs(60),
            debounce: Duration::from_secs(60),
            taskless_debounce: Duration::from_secs(60),
            idle_latch_staleness: Duration::from_secs(60),
            out_of_turn_permissions: OutOfTurnPermissionPolicy::Prompt,
        };
        let mut hold = std::pin::pin!(hold_for_background_quiescence(
            &config,
            TaskTrackingMode::Raw,
            &handler,
            &cancel,
            &child_exited,
            &mut prompt_rx,
            &mut hold_control_rx,
            &mut turn_control_rx,
            &hold_active,
            &|_| {},
            "sess-1",
            None,
        ));

        // A second task spawns a second into the hold — the out-of-turn
        // continuation case. Its own budget runs from here, not from turn end.
        tokio::select! {
            _ = &mut hold => panic!("must not settle a second into a 2s cap"),
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        feed_sdk_frame(&handler, task_started("task-2")).await;

        tokio::select! {
            _ = &mut hold => panic!("a task spawned mid-hold must carry its own cap"),
            _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
        }

        let outcome = tokio::time::timeout(SETTLE_TIMEOUT, hold)
            .await
            .expect("the newest task's cap must still bound the hold");
        assert!(matches!(outcome, HoldOutcome::HeldUntilCap));
    }

    #[tokio::test]
    async fn holding_wait_keeps_the_completion_wake_after_a_post_floor_settle() {
        let handler = hold_test_handler();
        let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);

        feed_sdk_frame(&handler, task_started("task-1")).await;

        // The first task's cap is intentionally short. The second task gets
        // its own budget; when it settles after the first floor has passed,
        // the hold should remain open for the completion wake rather than
        // returning HeldUntilCap immediately.
        let config = BackgroundHoldConfig {
            hold_cap: Duration::from_secs(1),
            hold_ceiling: Duration::from_secs(60),
            debounce: Duration::from_secs(60),
            taskless_debounce: Duration::from_secs(60),
            idle_latch_staleness: Duration::from_secs(60),
            out_of_turn_permissions: OutOfTurnPermissionPolicy::Prompt,
        };
        let mut hold = std::pin::pin!(hold_for_background_quiescence(
            &config,
            TaskTrackingMode::Raw,
            &handler,
            &cancel,
            &child_exited,
            &mut prompt_rx,
            &mut hold_control_rx,
            &mut turn_control_rx,
            &hold_active,
            &|_| {},
            "sess-1",
            None,
        ));

        tokio::select! {
            _ = &mut hold => panic!("must not settle before the first cap"),
            _ = tokio::time::sleep(Duration::from_millis(600)) => {}
        }
        feed_sdk_frame(&handler, task_started("task-2")).await;

        tokio::select! {
            _ = &mut hold => panic!("task-2's own cap should carry the hold past task-1's floor"),
            _ = tokio::time::sleep(Duration::from_millis(650)) => {}
        }
        feed_sdk_frame(&handler, empty_tasks_frame()).await;

        tokio::select! {
            _ = &mut hold => panic!("settling after the original floor must keep the wake alive"),
            _ = tokio::time::sleep(HELD_OPEN_PROBE) => {}
        }

        // A follow-up task spawned by that wake should then get its own cap.
        feed_sdk_frame(&handler, task_started("task-3")).await;
        tokio::select! {
            _ = &mut hold => panic!("task-3 should get a fresh per-task cap"),
            _ = tokio::time::sleep(Duration::from_millis(600)) => {}
        }
    }

    #[tokio::test]
    async fn holding_wait_yields_to_a_new_prompt() {
        let handler = hold_test_handler();
        let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);

        let (reply_tx, _reply_rx) = oneshot::channel();
        prompt_tx
            .send(QueuedSessionTurn {
                prompt: String::from("follow-up"),
                images: vec![],
                attachment_ids: vec![],
                reply: Some(reply_tx),
                control: None,
            })
            .expect("queued turn should send");

        let outcome = tokio::time::timeout(
            SETTLE_TIMEOUT,
            hold_for_background_quiescence(
                &QUIESCENCE_PROBE,
                TaskTrackingMode::Raw,
                &handler,
                &cancel,
                &child_exited,
                &mut prompt_rx,
                &mut hold_control_rx,
                &mut turn_control_rx,
                &hold_active,
                &|_| {},
                "sess-1",
                None,
            ),
        )
        .await
        .expect("a queued prompt should end the hold immediately");
        match outcome {
            HoldOutcome::NewTurn(turn) => assert_eq!(turn.prompt, "follow-up"),
            other => panic!("a queued prompt must re-enter a live turn, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn holding_wait_reports_cancel_and_child_exit() {
        for (label, trip_cancel) in [("cancel", true), ("child exit", false)] {
            let handler = hold_test_handler();
            let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
            let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
            let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
            let cancel = CancellationToken::new();
            let child_exited = CancellationToken::new();
            let hold_active = AtomicBool::new(false);
            if trip_cancel {
                cancel.cancel();
            } else {
                child_exited.cancel();
            }

            let outcome = tokio::time::timeout(
                SETTLE_TIMEOUT,
                hold_for_background_quiescence(
                    &QUIESCENCE_PROBE,
                    TaskTrackingMode::Raw,
                    &handler,
                    &cancel,
                    &child_exited,
                    &mut prompt_rx,
                    &mut hold_control_rx,
                    &mut turn_control_rx,
                    &hold_active,
                    &|_| {},
                    "sess-1",
                    None,
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("{label} should end the hold promptly"));
            match (trip_cancel, outcome) {
                (true, HoldOutcome::Cancelled) | (false, HoldOutcome::ChildExited) => {}
                (_, other) => panic!("{label} should end the hold, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn holding_wait_keeps_draining_after_the_last_handle_drops() {
        let handler = hold_test_handler();
        let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel::<QueuedSessionTurn>();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);

        feed_sdk_frame(&handler, task_started("task-1")).await;
        // No caller can send another prompt, but the live background task is
        // still worth draining before teardown.
        drop(prompt_tx);

        let mut hold = std::pin::pin!(hold_for_background_quiescence(
            &QUIESCENCE_PROBE,
            TaskTrackingMode::Raw,
            &handler,
            &cancel,
            &child_exited,
            &mut prompt_rx,
            &mut hold_control_rx,
            &mut turn_control_rx,
            &hold_active,
            &|_| {},
            "sess-1",
            None,
        ));
        tokio::select! {
            _ = &mut hold => panic!("a closed prompt channel must not end the hold early"),
            _ = tokio::time::sleep(HELD_OPEN_PROBE) => {}
        }

        feed_sdk_frame(&handler, empty_tasks_frame()).await;
        let outcome = tokio::time::timeout(SETTLE_TIMEOUT, hold)
            .await
            .expect("the drained set should still settle quiescent");
        assert!(matches!(outcome, HoldOutcome::Quiescent));
    }

    /// Collects everything a [`BackgroundHoldObserver`] is told, so tests can
    /// assert what a client would have rendered.
    #[allow(clippy::type_complexity)]
    fn recording_hold_observer() -> (
        BackgroundHoldObserver,
        Arc<std::sync::Mutex<Vec<BackgroundHoldStatus>>>,
    ) {
        let recorded = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&recorded);
        // The observer is called synchronously from the connection task, so a
        // std mutex (never held across an await) is the right sink here.
        let observer: BackgroundHoldObserver = Arc::new(move |status| {
            sink.lock()
                .expect("recorder should not be poisoned")
                .push(status);
        });
        (observer, recorded)
    }

    #[test]
    fn only_background_holding_has_a_presentational_sub_state() {
        let task = BackgroundHoldTask {
            id: "task-1".to_string(),
            name: Some("Run the tests".to_string()),
            description: None,
            output_file_path: None,
        };
        assert_eq!(
            BackgroundHoldStatus::for_lifetime(
                SessionLifetime::BackgroundHolding,
                2,
                vec![task.clone()],
            ),
            BackgroundHoldStatus {
                holding: true,
                live_tasks: 2,
                tasks: vec![task.clone()],
            }
        );
        // Every other state is covered by the session's own status —
        // TurnLive is running, Quiescent/TornDown completed, Cancelled
        // cancelled, Failed an error — so none of them shows the wait.
        for lifetime in [
            SessionLifetime::TurnLive,
            SessionLifetime::Quiescent,
            SessionLifetime::TornDown,
            SessionLifetime::Cancelled,
            SessionLifetime::Failed,
        ] {
            assert_eq!(
                BackgroundHoldStatus::for_lifetime(lifetime, 2, vec![task.clone()]),
                BackgroundHoldStatus::default(),
                "{lifetime:?} must not present the background wait"
            );
        }
    }

    #[tokio::test]
    async fn holding_wait_reports_the_live_task_count_then_clears() {
        let handler = hold_test_handler();
        let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);
        let (observer, recorded) = recording_hold_observer();

        feed_sdk_frame(&handler, task_started("task-1")).await;

        let mut hold = std::pin::pin!(hold_for_background_quiescence(
            &QUIESCENCE_PROBE,
            TaskTrackingMode::Raw,
            &handler,
            &cancel,
            &child_exited,
            &mut prompt_rx,
            &mut hold_control_rx,
            &mut turn_control_rx,
            &hold_active,
            &|_| {},
            "sess-1",
            Some(&observer),
        ));
        tokio::select! {
            _ = &mut hold => panic!("must not settle while a task is live"),
            _ = tokio::time::sleep(HELD_OPEN_PROBE) => {}
        }
        assert_eq!(
            recorded.lock().expect("recorder").as_slice(),
            [BackgroundHoldStatus {
                holding: true,
                live_tasks: 1,
                tasks: vec![],
            }],
            "entering the hold should report the wait and its task count"
        );

        // A second task starting is a fresh count for the client to show. The
        // activity signal is a `watch`, so let the hold observe this snapshot
        // before the next one replaces it.
        feed_sdk_frame(&handler, task_started("task-2")).await;
        tokio::select! {
            _ = &mut hold => panic!("must not settle while tasks are live"),
            _ = tokio::time::sleep(HELD_OPEN_PROBE) => {}
        }

        feed_sdk_frame(&handler, empty_tasks_frame()).await;
        tokio::time::timeout(SETTLE_TIMEOUT, hold)
            .await
            .expect("drained set plus debounce should settle before the cap");

        assert_eq!(
            recorded.lock().expect("recorder").as_slice(),
            [
                BackgroundHoldStatus {
                    holding: true,
                    live_tasks: 1,
                    tasks: vec![],
                },
                BackgroundHoldStatus {
                    holding: true,
                    live_tasks: 2,
                    tasks: vec![],
                },
                // The drained set is still the hold (the debounce has to pass),
                // then teardown clears the wait entirely.
                BackgroundHoldStatus {
                    holding: true,
                    live_tasks: 0,
                    tasks: vec![],
                },
                BackgroundHoldStatus::default(),
            ]
        );
    }

    #[tokio::test]
    async fn holding_wait_clears_its_report_when_a_new_prompt_takes_over() {
        let handler = hold_test_handler();
        let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);
        let (observer, recorded) = recording_hold_observer();

        feed_sdk_frame(&handler, task_started("task-1")).await;
        let (reply_tx, _reply_rx) = oneshot::channel();
        prompt_tx
            .send(QueuedSessionTurn {
                prompt: String::from("follow-up"),
                images: vec![],
                attachment_ids: vec![],
                reply: Some(reply_tx),
                control: None,
            })
            .expect("queued turn should send");

        let outcome = tokio::time::timeout(
            SETTLE_TIMEOUT,
            hold_for_background_quiescence(
                &QUIESCENCE_PROBE,
                TaskTrackingMode::Raw,
                &handler,
                &cancel,
                &child_exited,
                &mut prompt_rx,
                &mut hold_control_rx,
                &mut turn_control_rx,
                &hold_active,
                &|_| {},
                "sess-1",
                Some(&observer),
            ),
        )
        .await
        .expect("a queued prompt should end the hold immediately");
        assert!(matches!(outcome, HoldOutcome::NewTurn(_)));

        // Re-entering a live turn is plain "running" again, so the wait must be
        // withdrawn even though the background task is still live.
        assert_eq!(
            recorded.lock().expect("recorder").last().cloned(),
            Some(BackgroundHoldStatus::default())
        );
    }

    #[tokio::test]
    async fn holding_wait_reports_named_task_rows_in_typed_mode() {
        let handler = hold_test_handler();
        handler.set_task_tracking_mode(TaskTrackingMode::Typed);
        let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (_hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = AtomicBool::new(false);
        let (observer, recorded) = recording_hold_observer();

        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "task-1",
                "name": "Run the tests",
            }),
        )
        .await;

        let mut hold = std::pin::pin!(hold_for_background_quiescence(
            &QUIESCENCE_PROBE,
            TaskTrackingMode::Typed,
            &handler,
            &cancel,
            &child_exited,
            &mut prompt_rx,
            &mut hold_control_rx,
            &mut turn_control_rx,
            &hold_active,
            &|_| {},
            "sess-1",
            Some(&observer),
        ));
        tokio::select! {
            _ = &mut hold => panic!("must not settle while a task is live"),
            _ = tokio::time::sleep(HELD_OPEN_PROBE) => {}
        }
        assert_eq!(
            recorded.lock().expect("recorder").as_slice(),
            [BackgroundHoldStatus {
                holding: true,
                live_tasks: 1,
                tasks: vec![BackgroundHoldTask {
                    id: "task-1".to_string(),
                    name: Some("Run the tests".to_string()),
                    description: None,
                    output_file_path: None,
                }],
            }],
            "typed mode names the wait's rows"
        );

        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "task-1",
                "state": "completed",
            }),
        )
        .await;
        let outcome = tokio::time::timeout(SETTLE_TIMEOUT, hold)
            .await
            .expect("drained set plus debounce should settle before the cap");
        assert!(matches!(outcome, HoldOutcome::Quiescent));
        assert_eq!(
            recorded.lock().expect("recorder").last(),
            Some(&BackgroundHoldStatus::default())
        );
    }

    #[tokio::test]
    async fn holding_wait_serves_per_task_stops_and_rejects_stale_ones() {
        let handler = hold_test_handler();
        let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        // Shared with the hold: it flips true at entry, which is what lets
        // the handle's stop through at all.
        let hold_active = Arc::new(AtomicBool::new(false));
        let handle = AsyncTaskStopHandle {
            hold_control_tx: hold_control_tx.clone(),
            hold_active: Arc::clone(&hold_active),
        };

        feed_sdk_frame(&handler, task_started("task-1")).await;

        // Queued before the hold exists — aimed at no hold's task set.
        let (stale_reply_tx, stale_reply_rx) = oneshot::channel();
        hold_control_tx
            .send(StopAsyncTaskRequest {
                task_id: "task-0".to_string(),
                reply: stale_reply_tx,
            })
            .expect("queue should accept");

        let served = std::sync::Mutex::new(Vec::new());
        let serve = |request: StopAsyncTaskRequest| {
            served.lock().expect("served").push(request.task_id.clone());
            let _ = request.reply.send(Ok(true));
        };
        let mut hold = std::pin::pin!(hold_for_background_quiescence(
            &QUIESCENCE_PROBE,
            TaskTrackingMode::Raw,
            &handler,
            &cancel,
            &child_exited,
            &mut prompt_rx,
            &mut hold_control_rx,
            &mut turn_control_rx,
            &hold_active,
            &serve,
            "sess-1",
            None,
        ));

        // Let the hold enter: the stale request is rejected at the boundary,
        // never dispatched.
        tokio::select! {
            _ = &mut hold => panic!("must not settle while a task is live"),
            _ = tokio::time::sleep(HELD_OPEN_PROBE) => {}
        }
        let stale = stale_reply_rx.await.expect("entry rejection must answer");
        assert!(
            stale.as_ref().is_err_and(|e| e.contains("predates")),
            "got: {stale:?}"
        );
        assert!(served.lock().expect("served").is_empty());

        // A stop sent during the hold is dispatched (here, to the recording
        // stand-in) and the agent's answer routed back to the caller — while
        // the hold itself keeps waiting.
        let stopped = tokio::select! {
            _ = &mut hold => panic!("serving a stop must not end the hold"),
            stopped = handle.stop("task-1") => stopped,
        };
        assert_eq!(stopped, Ok(true));
        assert_eq!(*served.lock().expect("served"), ["task-1".to_string()]);

        feed_sdk_frame(&handler, empty_tasks_frame()).await;
        let outcome = tokio::time::timeout(SETTLE_TIMEOUT, hold)
            .await
            .expect("drained set plus debounce should settle before the cap");
        assert!(matches!(outcome, HoldOutcome::Quiescent));
    }

    #[tokio::test]
    async fn a_stop_with_no_hold_active_is_rejected_immediately() {
        let handler = hold_test_handler();
        let (_prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let (hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let (_turn_control_tx, mut turn_control_rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let child_exited = CancellationToken::new();
        let hold_active = Arc::new(AtomicBool::new(false));
        let handle = AsyncTaskStopHandle {
            hold_control_tx,
            hold_active: Arc::clone(&hold_active),
        };

        // Before any hold: nothing serves the channel, so queueing would
        // leave the caller pending — unanswered — until the next hold entry
        // or teardown. Reject at the handle instead.
        let error = handle
            .stop("task-1")
            .await
            .expect_err("no hold to serve the stop");
        assert!(
            error.contains("no background hold is active"),
            "got: {error}"
        );
        assert!(
            hold_control_rx.try_recv().is_err(),
            "an immediate rejection must not queue the request"
        );

        // Run one hold to quiescence: the flag clears on the way out, so a
        // stop clicked just after the hold ends is rejected as immediately as
        // one clicked before it began — not parked until the next boundary.
        feed_sdk_frame(&handler, empty_tasks_frame()).await;
        let outcome = tokio::time::timeout(
            SETTLE_TIMEOUT,
            hold_for_background_quiescence(
                &QUIESCENCE_PROBE,
                TaskTrackingMode::Raw,
                &handler,
                &cancel,
                &child_exited,
                &mut prompt_rx,
                &mut hold_control_rx,
                &mut turn_control_rx,
                &hold_active,
                &|_| {},
                "sess-1",
                None,
            ),
        )
        .await
        .expect("an empty proven set should settle quiescent");
        assert!(matches!(outcome, HoldOutcome::Quiescent));

        let error = handle
            .stop("task-1")
            .await
            .expect_err("the hold ended; nothing serves the stop");
        assert!(
            error.contains("no background hold is active"),
            "got: {error}"
        );
        assert!(hold_control_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn boundary_rejection_answers_every_queued_stop() {
        let (hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        let mut replies = Vec::new();
        for task_id in ["task-1", "task-2"] {
            let (reply_tx, reply_rx) = oneshot::channel();
            hold_control_tx
                .send(StopAsyncTaskRequest {
                    task_id: task_id.to_string(),
                    reply: reply_tx,
                })
                .expect("queue should accept");
            replies.push(reply_rx);
        }

        reject_queued_stop_requests(
            &mut hold_control_rx,
            "the background hold ended before it was served",
        );
        for reply in replies {
            let answer = reply.await.expect("every queued request must be answered");
            assert!(
                answer.as_ref().is_err_and(|e| e.contains("hold ended")),
                "got: {answer:?}"
            );
        }
        assert!(
            hold_control_rx.try_recv().is_err(),
            "the queue must be drained"
        );
    }

    #[tokio::test]
    async fn a_stop_handle_maps_channel_failures_to_connection_state() {
        let (hold_control_tx, mut hold_control_rx) = mpsc::unbounded_channel();
        // Reads as if a hold were live, so the requests reach the channel and
        // exercise the failure mapping past the immediate-rejection gate.
        let handle = AsyncTaskStopHandle {
            hold_control_tx,
            hold_active: Arc::new(AtomicBool::new(true)),
        };

        // A reply dropped unanswered (teardown discarded the scheduled
        // callback) reads as the connection closing mid-request.
        let drop_unanswered = async {
            let request = hold_control_rx.recv().await.expect("request should arrive");
            drop(request);
        };
        let (stopped, ()) = tokio::join!(handle.stop("task-1"), drop_unanswered);
        let error = stopped.expect_err("a dropped reply is not an answer");
        assert!(error.contains("closed before"), "got: {error}");

        // With the receiver gone the connection itself is gone.
        drop(hold_control_rx);
        let error = handle
            .stop("task-2")
            .await
            .expect_err("no connection to serve the stop");
        assert!(error.contains("no longer running"), "got: {error}");
    }

    // =========================================================================
    // Out-of-turn attribution: continuation records
    // =========================================================================

    /// Metadata fields the attribution tests care about.
    #[derive(Debug, Clone, PartialEq)]
    struct RecordedMetadata {
        event_kind: Option<String>,
        message_id: Option<String>,
        origin: Option<String>,
    }

    /// One call the handler made on the writer. The *order* is the point: a
    /// `Finalize` between two `Append`s is a message-record boundary.
    #[derive(Debug, Clone, PartialEq)]
    enum WriterCall {
        Append(String),
        Finalize,
        Resume,
        UserMessage(String),
        /// The attachment ids handed back with a `UserMessage` (only when
        /// there were any).
        UserAttachments(Vec<String>),
        Event(RecordedMetadata),
        ToolCall(String),
        ToolCallMetadata(RecordedMetadata),
        /// A permission request reached the writer (by tool-call id).
        Permission(String),
        /// A held permission request was resolved by its token cancelling.
        PermissionCancelled(String),
    }

    /// What the writer was told about the session's prompts and its info
    /// (title), in order. Kept apart from [`WriterCall`]: the transcript
    /// tests compare that log whole.
    #[derive(Debug, Clone, PartialEq)]
    enum SessionCall {
        /// The text blocks of a prompt about to be sent.
        PromptSent(Vec<String>),
        /// A `session_info_update` from the agent.
        Info(SessionInfoUpdate),
    }

    #[derive(Default)]
    struct TranscriptWriter {
        calls: Mutex<Vec<WriterCall>>,
        session_calls: Mutex<Vec<SessionCall>>,
        /// Hold the next permission request open — a dialog nobody has
        /// answered — until its cancel token fires or the test releases it.
        hold_next_permission: AtomicBool,
        release_permission: tokio::sync::Notify,
        /// Hold the next `on_prompt_sent` open (a writer still taking the
        /// prompt in) until the test releases it. `prompt_sent_arrived` says
        /// the call is being held; the prompt is recorded as it returns.
        hold_next_prompt_sent: AtomicBool,
        prompt_sent_arrived: tokio::sync::Notify,
        release_prompt_sent: tokio::sync::Notify,
    }

    impl TranscriptWriter {
        fn calls(&self) -> Vec<WriterCall> {
            self.calls.lock().unwrap().clone()
        }

        fn session_calls(&self) -> Vec<SessionCall> {
            self.session_calls.lock().unwrap().clone()
        }

        /// Appends and boundaries only — the transcript shape, without the
        /// metadata rows.
        fn text_flow(&self) -> Vec<WriterCall> {
            self.calls()
                .into_iter()
                .filter(|call| {
                    matches!(
                        call,
                        WriterCall::Append(_)
                            | WriterCall::Finalize
                            | WriterCall::Resume
                            | WriterCall::UserMessage(_)
                    )
                })
                .collect()
        }

        /// Text and tool-call rows in the order the writer received them.
        fn row_flow(&self) -> Vec<WriterCall> {
            self.calls()
                .into_iter()
                .filter(|call| {
                    !matches!(
                        call,
                        WriterCall::Event(_)
                            | WriterCall::ToolCallMetadata(_)
                            | WriterCall::Permission(_)
                            | WriterCall::PermissionCancelled(_)
                    )
                })
                .collect()
        }

        fn chunk_metadata(&self) -> Vec<RecordedMetadata> {
            self.calls()
                .into_iter()
                .filter_map(|call| match call {
                    WriterCall::Event(metadata)
                        if metadata.event_kind.as_deref() == Some("agent_message_chunk") =>
                    {
                        Some(metadata)
                    }
                    _ => None,
                })
                .collect()
        }
    }

    #[async_trait::async_trait]
    impl MessageWriter for TranscriptWriter {
        async fn append_text(&self, text: &str) {
            self.calls
                .lock()
                .unwrap()
                .push(WriterCall::Append(text.to_string()));
        }

        async fn finalize(&self) {
            self.calls.lock().unwrap().push(WriterCall::Finalize);
        }

        async fn record_user_message(
            &self,
            text: &str,
            _images: &[PromptImage],
            attachment_ids: &[String],
        ) {
            self.calls
                .lock()
                .unwrap()
                .push(WriterCall::UserMessage(text.to_string()));
            if !attachment_ids.is_empty() {
                self.calls
                    .lock()
                    .unwrap()
                    .push(WriterCall::UserAttachments(attachment_ids.to_vec()));
            }
        }

        async fn on_prompt_sent(&self, text_blocks: &[&str]) {
            if self
                .hold_next_prompt_sent
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                self.prompt_sent_arrived.notify_one();
                self.release_prompt_sent.notified().await;
            }
            self.session_calls
                .lock()
                .unwrap()
                .push(SessionCall::PromptSent(
                    text_blocks.iter().map(|text| text.to_string()).collect(),
                ));
        }

        async fn on_session_info_update(&self, info: &SessionInfoUpdate) {
            self.session_calls
                .lock()
                .unwrap()
                .push(SessionCall::Info(info.clone()));
        }

        async fn record_tool_call(
            &self,
            tool_call_id: &str,
            _title: &str,
            _raw_input: Option<&serde_json::Value>,
        ) {
            self.calls
                .lock()
                .unwrap()
                .push(WriterCall::ToolCall(tool_call_id.to_string()));
        }

        async fn resume_interrupted_text(&self) {
            self.calls.lock().unwrap().push(WriterCall::Resume);
        }

        async fn update_tool_call_title(
            &self,
            _tool_call_id: &str,
            _title: Option<&str>,
            _raw_input: Option<&serde_json::Value>,
        ) {
        }

        async fn record_tool_result(&self, _tool_call_id: &str, _content: &str) {}

        async fn request_permission(
            &self,
            request: AcpPermissionRequest,
            cancel_token: CancellationToken,
        ) -> AcpPermissionDecision {
            self.calls
                .lock()
                .unwrap()
                .push(WriterCall::Permission(request.tool_call_id.clone()));
            if cancel_token.is_cancelled() {
                return AcpPermissionDecision::Cancelled;
            }
            if self
                .hold_next_permission
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                tokio::select! {
                    _ = cancel_token.cancelled() => {
                        self.calls
                            .lock()
                            .unwrap()
                            .push(WriterCall::PermissionCancelled(request.tool_call_id.clone()));
                        return AcpPermissionDecision::Cancelled;
                    }
                    _ = self.release_permission.notified() => {}
                }
            }
            autoapprove_permission_decision(&request)
        }

        async fn record_acp_event_metadata(&self, metadata: AcpEventMetadata) {
            self.calls
                .lock()
                .unwrap()
                .push(WriterCall::Event(RecordedMetadata {
                    event_kind: metadata.event_kind,
                    message_id: metadata.message_id,
                    origin: metadata.origin,
                }));
        }

        async fn record_tool_call_metadata(&self, metadata: AcpToolCallMetadata) {
            self.calls
                .lock()
                .unwrap()
                .push(WriterCall::ToolCallMetadata(RecordedMetadata {
                    event_kind: metadata.event_kind,
                    message_id: metadata.tool_call_id,
                    origin: metadata.origin,
                }));
        }
    }

    fn transcript_handler(writer: &Arc<TranscriptWriter>) -> AcpNotificationHandler {
        AcpNotificationHandler::new(writer.clone(), false, vec![], CancellationToken::new())
    }

    fn agent_text(message_id: Option<&str>, text: &str) -> SessionNotification {
        let mut chunk = ContentChunk::new(AcpContentBlock::Text(TextContent::new(text)));
        chunk.message_id = message_id.map(|id| id.to_string().into());
        SessionNotification::new("sess-1", SessionUpdate::AgentMessageChunk(chunk))
    }

    fn tool_call_notification(tool_call_id: &str) -> SessionNotification {
        SessionNotification::new(
            "sess-1",
            SessionUpdate::ToolCall(ToolCall::new(tool_call_id.to_string(), "Run tests")),
        )
    }

    async fn feed(handler: &AcpNotificationHandler, notification: SessionNotification) {
        handler
            .session_notification(notification)
            .await
            .expect("update should be accepted");
    }

    #[tokio::test]
    async fn continuation_is_a_separate_record_attributed_to_its_autonomous_cycle() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));

        feed(&handler, agent_text(Some("msg-1"), "starting the build")).await;
        handler.transition_to_background_holding().await;
        // The task that settled is what woke the model — the bridge's own
        // attribution for the cycle about to stream.
        feed_sdk_frame(
            &handler,
            serde_json::json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": "task-1",
                "status": "completed",
            }),
        )
        .await;
        feed(&handler, agent_text(Some("msg-2"), "the build passed")).await;

        // The turn's text is closed before the continuation's begins: two
        // records, never one.
        assert_eq!(
            writer.text_flow(),
            vec![
                WriterCall::Append("starting the build".to_string()),
                WriterCall::Finalize,
                WriterCall::Append("the build passed".to_string()),
            ]
        );

        let chunks = writer.chunk_metadata();
        assert_eq!(chunks.len(), 2);
        // The live turn is untagged and keeps its own id.
        assert_eq!(chunks[0].origin, None);
        assert_eq!(chunks[0].message_id.as_deref(), Some("msg-1"));
        // The continuation is tagged with the precise cycle kind and sits on
        // its own id boundary.
        assert_eq!(
            chunks[1].origin.as_deref(),
            Some(background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN)).as_str())
        );
        assert_eq!(chunks[1].message_id.as_deref(), Some("msg-2"));
    }

    #[tokio::test]
    async fn continuation_without_a_usable_chunk_id_gets_a_synthesized_boundary() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));

        feed(&handler, agent_text(Some("msg-1"), "kicked off the tests")).await;
        handler.transition_to_background_holding().await;
        // No raw frame named the cycle, and the provider sends no message id:
        // the phase alone is the attribution, and the boundary must be
        // invented — id-less chunks would otherwise coalesce into the turn's
        // own message.
        feed(&handler, agent_text(None, "tests are green")).await;
        feed(&handler, agent_text(None, " — 412 passed")).await;

        let chunks = writer.chunk_metadata();
        assert_eq!(chunks.len(), 3);
        assert_eq!(
            chunks[1].origin.as_deref(),
            Some(BACKGROUND_CONTINUATION_ORIGIN)
        );
        let synthesized = chunks[1]
            .message_id
            .clone()
            .expect("continuation text must carry a boundary id");
        assert!(
            synthesized.starts_with(CONTINUATION_MESSAGE_ID_PREFIX),
            "expected a synthesized boundary, got {synthesized}"
        );
        // Both chunks of the same continuation share the record's boundary.
        assert_eq!(chunks[2].message_id.as_deref(), Some(synthesized.as_str()));
        // One record: the boundary is closed once, not per chunk.
        assert_eq!(
            writer
                .text_flow()
                .iter()
                .filter(|call| **call == WriterCall::Finalize)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn a_continuation_chunk_reusing_the_turns_message_id_is_still_split_off() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));

        feed(&handler, agent_text(Some("msg-1"), "waiting on the shell")).await;
        handler.transition_to_background_holding().await;
        // A provider that keeps streaming under the finished turn's id must not
        // be allowed to extend that message.
        feed(&handler, agent_text(Some("msg-1"), "the shell finished")).await;

        let chunks = writer.chunk_metadata();
        let continuation_id = chunks[1]
            .message_id
            .clone()
            .expect("continuation text must carry a boundary id");
        assert_ne!(continuation_id, "msg-1");
        assert!(continuation_id.starts_with(CONTINUATION_MESSAGE_ID_PREFIX));
    }

    #[tokio::test]
    async fn a_new_prompt_during_the_hold_does_not_absorb_continuation_text() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));

        feed(&handler, agent_text(Some("msg-1"), "build running")).await;
        handler.transition_to_background_holding().await;
        feed(&handler, agent_text(Some("msg-2"), "build finished")).await;

        // The user prompts while the connection is still holding: the
        // continuation is closed before the new turn records anything.
        handler.transition_to_live().await;
        feed(&handler, agent_text(Some("msg-3"), "on it")).await;

        assert_eq!(
            writer.text_flow(),
            vec![
                WriterCall::Append("build running".to_string()),
                WriterCall::Finalize,
                WriterCall::Append("build finished".to_string()),
                WriterCall::Finalize,
                WriterCall::Append("on it".to_string()),
            ]
        );

        let chunks = writer.chunk_metadata();
        assert_eq!(chunks.len(), 3);
        assert_eq!(
            chunks[1].origin.as_deref(),
            Some(BACKGROUND_CONTINUATION_ORIGIN)
        );
        // The new turn is a live turn again: untagged, and on its own id.
        assert_eq!(chunks[2].origin, None);
        assert_eq!(chunks[2].message_id.as_deref(), Some("msg-3"));
    }

    #[tokio::test]
    async fn a_second_autonomous_cycle_gets_its_own_continuation_record() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));

        feed(&handler, agent_text(Some("msg-1"), "two shells running")).await;
        handler.transition_to_background_holding().await;
        feed(&handler, agent_text(Some("msg-2"), "shell A done")).await;
        feed(&handler, agent_text(Some("msg-3"), "shell B done")).await;

        assert_eq!(
            writer.text_flow(),
            vec![
                WriterCall::Append("two shells running".to_string()),
                WriterCall::Finalize,
                WriterCall::Append("shell A done".to_string()),
                WriterCall::Finalize,
                WriterCall::Append("shell B done".to_string()),
            ]
        );
        let chunks = writer.chunk_metadata();
        assert_eq!(chunks[1].message_id.as_deref(), Some("msg-2"));
        assert_eq!(chunks[2].message_id.as_deref(), Some("msg-3"));
        for chunk in &chunks[1..] {
            assert_eq!(
                chunk.origin.as_deref(),
                Some(BACKGROUND_CONTINUATION_ORIGIN)
            );
        }
    }

    #[tokio::test]
    async fn a_tool_call_mid_message_resumes_the_same_message() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));
        handler.response.lock().await.start_prompt("sess-1".into());

        // A background subagent's tool call lands while the parent is still
        // streaming msg-1: the message continues past it under the same id.
        feed(&handler, agent_text(Some("msg-1"), "The")).await;
        feed(&handler, tool_call_notification("subagent-grep")).await;
        feed(&handler, tool_call_notification("subagent-read")).await;
        feed(&handler, agent_text(Some("msg-1"), " search is back")).await;

        assert_eq!(
            writer.row_flow(),
            vec![
                WriterCall::Append("The".to_string()),
                WriterCall::ToolCall("subagent-grep".to_string()),
                WriterCall::ToolCall("subagent-read".to_string()),
                WriterCall::Resume,
                WriterCall::Append(" search is back".to_string()),
            ]
        );
        // The result certifies against the whole message, not the fragment
        // after the tool calls.
        assert_eq!(handler.response.lock().await.text, "The search is back");
    }

    #[tokio::test]
    async fn text_after_a_tool_call_under_another_id_is_a_new_message() {
        for (before, after) in [(Some("msg-1"), Some("msg-2")), (None, None)] {
            let writer = Arc::new(TranscriptWriter::default());
            let handler = Arc::new(transcript_handler(&writer).named("sess-1"));
            handler.response.lock().await.start_prompt("sess-1".into());

            feed(&handler, agent_text(before, "running the tests")).await;
            feed(&handler, tool_call_notification("call-1")).await;
            feed(&handler, agent_text(after, "they passed")).await;

            // Without a matching id the writer is never asked to resume, so
            // the tool call keeps closing the message as before.
            assert!(!writer.calls().contains(&WriterCall::Resume), "{before:?}");
            assert_eq!(handler.response.lock().await.text, "they passed");
        }
    }

    #[tokio::test]
    async fn a_settled_typed_task_names_the_continuation_it_wakes() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));
        handler.set_task_tracking_mode(TaskTrackingMode::Typed);

        feed(&handler, agent_text(Some("msg-1"), "starting the tests")).await;
        handler.transition_to_background_holding().await;
        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "task-1",
                "name": "Run the tests",
            }),
        )
        .await;
        // The settle is the wake: the typed edge names it, the raw frame
        // kinds the cycle that follows.
        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "task-1",
                "state": "completed",
            }),
        )
        .await;
        feed_sdk_frame(
            &handler,
            serde_json::json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": "task-1",
                "status": "completed",
            }),
        )
        .await;
        feed(&handler, agent_text(Some("msg-2"), "the tests passed")).await;

        let chunks = writer.chunk_metadata();
        assert_eq!(
            chunks.last().and_then(|chunk| chunk.origin.as_deref()),
            Some("background-continuation:task-notification:Run the tests")
        );
    }

    #[tokio::test]
    async fn an_unnamed_settle_does_not_inherit_an_earlier_tasks_name() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));
        handler.set_task_tracking_mode(TaskTrackingMode::Typed);

        feed(&handler, agent_text(Some("msg-1"), "two tasks running")).await;
        handler.transition_to_background_holding().await;
        for update in [
            serde_json::json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "task-1",
                "name": "Run the tests",
            }),
            serde_json::json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "task-2",
            }),
            serde_json::json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "task-1",
                "state": "completed",
            }),
            // The nameless task settles last: its (absent) name is what the
            // wake reports on now.
            serde_json::json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "task-2",
                "state": "completed",
            }),
        ] {
            feed_async_task_update(&handler, update).await;
        }
        feed_sdk_frame(
            &handler,
            serde_json::json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": "task-2",
                "status": "completed",
            }),
        )
        .await;
        feed(&handler, agent_text(Some("msg-2"), "both settled")).await;

        let chunks = writer.chunk_metadata();
        assert_eq!(
            chunks.last().and_then(|chunk| chunk.origin.as_deref()),
            Some(background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN)).as_str())
        );
    }

    #[tokio::test]
    async fn a_new_hold_does_not_inherit_the_previous_wake_name() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));
        handler.set_task_tracking_mode(TaskTrackingMode::Typed);

        feed(&handler, agent_text(Some("msg-1"), "first turn")).await;
        handler.transition_to_background_holding().await;
        // A named task settles during the first hold...
        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_spawned",
                "asyncTaskId": "task-1",
                "name": "Run the tests",
            }),
        )
        .await;
        feed_async_task_update(
            &handler,
            serde_json::json!({
                "sessionUpdate": "async_task_state_update",
                "asyncTaskId": "task-1",
                "state": "completed",
            }),
        )
        .await;

        // ...but the next hold starts with fresh evidence: a wake with no
        // settle of its own is kind-only, not the earlier task's name.
        handler.transition_to_live().await;
        feed(&handler, agent_text(Some("msg-2"), "second turn")).await;
        handler.transition_to_background_holding().await;
        feed_sdk_frame(
            &handler,
            serde_json::json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": "task-1",
                "status": "completed",
            }),
        )
        .await;
        feed(&handler, agent_text(Some("msg-3"), "woke again")).await;

        let chunks = writer.chunk_metadata();
        assert_eq!(
            chunks.last().and_then(|chunk| chunk.origin.as_deref()),
            Some(background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN)).as_str())
        );
    }

    #[tokio::test]
    async fn out_of_turn_tool_calls_are_attributed_to_the_continuation() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));

        feed(&handler, tool_call_notification("tc-live")).await;
        handler.transition_to_background_holding().await;
        feed(&handler, tool_call_notification("tc-continuation")).await;

        let tool_metadata: Vec<RecordedMetadata> = writer
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                WriterCall::ToolCallMetadata(metadata) => Some(metadata),
                _ => None,
            })
            .collect();
        assert_eq!(tool_metadata.len(), 2);
        assert_eq!(tool_metadata[0].origin, None);
        assert_eq!(
            tool_metadata[1].origin.as_deref(),
            Some(BACKGROUND_CONTINUATION_ORIGIN)
        );
    }

    #[tokio::test]
    async fn origin_evidence_does_not_leak_across_holds() {
        let writer = Arc::new(TranscriptWriter::default());
        let handler = Arc::new(transcript_handler(&writer).named("sess-1"));

        handler.transition_to_background_holding().await;
        feed_sdk_frame(
            &handler,
            serde_json::json!({
                "type": "assistant",
                "origin": { "kind": TASK_NOTIFICATION_ORIGIN },
            }),
        )
        .await;
        feed(&handler, agent_text(Some("msg-1"), "first cycle")).await;

        // A later hold must not inherit the previous one's evidence.
        handler.transition_to_live().await;
        feed(&handler, agent_text(Some("msg-2"), "next turn")).await;
        handler.transition_to_background_holding().await;
        feed(&handler, agent_text(Some("msg-3"), "second cycle")).await;

        let chunks = writer.chunk_metadata();
        assert_eq!(
            chunks[0].origin.as_deref(),
            Some(background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN)).as_str())
        );
        assert_eq!(
            chunks[2].origin.as_deref(),
            Some(BACKGROUND_CONTINUATION_ORIGIN)
        );
    }

    #[test]
    fn replay_keeps_a_continuation_separate_from_the_turn_it_followed() {
        // What the previous session persisted: the turn's message, then the
        // continuation on its own (here synthesized) boundary.
        let continuation_id = format!("{CONTINUATION_MESSAGE_ID_PREFIX}7");
        let mut buffer = ReplayBuffer::new(vec![
            ReplayBoundary {
                role: "assistant".to_string(),
                content: "build running".to_string(),
                acp_message_id: Some("msg-1".to_string()),
                acp_tool_call_id: None,
                acp_tool_status: None,
            },
            ReplayBoundary {
                role: "assistant".to_string(),
                content: "build finished".to_string(),
                acp_message_id: Some(continuation_id.clone()),
                acp_tool_call_id: None,
                acp_tool_status: None,
            },
        ]);

        // On resume the agent replays both messages. The distinct ids keep them
        // matched one-for-one instead of collapsing into a single boundary.
        assert!(!buffer.push_text_chunk("assistant", Some("msg-1"), "build running"));
        assert_eq!(buffer.match_cursor, 0);
        assert!(!buffer.push_text_chunk("assistant", Some(&continuation_id), "build finished"));
        assert_eq!(
            buffer.match_cursor, 1,
            "the turn's message must match on its own before the continuation's"
        );
        assert!(buffer.finalize_current());
        assert_eq!(buffer.match_cursor, 2);
    }

    // =========================================================================
    // Out-of-turn permission requests (claude-agent-acp#851)
    // =========================================================================

    /// Writer that captures the permission requests it is asked to resolve, and
    /// answers them however the test says — including "never", to prove nothing
    /// blocks on it.
    struct PermissionWriter {
        requests: Mutex<Vec<AcpPermissionRequest>>,
        behavior: PermissionWriterBehavior,
    }

    enum PermissionWriterBehavior {
        /// Answer immediately with this decision.
        Answer(AcpPermissionDecision),
        /// Never answer — a client that cannot resolve the request (nobody is
        /// watching, or the id means nothing to its UI).
        Hang,
        /// Fail the test if asked at all.
        Unreachable,
    }

    impl PermissionWriter {
        fn new(behavior: PermissionWriterBehavior) -> Arc<Self> {
            Arc::new(Self {
                requests: Mutex::new(Vec::new()),
                behavior,
            })
        }

        fn requests(&self) -> Vec<AcpPermissionRequest> {
            self.requests.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl MessageWriter for PermissionWriter {
        async fn append_text(&self, _text: &str) {}

        async fn finalize(&self) {}

        async fn record_tool_call(
            &self,
            _tool_call_id: &str,
            _title: &str,
            _raw_input: Option<&serde_json::Value>,
        ) {
        }

        async fn update_tool_call_title(
            &self,
            _tool_call_id: &str,
            _title: Option<&str>,
            _raw_input: Option<&serde_json::Value>,
        ) {
        }

        async fn record_tool_result(&self, _tool_call_id: &str, _content: &str) {}

        async fn request_permission(
            &self,
            request: AcpPermissionRequest,
            _cancel_token: CancellationToken,
        ) -> AcpPermissionDecision {
            self.requests.lock().unwrap().push(request);
            match &self.behavior {
                PermissionWriterBehavior::Answer(decision) => decision.clone(),
                PermissionWriterBehavior::Hang => std::future::pending().await,
                PermissionWriterBehavior::Unreachable => {
                    panic!("the writer must not be asked to resolve this request")
                }
            }
        }
    }

    fn permission_request(tool_call_id: &str) -> RequestPermissionRequest {
        RequestPermissionRequest::new(
            "sess-1",
            ToolCallUpdate::new(
                tool_call_id.to_string(),
                ToolCallUpdateFields::new().title("Run tests"),
            ),
            vec![
                PermissionOption::new("allow-once", "Allow once", PermissionOptionKind::AllowOnce),
                PermissionOption::new("reject-once", "Deny", PermissionOptionKind::RejectOnce),
            ],
        )
    }

    /// Room for the announcement grace window plus scheduling slack, without
    /// letting a wedged request hang the suite.
    const PERMISSION_TIMEOUT: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn out_of_turn_permission_request_is_attributed_to_the_continuation() {
        let writer = PermissionWriter::new(PermissionWriterBehavior::Answer(
            AcpPermissionDecision::Selected {
                option_id: "allow-once".to_string(),
            },
        ));
        let handler = Arc::new(
            AcpNotificationHandler::new(writer.clone(), false, vec![], CancellationToken::new())
                .named("sess-1"),
        );

        // A live turn's request carries no attribution.
        feed(&handler, tool_call_notification("tc-live")).await;
        handler
            .request_permission(permission_request("tc-live"))
            .await
            .expect("in-turn request should be answered");

        handler.transition_to_background_holding().await;
        feed_sdk_frame(
            &handler,
            serde_json::json!({
                "type": "system",
                "subtype": "task_notification",
                "task_id": "task-1",
            }),
        )
        .await;
        feed(&handler, tool_call_notification("tc-continuation")).await;
        handler
            .request_permission(permission_request("tc-continuation"))
            .await
            .expect("out-of-turn request should be answered");

        let requests = writer.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].origin, None);
        assert_eq!(
            requests[1].origin.as_deref(),
            Some(background_continuation_origin(Some(TASK_NOTIFICATION_ORIGIN)).as_str()),
            "a request during the hold belongs to the continuation, not the finished turn"
        );
    }

    #[tokio::test]
    async fn unannounced_out_of_turn_permission_id_is_answered_defensively() {
        // The client can never resolve this one — exactly the #851 deadlock, if
        // the request were dispatched and awaited.
        let writer = PermissionWriter::new(PermissionWriterBehavior::Hang);
        let handler = Arc::new(
            AcpNotificationHandler::new(writer.clone(), false, vec![], CancellationToken::new())
                .named("sess-1"),
        );
        handler.transition_to_background_holding().await;

        let response = tokio::time::timeout(
            PERMISSION_TIMEOUT,
            handler.request_permission(permission_request("tc-never-announced")),
        )
        .await
        .expect("an uncorrelatable id must never block the agent")
        .expect("the request should be answered");

        assert_eq!(
            response,
            permission_response_for_decision(AcpPermissionDecision::Selected {
                option_id: "reject-once".to_string()
            })
        );
        assert!(
            writer.requests().is_empty(),
            "an uncorrelatable id must not be dispatched to the client at all"
        );
    }

    #[tokio::test]
    async fn an_announced_out_of_turn_id_is_still_presented() {
        // Same shape as the desync test, but the tool call *was* announced: the
        // defense must not swallow legitimate continuation requests.
        let writer = PermissionWriter::new(PermissionWriterBehavior::Answer(
            AcpPermissionDecision::Selected {
                option_id: "allow-once".to_string(),
            },
        ));
        let handler = Arc::new(
            AcpNotificationHandler::new(writer.clone(), false, vec![], CancellationToken::new())
                .named("sess-1"),
        );
        handler.transition_to_background_holding().await;
        feed(&handler, tool_call_notification("tc-announced")).await;

        let response = tokio::time::timeout(
            PERMISSION_TIMEOUT,
            handler.request_permission(permission_request("tc-announced")),
        )
        .await
        .expect("an announced request should resolve promptly")
        .expect("the request should be answered");

        assert_eq!(
            response,
            permission_response_for_decision(AcpPermissionDecision::Selected {
                option_id: "allow-once".to_string()
            })
        );
        assert_eq!(writer.requests().len(), 1);
    }

    #[tokio::test]
    async fn an_announcement_still_in_flight_is_waited_out() {
        // The `tool_call` update and the permission request are separate frames;
        // a reordered announcement must not be mistaken for the #851 desync.
        let writer = PermissionWriter::new(PermissionWriterBehavior::Answer(
            AcpPermissionDecision::Selected {
                option_id: "allow-once".to_string(),
            },
        ));
        let handler = Arc::new(
            AcpNotificationHandler::new(writer.clone(), false, vec![], CancellationToken::new())
                .named("sess-1"),
        );
        handler.transition_to_background_holding().await;

        let announcing = {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                tokio::time::sleep(PERMISSION_ANNOUNCEMENT_GRACE / 5).await;
                feed(&handler, tool_call_notification("tc-late")).await;
            })
        };
        let response = tokio::time::timeout(
            PERMISSION_TIMEOUT,
            handler.request_permission(permission_request("tc-late")),
        )
        .await
        .expect("the grace window should cover a late announcement")
        .expect("the request should be answered");
        announcing.await.expect("announcement task should finish");

        assert_eq!(
            response,
            permission_response_for_decision(AcpPermissionDecision::Selected {
                option_id: "allow-once".to_string()
            })
        );
    }

    #[tokio::test]
    async fn a_duplicate_permission_id_is_answered_defensively_while_the_first_is_pending() {
        let writer = PermissionWriter::new(PermissionWriterBehavior::Hang);
        let handler = Arc::new(
            AcpNotificationHandler::new(writer.clone(), false, vec![], CancellationToken::new())
                .named("sess-1"),
        );
        feed(&handler, tool_call_notification("tc-dup")).await;

        // The first request is outstanding (the client is still deciding)...
        let first = {
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                handler
                    .request_permission(permission_request("tc-dup"))
                    .await
            })
        };
        // ...so a second request for the same id cannot be a queue: it is a
        // desync, and answering it is the only way not to wedge the agent.
        let mut second = None;
        for _ in 0..50 {
            if writer.requests().len() == 1 {
                second = Some(
                    tokio::time::timeout(
                        PERMISSION_TIMEOUT,
                        handler.request_permission(permission_request("tc-dup")),
                    )
                    .await
                    .expect("a duplicate id must never block")
                    .expect("the duplicate should be answered"),
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let second = second.expect("the first request should have reached the writer");

        assert_eq!(
            second,
            permission_response_for_decision(AcpPermissionDecision::Selected {
                option_id: "reject-once".to_string()
            })
        );
        assert_eq!(
            writer.requests().len(),
            1,
            "the duplicate must not be dispatched on top of the pending request"
        );
        first.abort();
    }

    #[tokio::test]
    async fn out_of_turn_policies_resolve_without_prompting() {
        for (policy, expected) in [
            (
                OutOfTurnPermissionPolicy::AutoAllow,
                AcpPermissionDecision::Selected {
                    option_id: "allow-once".to_string(),
                },
            ),
            (
                OutOfTurnPermissionPolicy::AutoDeny,
                AcpPermissionDecision::Selected {
                    option_id: "reject-once".to_string(),
                },
            ),
        ] {
            // An unattended session must never wait on a decision nobody is
            // there to make, so the writer is never asked.
            let writer = PermissionWriter::new(PermissionWriterBehavior::Unreachable);
            let handler = Arc::new(
                AcpNotificationHandler::new(
                    writer.clone(),
                    false,
                    vec![],
                    CancellationToken::new(),
                )
                .named("sess-1")
                .with_out_of_turn_permissions(policy),
            );
            handler.transition_to_background_holding().await;
            feed(&handler, tool_call_notification("tc-auto")).await;

            let response = tokio::time::timeout(
                PERMISSION_TIMEOUT,
                handler.request_permission(permission_request("tc-auto")),
            )
            .await
            .unwrap_or_else(|_| panic!("{policy:?} should resolve immediately"))
            .expect("the request should be answered");

            assert_eq!(response, permission_response_for_decision(expected));
            assert!(writer.requests().is_empty());
        }
    }

    #[tokio::test]
    async fn in_turn_permission_requests_keep_their_existing_path() {
        // The desync defense is scoped to the out-of-turn window: an in-turn
        // request for a tool call we never saw announced is still presented,
        // exactly as before this change.
        let writer = PermissionWriter::new(PermissionWriterBehavior::Answer(
            AcpPermissionDecision::Selected {
                option_id: "allow-once".to_string(),
            },
        ));
        let handler = Arc::new(
            AcpNotificationHandler::new(writer.clone(), false, vec![], CancellationToken::new())
                .named("sess-1"),
        );

        let response = tokio::time::timeout(
            PERMISSION_TIMEOUT,
            handler.request_permission(permission_request("tc-unannounced")),
        )
        .await
        .expect("an in-turn request should not be delayed")
        .expect("the request should be answered");

        assert_eq!(
            response,
            permission_response_for_decision(AcpPermissionDecision::Selected {
                option_id: "allow-once".to_string()
            })
        );
        let requests = writer.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].origin, None);
    }

    #[test]
    fn the_defensive_decision_rejects_and_never_approves() {
        // Prefers an explicit rejection option…
        assert_eq!(
            defensive_permission_decision(&acp_permission_request(vec![
                acp_permission_option(
                    "allow-once",
                    "Allow once",
                    AcpPermissionOptionKind::AllowOnce
                ),
                acp_permission_option("reject-once", "Deny", AcpPermissionOptionKind::RejectOnce),
            ])),
            AcpPermissionDecision::Selected {
                option_id: "reject-once".to_string()
            }
        );
        // …and falls back to cancelling rather than picking an unknown option,
        // which could be an approval in disguise.
        assert_eq!(
            defensive_permission_decision(&acp_permission_request(vec![
                acp_permission_option(
                    "allow-once",
                    "Allow once",
                    AcpPermissionOptionKind::AllowOnce
                ),
                acp_permission_option("proceed", "Proceed", AcpPermissionOptionKind::Unknown),
            ])),
            AcpPermissionDecision::Cancelled
        );
        assert_eq!(
            defensive_permission_decision(&acp_permission_request(vec![])),
            AcpPermissionDecision::Cancelled
        );
    }
}
