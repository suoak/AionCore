use serde::{Deserialize, Serialize};

use crate::context::ContextSnapshot;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum ToolCapability {
    FilesystemRead,
    FilesystemWrite,
    ShellReadonly,
    ShellExecute,
    GitRead,
    GitWrite,
    McpRead,
    McpWrite,
    KnowledgeRead,
    NetworkInternal,
    NetworkExternal,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecisionKind {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PolicyDecision {
    pub decision: PolicyDecisionKind,
    pub reason: String,
    pub rule_id: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlanningIsolationLevel {
    Guaranteed,
    BestEffort,
    Unsupported,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentIntegrationMode {
    NativeSandbox,
    NativePermissionMode,
    GenericAcp,
    InProcessToolRegistry,
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanningIsolationResponse {
    pub level: PlanningIsolationLevel,
    pub integration_mode: AgentIntegrationMode,
    pub automatic_planning_enabled: bool,
    pub reason: String,
    pub evidence: Vec<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskSessionMode {
    Agent,
    Plan,
    Goal,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskSessionStatus {
    Draft,
    Ready,
    Running,
    WaitingApproval,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeBindingState {
    Bound,
    NotResumable,
    ResumeFailed,
    RevalidationRequired,
    Unavailable,
    Broken,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeBindingResponse {
    pub runtime_type: String,
    pub integration_mode: String,
    pub runtime_session_id: String,
    pub state: RuntimeBindingState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_generation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_observed_at: Option<i64>,
}

impl TaskSessionStatus {
    pub fn can_transition_to(self, next: Self) -> bool {
        if self == next {
            return true;
        }
        match self {
            Self::Draft => matches!(next, Self::Ready | Self::Cancelled),
            Self::Ready => matches!(next, Self::Running | Self::Paused | Self::Cancelled),
            Self::Running => matches!(
                next,
                Self::WaitingApproval | Self::Paused | Self::Completed | Self::Failed | Self::Cancelled
            ),
            Self::WaitingApproval => matches!(
                next,
                Self::Ready | Self::Running | Self::Paused | Self::Completed | Self::Failed | Self::Cancelled
            ),
            Self::Paused => matches!(
                next,
                Self::Ready | Self::Running | Self::Completed | Self::Failed | Self::Cancelled
            ),
            Self::Completed | Self::Failed | Self::Cancelled => false,
        }
    }
}

impl std::fmt::Display for TaskSessionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Agent => "agent",
            Self::Plan => "plan",
            Self::Goal => "goal",
        })
    }
}

impl std::fmt::Display for TaskSessionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Draft => "draft",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::WaitingApproval => "waiting_approval",
            Self::Paused => "paused",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        })
    }
}

impl std::str::FromStr for TaskSessionMode {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "agent" => Ok(Self::Agent),
            "plan" => Ok(Self::Plan),
            "goal" => Ok(Self::Goal),
            _ => Err(()),
        }
    }
}

impl std::str::FromStr for TaskSessionStatus {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "draft" => Ok(Self::Draft),
            "ready" => Ok(Self::Ready),
            "running" => Ok(Self::Running),
            "waiting_approval" => Ok(Self::WaitingApproval),
            "paused" => Ok(Self::Paused),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskSessionResponse {
    pub id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub mode: TaskSessionMode,
    pub objective: String,
    pub acceptance_criteria: Vec<String>,
    pub status: TaskSessionStatus,
    pub agent_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_binding: Option<RuntimeBindingResponse>,
    pub created_at: i64,
    pub updated_at: i64,
    /// Total execution attempts per approval: 1 = no retry (default), max 3.
    #[serde(default = "default_retry_max_attempts")]
    pub retry_max_attempts: i64,
    /// Per-attempt execution timeout; absent = no timeout.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_timeout_ms: Option<i64>,
    /// Batch 3 PR-7: persisted results summary attached on `GET /api/task-sessions/{id}`.
    /// Omitted on list/create/update paths when not populated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub results: Option<TaskResultsSummary>,
    /// Batch 3 PR-7: honest runtime steering capabilities for the bound conversation.
    /// Omitted when no conversation is bound or on non-detail paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub steering_capabilities: Option<crate::ConversationSteeringCapabilities>,
}

/// Changed file recorded in persisted task run evidence (`kind = "file"` / `"diff"`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskChangedFileSummary {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub added_lines: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_lines: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_evidence_id: Option<String>,
}

/// Persisted deliverable or artifact entry for a task session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskDeliverableSummary {
    pub id: String,
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    pub updated_at: i64,
}

/// Aggregated verification status derived from persisted task acceptance criteria.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskVerificationStatus {
    Pending,
    Partial,
    Passed,
    Failed,
}

/// Persisted verification summary derived from task acceptance criteria.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskVerificationSummary {
    pub status: TaskVerificationStatus,
    pub passed: u32,
    pub failed: u32,
    pub pending: u32,
    pub needs_verification: u32,
    pub total: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<i64>,
}

/// Persisted or eligible draft associated with a task (e.g. GitHub Issue comment draft or reply draft).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskDraftSummary {
    pub id: String,
    pub kind: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub posted_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

/// Aggregated results summary for `GET /api/task-sessions/{id}`.
/// Every field is populated strictly from persisted DB/review/delivery records.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskResultsSummary {
    #[serde(default)]
    pub changed_files: Vec<TaskChangedFileSummary>,
    #[serde(default)]
    pub deliverables: Vec<TaskDeliverableSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<TaskVerificationSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<serde_json::Value>,
    #[serde(default)]
    pub drafts: Vec<TaskDraftSummary>,
}

impl TaskResultsSummary {
    pub fn is_empty(&self) -> bool {
        self.changed_files.is_empty()
            && self.deliverables.is_empty()
            && self.verification.is_none()
            && self.delivery.is_none()
            && self.drafts.is_empty()
    }

    /// Lightweight summary for board cards; returns `None` when no results exist.
    pub fn board_summary(&self) -> Option<TaskBoardResultsSummary> {
        if self.is_empty() {
            return None;
        }
        Some(TaskBoardResultsSummary {
            has_results: true,
            changed_files_count: u32::try_from(self.changed_files.len()).unwrap_or(u32::MAX),
            deliverables_count: u32::try_from(self.deliverables.len()).unwrap_or(u32::MAX),
            verification_status: self.verification.as_ref().map(|v| v.status),
            has_delivery: self.delivery.is_some(),
            drafts_count: u32::try_from(self.drafts.len()).unwrap_or(u32::MAX),
        })
    }
}

/// Lightweight results counts/flags for board items (`GET /api/task-sessions/board`).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskBoardResultsSummary {
    pub has_results: bool,
    pub changed_files_count: u32,
    pub deliverables_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_status: Option<TaskVerificationStatus>,
    pub has_delivery: bool,
    pub drafts_count: u32,
}

fn default_retry_max_attempts() -> i64 {
    1
}

/// Upper bound for `max_attempts` in the task retry policy.
pub const TASK_RETRY_MAX_ATTEMPTS_LIMIT: i64 = 3;
/// Allowed per-attempt execution timeout range, in milliseconds.
pub const TASK_RUN_TIMEOUT_MIN_MS: i64 = 1_000;
pub const TASK_RUN_TIMEOUT_MAX_MS: i64 = 86_400_000;

/// `PUT /api/task-sessions/{id}/retry-policy`
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateTaskRetryPolicyRequest {
    /// 1..=3; 1 disables retry.
    pub max_attempts: i64,
    /// `null`/absent disables the timeout.
    #[serde(default)]
    pub timeout_ms: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateTaskSessionRequest {
    pub title: String,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    pub mode: TaskSessionMode,
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default = "default_task_session_status")]
    pub status: TaskSessionStatus,
    pub agent_type: String,
    #[serde(default)]
    pub agent_session_id: Option<String>,
    /// 3.0 task-flow fields (plan B C1); all optional.
    #[serde(flatten, default)]
    pub flow: CreateTaskFlowFields,
}

/// Optional 3.0 task-flow fields of `POST /api/task-sessions` (plan B C1).
/// Stored with the task; `start` (C2) uses them to launch the run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CreateTaskFlowFields {
    /// Assistant that will run the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_id: Option<String>,
    /// Composer state (text, file refs, skills, model options); a JSON object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<serde_json::Value>,
    /// Absolute path of the git repository (or project folder) to work in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_path: Option<String>,
    /// Branch or ref the task's worktree starts from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_first: Option<bool>,
    /// `manual` or `conversation` from clients; other sources are set by Core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::TaskSource>,
    /// Message id the task was made from (`source = conversation`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
}

fn default_task_session_status() -> TaskSessionStatus {
    TaskSessionStatus::Draft
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateTaskSessionRequest {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub mode: Option<TaskSessionMode>,
    #[serde(default)]
    pub objective: Option<String>,
    #[serde(default)]
    pub acceptance_criteria: Option<Vec<String>>,
    #[serde(default)]
    pub status: Option<TaskSessionStatus>,
    #[serde(default)]
    pub agent_type: Option<String>,
    #[serde(default)]
    pub agent_session_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListTaskSessionsQuery {
    #[serde(default)]
    pub conversation_id: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskArtifactKind {
    Plan,
    Goal,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskArtifactStatus {
    Submitted,
    Approved,
    Rejected,
    Superseded,
}

macro_rules! impl_string_enum {
    ($ty:ty, {$($variant:ident => $value:literal),+ $(,)?}) => {
        impl std::fmt::Display for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(match self { $(Self::$variant => $value),+ })
            }
        }

        impl std::str::FromStr for $ty {
            type Err = ();

            fn from_str(value: &str) -> Result<Self, Self::Err> {
                match value { $($value => Ok(Self::$variant),)+ _ => Err(()) }
            }
        }
    };
}

impl_string_enum!(TaskArtifactKind, { Plan => "plan", Goal => "goal" });
impl_string_enum!(TaskArtifactStatus, {
    Submitted => "submitted",
    Approved => "approved",
    Rejected => "rejected",
    Superseded => "superseded",
});

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskApprovalStatus {
    Pending,
    Approved,
    Rejected,
    Expired,
    Cancelled,
}

impl_string_enum!(TaskApprovalStatus, {
    Pending => "pending",
    Approved => "approved",
    Rejected => "rejected",
    Expired => "expired",
    Cancelled => "cancelled",
});

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskApprovalDecision {
    Approve,
    Reject,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskRunStatus {
    Running,
    Paused,
    Completed,
    Failed,
    Cancelled,
}

impl_string_enum!(TaskRunStatus, {
    Running => "running",
    Paused => "paused",
    Completed => "completed",
    Failed => "failed",
    Cancelled => "cancelled",
});

impl_string_enum!(AcceptanceCriterionStatus, {
    Pending => "pending",
    Passed => "passed",
    Failed => "failed",
    NeedsVerification => "needs_verification",
});

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceCriterionStatus {
    Pending,
    Passed,
    Failed,
    NeedsVerification,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AcceptanceEvidenceKind {
    TestResult,
    CommandResult,
    FileDiff,
    Artifact,
    UserConfirmation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceEvidence {
    pub kind: AcceptanceEvidenceKind,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SubmitTaskArtifactRequest {
    pub kind: TaskArtifactKind,
    pub content: String,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StartAutomaticPlanningRequest {
    pub prompt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskArtifactResponse {
    pub id: String,
    pub task_session_id: String,
    pub kind: TaskArtifactKind,
    pub version: i64,
    pub content: String,
    pub content_hash: String,
    pub status: TaskArtifactStatus,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskApprovalResponse {
    pub id: String,
    pub task_session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    pub approval_type: TaskArtifactKind,
    pub artifact_id: String,
    pub artifact_hash: String,
    pub status: TaskApprovalStatus,
    pub requested_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DecideTaskApprovalRequest {
    pub decision: TaskApprovalDecision,
    pub artifact_id: String,
    pub artifact_hash: String,
    #[serde(default)]
    pub comment: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExecuteApprovedPlanRequest {
    pub approval_id: String,
    pub artifact_id: String,
    pub artifact_hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskRunResponse {
    pub id: String,
    pub task_session_id: String,
    pub conversation_id: String,
    pub run_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_artifact_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub goal_artifact_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_id: Option<String>,
    pub status: TaskRunStatus,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_runtime: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<TaskSessionMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planning_isolation: Option<PlanningIsolationLevel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<serde_json::Value>,
    /// 1-based attempt number within a retry chain.
    #[serde(default = "default_retry_max_attempts")]
    pub attempt: i64,
    /// The failed run this run retries, when it is a retry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_of_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskTraceEventResponse {
    pub event_id: String,
    pub task_id: String,
    pub run_id: String,
    pub sequence: i64,
    pub timestamp: i64,
    pub event_type: String,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskCheckpointResponse {
    pub id: String,
    pub task_id: String,
    pub run_id: String,
    pub checkpoint_type: String,
    pub sequence: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    pub state: serde_json::Value,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskEvidenceResponse {
    pub id: String,
    pub task_id: String,
    pub run_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trace_event_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub criterion_id: Option<String>,
    pub kind: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub metadata: serde_json::Value,
    pub created_at: i64,
}

/// Explicit reviewer action; never inferred from agent trace text.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordTaskReviewFileRequest {
    pub file: crate::ChatFileRef,
}

/// The checked file version observed at capture time, not a retained copy or a claim of authorship.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskReviewFileVersion {
    pub schema_version: u32,
    pub project_id: String,
    pub folder_id: String,
    pub file: crate::ChatFileRef,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Point-in-time comparison; never returns current file bytes or a reusable proof.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskReviewFileCheckStatus {
    Matches,
    Differs,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskReviewFileCheck {
    pub status: TaskReviewFileCheckStatus,
}

/// A bounded plain-text excerpt, or the reason no registered text can be shown.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum TaskReviewFilePreview {
    Ready {
        text: String,
        truncated: bool,
    },
    Table {
        sheet: String,
        rows: Vec<Vec<String>>,
        truncated: bool,
    },
    Differs,
    Unavailable,
    UnsupportedFormat,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskReviewSummary {
    pub status: TaskRunStatus,
    pub files_changed: usize,
    pub tool_calls: usize,
    pub policy_decisions: usize,
    pub denied_decisions: usize,
    pub criteria_passed: usize,
    pub criteria_total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskReviewResponse {
    pub task: TaskSessionResponse,
    pub run: TaskRunResponse,
    pub artifacts: Vec<TaskArtifactResponse>,
    pub approvals: Vec<TaskApprovalResponse>,
    pub acceptance_criteria: Vec<AcceptanceCriterionResponse>,
    pub trace: Vec<TaskTraceEventResponse>,
    pub checkpoints: Vec<TaskCheckpointResponse>,
    pub evidence: Vec<TaskEvidenceResponse>,
    #[serde(default)]
    pub review_file_check_supported: bool,
    /// Authoritative workspace entry for explicit file registration, when available for this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_file_capture_workspace_pe_id: Option<String>,
    #[serde(default)]
    pub review_docx_preview_supported: bool,
    #[serde(default)]
    pub review_xlsx_preview_supported: bool,
    pub context_snapshots: Vec<ContextSnapshot>,
    pub summary: TaskReviewSummary,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AcceptanceCriterionResponse {
    pub id: String,
    pub task_session_id: String,
    pub goal_artifact_id: String,
    pub position: i64,
    pub description: String,
    pub status: AcceptanceCriterionStatus,
    pub evidence: Vec<AcceptanceEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VerifyAcceptanceCriterionRequest {
    pub status: AcceptanceCriterionStatus,
    #[serde(default)]
    pub evidence: Vec<AcceptanceEvidence>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubmitTaskArtifactResponse {
    pub artifact: TaskArtifactResponse,
    pub approval: TaskApprovalResponse,
    pub acceptance_criteria: Vec<AcceptanceCriterionResponse>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_statuses_cannot_restart() {
        for status in [
            TaskSessionStatus::Completed,
            TaskSessionStatus::Failed,
            TaskSessionStatus::Cancelled,
        ] {
            assert!(!status.can_transition_to(TaskSessionStatus::Running));
        }
    }

    #[test]
    fn waiting_approval_can_fail_closed_to_paused() {
        assert!(TaskSessionStatus::WaitingApproval.can_transition_to(TaskSessionStatus::Paused));
    }

    #[test]
    fn state_machine_matches_the_declared_transition_table() {
        use TaskSessionStatus::*;
        let statuses = [
            Draft,
            Ready,
            Running,
            WaitingApproval,
            Paused,
            Completed,
            Failed,
            Cancelled,
        ];
        for current in statuses {
            for next in statuses {
                let expected = current == next
                    || match current {
                        Draft => matches!(next, Ready | Cancelled),
                        Ready => matches!(next, Running | Paused | Cancelled),
                        Running => matches!(next, WaitingApproval | Paused | Completed | Failed | Cancelled),
                        WaitingApproval => matches!(next, Ready | Running | Paused | Completed | Failed | Cancelled),
                        Paused => matches!(next, Ready | Running | Completed | Failed | Cancelled),
                        Completed | Failed | Cancelled => false,
                    };
                assert_eq!(
                    current.can_transition_to(next),
                    expected,
                    "unexpected transition {current} -> {next}",
                );
            }
        }
    }

    #[test]
    fn persisted_contract_enums_round_trip() {
        assert_eq!("plan".parse::<TaskArtifactKind>(), Ok(TaskArtifactKind::Plan));
        assert_eq!(
            "approved".parse::<TaskApprovalStatus>(),
            Ok(TaskApprovalStatus::Approved)
        );
        assert_eq!("completed".parse::<TaskRunStatus>(), Ok(TaskRunStatus::Completed));
        assert_eq!(
            "needs_verification".parse::<AcceptanceCriterionStatus>(),
            Ok(AcceptanceCriterionStatus::NeedsVerification),
        );
    }
}

/// Query for `GET /api/task-sessions/{id}/runs/{run_id}/replay` (M7 E5-2).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TaskRunReplayQuery {
    /// Return events whose sequence is strictly greater than this cursor.
    #[serde(default)]
    pub after_sequence: Option<i64>,
    #[serde(default)]
    pub limit: Option<u32>,
}

/// One page of a run replay. Pages stitched by `next_after_sequence` contain
/// every retained trace event exactly once, in sequence order.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskRunReplayResponse {
    pub run: TaskRunResponse,
    pub events: Vec<TaskTraceEventResponse>,
    /// Cursor for the next page; equals the request cursor when nothing new.
    pub next_after_sequence: i64,
    pub has_more: bool,
    /// Highest sequence allocated for this run so far.
    pub latest_sequence: i64,
    /// True when sequences in the requested window are missing (pruned or
    /// never persisted), so the replay is known to be incomplete.
    pub retention_gap: bool,
    /// Run-scoped approvals; only on the first page (`after_sequence` = 0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approvals: Option<Vec<TaskApprovalResponse>>,
    /// Run evidence (linked to events via `trace_event_id`); first page only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<Vec<TaskEvidenceResponse>>,
}
