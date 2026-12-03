//! ACP Client - Full-featured client for Agent Client Protocol (ACP)
//!
//! This library provides comprehensive ACP support including:
//! - Agent discovery and binary lookup
//! - Full session management with history restoration
//! - Streaming events (text, tool calls, updates)
//! - Permission handling
//! - Remote workspace support (via Blox)
//! - Cancellation and graceful shutdown
//!
//! # Architecture
//!
//! The library provides two main interfaces:
//!
//! 1. **High-level driver interface** (`AcpDriver`) - For applications that need
//!    full session orchestration, streaming, and database integration
//! 2. **Simple one-shot interface** (`run_acp_prompt`) - For simple prompting
//!    without session management

pub mod agent_reaper;
mod driver;
mod simple;
mod types;

// Re-export the main API
pub use agent_client_protocol::schema::v1::{
    ConfigOptionUpdate, EnvVariable, McpServer, McpServerHttp, McpServerSse, McpServerStdio,
    SessionConfigOption, SessionConfigOptionCategory, SessionInfoUpdate,
    SessionModeState as SessionModelState, StopReason,
};
pub use driver::sched_state::{current as current_sched_state, SchedState};
pub use driver::{
    agent_output_recorded, autoapprove_permission_decision, background_continuation_origin,
    carry_config_value_hint, integration_session_mode, is_config_selection_unavailable_error,
    is_missing_mcp_transport_error, is_remote_agent_detached_error, is_remote_agent_lost_error,
    is_remote_session_cut_off_error, is_transport_loss_error,
    labeled_background_continuation_origin, recording_shows_held_work, session_reload_settle_time,
    sole_config_value_family_match_in, strip_code_fences, strip_config_value_hint,
    AcpAuthenticationSelection, AcpDriver, AcpEventMetadata, AcpInitializeMetadata,
    AcpPermissionDecision, AcpPermissionOption, AcpPermissionOptionKind, AcpPermissionRequest,
    AcpSessionConfigOptionSelection, AcpToolCallMetadata, AgentDriver, AgentProcessEvent,
    AgentProcessObserver, AgentRunOutcome, AsyncTaskStopHandle, AttachOutcome, AttachedSession,
    BackgroundHoldConfig, BackgroundHoldObserver, BackgroundHoldStatus, BackgroundHoldTask,
    BasicMessageWriter, CancelOutcome, DetachHandle, LatestPrompt, MessageWriter,
    OutOfTurnPermissionPolicy, PromptImage, ReattachTurn, RecordedTurn, RemoteProcess,
    RemoteProcessStatus, ReplayBoundary, SessionConnection, SessionLifetime, SessionSettleReason,
    SessionSettled, SetupFailure, SetupGate, SteerError, SteerOutcome, Store, TransportLoss,
    TransportLossPhase, TurnControlHandle, TurnResult, BACKGROUND_CONTINUATION_ORIGIN,
    INTERRUPT_ACK_TIMEOUT,
};
pub use simple::{run_acp_prompt, run_acp_prompt_with_interpreter_env_snapshot};
pub use types::{
    discover_providers, find_acp_agent, find_acp_agent_by_id, find_command, known_agent_commands,
    set_bundled_tools_dir, supports_independent_sessions, AcpAgent, AcpProviderInfo,
};
