//! Release lock API types (Batch 1 PR-1).

use aionui_common::TimestampMs;
use serde::{Deserialize, Serialize};

/// Category of an agent-initiated action intercepted by the release lock.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseLockActionKind {
    Push,
    Merge,
    Publish,
    OutboundMessage,
    PrCreate,
    Deploy,
}

impl ReleaseLockActionKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Merge => "merge",
            Self::Publish => "publish",
            Self::OutboundMessage => "outbound_message",
            Self::PrCreate => "pr_create",
            Self::Deploy => "deploy",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "push" => Self::Push,
            "merge" => Self::Merge,
            "publish" => Self::Publish,
            "outbound_message" => Self::OutboundMessage,
            "pr_create" => Self::PrCreate,
            "deploy" => Self::Deploy,
            _ => return None,
        })
    }
}

/// Resolution state recorded on a release lock event.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseLockDecision {
    Blocked,
    AllowedByUser,
    AllowedByExplicitRequest,
    Denied,
}

impl ReleaseLockDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::AllowedByUser => "allowed_by_user",
            Self::AllowedByExplicitRequest => "allowed_by_explicit_request",
            Self::Denied => "denied",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "blocked" => Self::Blocked,
            "allowed_by_user" => Self::AllowedByUser,
            "allowed_by_explicit_request" => Self::AllowedByExplicitRequest,
            "denied" => Self::Denied,
            _ => return None,
        })
    }
}

/// Honest per-backend support level for command/tool interception.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseLockBackendSupport {
    /// Backend exposes classifiable tool/command payloads before execution.
    Supported,
    /// Backend exposes classifiable payloads only in non-bypass permission modes.
    ModeDependent,
    /// Backend does not expose classifiable command text before execution.
    Unsupported,
}

/// Honest capability report so the UI never fakes protection on unsupported backends.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseLockCapability {
    pub backend: String,
    pub support: ReleaseLockBackendSupport,
    pub note: String,
}

/// One persisted release lock interception / decision event.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseLockEventResponse {
    pub id: String,
    pub conversation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_id: Option<String>,
    pub backend: String,
    pub action_kind: ReleaseLockActionKind,
    pub command_digest: String,
    pub matched_rule: String,
    pub decision: ReleaseLockDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_message_id: Option<String>,
    pub created_at: TimestampMs,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<TimestampMs>,
}

/// Embedded summary attached to conversation and task detail responses.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseLockSummary {
    pub enabled: bool,
    pub capability: ReleaseLockCapability,
    pub pending_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_events: Vec<ReleaseLockEventResponse>,
}
