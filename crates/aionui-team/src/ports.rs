use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use aionui_api_types::{ConversationRuntimeSummary, TeamRunTargetRole};
use aionui_common::ResolvedBackendCapabilities;
use async_trait::async_trait;

use crate::error::TeamError;

/// Resolves Team tool capability without exposing backend-specific descriptors
/// or persisted handshake shapes to the Team domain.
#[async_trait]
pub trait TeamToolCapabilityPort: Send + Sync {
    async fn resolve(
        &self,
        user_id: &str,
        backend: &str,
        agent_id: Option<&str>,
    ) -> Result<ResolvedBackendCapabilities, TeamError>;
}

/// Safe default for test-only/service construction that does not inject the
/// composition resolver: unknown backends retain the CLI fallback.
pub struct UnknownTeamToolCapabilityPort;

#[async_trait]
impl TeamToolCapabilityPort for UnknownTeamToolCapabilityPort {
    async fn resolve(
        &self,
        _user_id: &str,
        _backend: &str,
        _agent_id: Option<&str>,
    ) -> Result<ResolvedBackendCapabilities, TeamError> {
        Ok(ResolvedBackendCapabilities {
            cli_fallback: true,
            ..Default::default()
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamConversationBindingLookup {
    pub conversation_id: String,
    pub user_id: String,
    pub team_id: Option<String>,
    pub slot_id: Option<String>,
    pub role: Option<String>,
}

#[async_trait]
pub trait TeamConversationLookupPort: Send + Sync {
    async fn lookup_team_binding_by_conversation(
        &self,
        conversation_id: &str,
    ) -> Result<Option<TeamConversationBindingLookup>, TeamError>;
}

/// Which tier of the recognition degradation chain produced a slash catalog.
/// All three point at the same `capabilities().slash_commands` source; they
/// differ only in freshness/liveness (see the fix spec §8-1 degradation chain).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCatalogSource {
    /// Read from a live backend session's current capabilities.
    Live,
    /// Read from the persisted `agent_metadata.available_commands` snapshot.
    Cached,
    /// Read from a static backend catalog (e.g. codex builtin commands).
    Static,
}

impl SlashCatalogSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Cached => "cached",
            Self::Static => "static",
        }
    }
}

/// Result of asking whether a user message is a native backend slash command.
///
/// Carries the source tag (not a bare `bool`) so the team layer can emit the
/// structured recognition log required by the fix spec (§14/AC11) while staying
/// backend-agnostic — it only consumes this enum, never a concrete backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommandRecognition {
    /// `content` is a single command this member's backend advertises. `command`
    /// is the name without the leading `/`.
    Recognized {
        command: String,
        source: SlashCatalogSource,
    },
    /// Leading `/` with a non-empty name, but the name is not in the advertised
    /// catalog → ordinary body text (§14 debug: `not_in_catalog`).
    NotInCatalog { name: String },
    /// Leading `/` with a non-empty name, but the catalog RESOLVED to an EMPTY
    /// list (e.g. a live backend returned no commands). Distinct from
    /// `NotInCatalog` (a populated catalog that simply lacks this name): an empty
    /// catalog is an anomaly that silently disables every team command, so it is
    /// surfaced separately and logged at `warn` (§14 warn: `catalog_empty`).
    /// Still falls back to the wrapped wake turn (zero regression).
    CatalogEmpty { name: String },
    /// Leading `/` with a non-empty name, but the catalog could not be resolved
    /// (degradation chain exhausted) → fall back to the wrapped wake turn
    /// (§14 warn: `catalog_unavailable`).
    CatalogUnavailable { name: String },
    /// First character is not `/` (leading whitespace included) or the name is
    /// empty → not a command at all.
    NotCommand,
}

/// Recognizes whether a raw user message is a native backend slash command for a
/// given conversation. Backend-agnostic contract owned by the team layer; the
/// composition layer supplies an implementation that consults the backend's
/// self-advertised command catalog (live → cached → static degradation chain).
#[async_trait]
pub trait NativeSlashCommandPort: Send + Sync {
    async fn recognize(&self, conversation_id: &str, content: &str) -> SlashCommandRecognition;
}

/// No-op recognizer: every message is `NotCommand`, so team behaviour is
/// byte-identical to the pre-fix wrapped-wake path. Used as the default when no
/// composition-layer recognizer is wired (e.g. unit tests that don't exercise
/// command recognition).
pub struct NoopNativeSlashCommandPort;

#[async_trait]
impl NativeSlashCommandPort for NoopNativeSlashCommandPort {
    async fn recognize(&self, _conversation_id: &str, _content: &str) -> SlashCommandRecognition {
        SlashCommandRecognition::NotCommand
    }
}

#[async_trait]
pub trait TeamAssistantCatalogPort: Send + Sync {
    async fn list_team_selectable_assistants(&self, user_id: &str)
    -> Result<Vec<TeamAssistantCatalogEntry>, TeamError>;

    async fn resolve_team_selectable_assistant(
        &self,
        user_id: &str,
        assistant_id: &str,
    ) -> Result<Option<TeamAssistantCatalogEntry>, TeamError> {
        Ok(self
            .list_team_selectable_assistants(user_id)
            .await?
            .into_iter()
            .find(|assistant| assistant.assistant_id == assistant_id))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamAssistantCatalogEntry {
    pub assistant_id: String,
    pub name: String,
    pub backend: String,
    pub description: String,
    pub skills: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentTurnSource {
    Mailbox {
        unread_message_ids: Vec<String>,
        unread_count: usize,
    },
}

#[derive(Clone)]
pub struct AgentTurnRequest {
    pub team_run_id: Option<String>,
    pub team_id: String,
    pub slot_id: String,
    pub role: TeamRunTargetRole,
    pub conversation_id: String,
    pub user_id: String,
    pub content: String,
    pub files: Vec<String>,
    pub source: AgentTurnSource,
    pub on_started: Option<AgentTurnStartedCallback>,
}

impl fmt::Debug for AgentTurnRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AgentTurnRequest")
            .field("team_run_id", &self.team_run_id)
            .field("team_id", &self.team_id)
            .field("slot_id", &self.slot_id)
            .field("role", &self.role)
            .field("conversation_id", &self.conversation_id)
            .field("user_id", &self.user_id)
            .field("files", &self.files)
            .field("source", &self.source)
            .field("has_on_started", &self.on_started.is_some())
            .finish_non_exhaustive()
    }
}

pub type AgentTurnStartedCallback =
    Arc<dyn Fn(AgentTurnStarted) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTurnStarted {
    pub team_run_id: Option<String>,
    pub slot_id: String,
    pub role: TeamRunTargetRole,
    pub conversation_id: String,
    pub turn_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTurnStatus {
    Completed,
    Failed,
    Skipped,
}

impl AgentTurnStatus {
    pub fn is_success(self) -> bool {
        matches!(self, Self::Completed)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentTurnDiagnostics {
    pub error_code: Option<aionui_api_types::AgentErrorCode>,
    pub error_message: Option<String>,
    pub truncated_max_tokens: bool,
    pub produced_actionable_output: bool,
    /// True when the turn overflowed its context window, the backend compacted
    /// the conversation, and the original content was replayed successfully.
    pub compacted_and_replayed: bool,
}

#[derive(Debug, Clone)]
pub struct AgentTurnOutcome {
    pub conversation_id: String,
    pub turn_id: String,
    pub status: AgentTurnStatus,
    pub runtime: Option<ConversationRuntimeSummary>,
    pub diagnostics: AgentTurnDiagnostics,
}

#[derive(Debug, thiserror::Error)]
pub enum AgentTurnExecutionError {
    #[error("agent turn skipped: {reason}")]
    Skipped { reason: String },
    #[error("agent turn failed: {reason}")]
    Failed { reason: String },
}

#[async_trait]
pub trait AgentTurnExecutionPort: Send + Sync {
    async fn run_agent_turn(&self, request: AgentTurnRequest) -> Result<AgentTurnOutcome, AgentTurnExecutionError>;

    /// Reset the underlying backend session context for host-side continuation
    /// (e.g. a non-compactable team leader recovering from `ContextTooLarge`).
    ///
    /// Returns `Ok(true)` when the backend session was cleanly reset and is ready
    /// for a fresh continuation turn; `Ok(false)` when reset is unsupported.
    async fn reset_session_context(
        &self,
        _user_id: &str,
        _conversation_id: &str,
    ) -> Result<bool, AgentTurnExecutionError> {
        Ok(false)
    }
}

#[async_trait]
pub trait AgentTurnCancellationPort: Send + Sync {
    async fn cancel_agent_turn(
        &self,
        user_id: &str,
        conversation_id: &str,
        turn_id: &str,
    ) -> Result<(), AgentTurnExecutionError>;
}

/// M8 E7-5: write Leader round evaluations onto the linked E6 work-item timeline.
/// Implemented by the composition layer over `ConversationService` (this crate
/// does not depend on `aionui-conversation`).
#[async_trait]
pub trait BoardWorkItemTimelinePort: Send + Sync {
    /// Append `task_comments(kind=comment, author_kind=agent)` for a work item.
    /// Callers treat failures as best-effort (log + continue the turn).
    async fn append_leader_eval_comment(
        &self,
        user_id: &str,
        work_item_id: &str,
        author_agent_id: &str,
        body: &str,
    ) -> Result<(), TeamError>;
}

/// Default no-op for tests / construction without the board wired.
pub struct NoopBoardWorkItemTimelinePort;

#[async_trait]
impl BoardWorkItemTimelinePort for NoopBoardWorkItemTimelinePort {
    async fn append_leader_eval_comment(
        &self,
        _user_id: &str,
        _work_item_id: &str,
        _author_agent_id: &str,
        _body: &str,
    ) -> Result<(), TeamError> {
        Ok(())
    }
}

/// M8 Q12: why the work item's shared worktree could not be provided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SquadWorktreeError {
    /// The caller-named source (`repo_path`) is unusable (not a git
    /// repository, missing, ...). Maps to 400.
    InvalidSource(String),
    /// Creating / reconciling the worktree failed. Maps to 500.
    Failed(String),
}

impl fmt::Display for SquadWorktreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSource(m) => write!(f, "invalid worktree source: {m}"),
            Self::Failed(m) => write!(f, "worktree failed: {m}"),
        }
    }
}

/// M8 Q12: one shared managed worktree per work item, implemented by the
/// composition layer over `aionui-worktree` (this crate must not depend on
/// it). `Ok(None)` = no git source, keep the plain shared workspace.
#[async_trait]
pub trait SquadWorkItemWorktreePort: Send + Sync {
    async fn ensure(
        &self,
        user_id: &str,
        work_item_id: &str,
        repo_path: Option<&str>,
        workspace: Option<&str>,
    ) -> Result<Option<aionui_api_types::SquadWorkItemWorktree>, SquadWorktreeError>;
}

/// Input for provisioning a task-board work item directly from a runnable
/// enterprise Squad workflow blueprint launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SquadWorkItemProvisionRequest {
    pub title: String,
    pub objective: String,
    pub squad_template_id: String,
    pub leader_backend: String,
    pub project_id: Option<String>,
    pub repo_path: Option<String>,
}

/// Provisions an E6 task-board work item in `todo` assigned to a Squad
/// template, implemented by the composition layer over `ConversationService`
/// (this crate must not depend on `aionui-conversation`).
#[async_trait]
pub trait SquadWorkItemProvisionPort: Send + Sync {
    async fn create_and_assign_to_squad(
        &self,
        user_id: &str,
        request: SquadWorkItemProvisionRequest,
    ) -> Result<String, TeamError>;
}

/// Reads the latest context usage Core persisted for a conversation
/// (`acp_session.session_config.runtime.context_usage`, `{used, size, ...}`).
/// Used by the leader's proactive compaction check. Implemented by the
/// composition layer over the ACP session repository.
#[async_trait]
pub trait ConversationContextUsagePort: Send + Sync {
    /// `Ok(None)` when no usage has been recorded for the conversation.
    async fn load_context_usage(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<serde_json::Value>, TeamError>;

    /// The conversation's currently persisted model id
    /// (`acp_session.session_config.runtime.current_model_id`), when known.
    /// Used only to resolve a catalog window when the usage snapshot has none.
    async fn load_current_model_id(&self, _user_id: &str, _conversation_id: &str) -> Result<Option<String>, TeamError> {
        Ok(None)
    }
}
