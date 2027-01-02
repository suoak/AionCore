#![warn(clippy::disallowed_types)]

//! Conversation and message CRUD with streaming relay and event emission.
mod acp_error_recovery;
mod agent_health_policy;
mod approval_audit;
mod background_stream;
pub mod board;
mod context_breakdown;
mod convert;
pub mod delegation;
pub mod error;
mod inbox;
mod journal_compaction;
mod journal_fork;
mod journal_seed;
mod journal_transcript;
pub(crate) mod message_cursor;
mod message_persistence;
mod model_visible;
pub mod orchestration;
pub mod release_lock;
pub mod remote_approval;
pub mod response_middleware;
pub mod routes;
pub mod routes_aux;
mod runtime_completion;
pub mod runtime_create;
mod runtime_persistence;
pub mod runtime_routes;
pub mod runtime_state;
pub mod service;
mod service_ops;
pub(crate) mod session_context;
pub mod session_mentions;
pub mod skill_resolver;
pub mod skill_snapshot;
mod startup_recovery;
pub mod state;
mod stream_persistence;
pub mod stream_relay;
pub mod task_flow;
pub mod task_options;
mod task_review_file;
mod task_review_xlsx;
mod task_trace;
#[cfg(test)]
mod test_log_capture;
mod tool_event_pipeline;
mod trace_redaction;
mod trajectory_projection;
mod turn_continuation_policy;
mod turn_orchestrator;
mod turn_recovery_policy;
mod usage_ledger;
pub mod worktree_binding;

pub use convert::row_to_response_with_extra;
pub use error::ConversationError;
pub use inbox::{INBOX_PUSH_KINDS, InboxPushHook, TaskApprovalDecider};
pub use response_middleware::{MessageMiddleware, MiddlewareResult, strip_think_tags};
pub use routes::conversation_routes;
pub use routes_aux::conversation_ops_routes;
pub use runtime_create::ConversationCreateError;
pub use runtime_routes::{ConversationRuntimeRouterState, conversation_runtime_routes};
pub use service::is_temp_session_workspace;
pub use service::{
    ConversationAgentTurnOutcome, ConversationAgentTurnRequest, ConversationAgentTurnStarted,
    ConversationAgentTurnStartedCallback, ConversationAgentTurnStatus, ConversationService,
    RecordTaskContextSnapshotRequest,
};
pub use state::ConversationRouterState;
pub use usage_ledger::load_aionrs_context_usage;
pub use worktree_binding::{
    IWorktreeBinding, KeptWorkItemWorktree, WORKTREE_BINDING_EXTRA_KEYS, WorktreeBindingError, WorktreeBindingTarget,
};

#[cfg(test)]
#[path = "service_test.rs"]
mod service_test;
