//! Natural-language orchestration plan schema (Batch 1 PR-2A).
//!
//! Pure data types shared by the planner output parser, the validator and the
//! wave scheduler. Nothing here touches the database or starts a worker: a plan
//! is data that must be validated before a user can review it.
//!
//! The planner prompt (design §3.3) asks the model for
//! `objective, steps[{key, title, spec, depends_on[], assistant_hint, workspace, kind, acceptance[]}],
//! gates[{after_step, question, options[]}], max_parallel, risks[]`.
//! The normalized plan uses `goal`/`id`/`description`/`role`; the design names are
//! accepted as deserialization aliases so either spelling parses.

use serde::{Deserialize, Serialize};

/// Upper bound on steps in one plan (design §3.3: 1–12 steps).
pub const MAX_ORCHESTRATION_STEPS: usize = 12;
/// Upper bound on dependency-chain depth, i.e. the number of waves (design §3.3: ≤ 4).
pub const MAX_ORCHESTRATION_WAVES: usize = 4;
/// Upper bound on the parallel dispatch width a plan may request.
pub const MAX_ORCHESTRATION_PARALLEL: u32 = 8;
/// Default parallel dispatch width (reuses the task concurrency default).
pub const DEFAULT_ORCHESTRATION_PARALLEL: u32 = 2;
/// Longest accepted step id, in characters.
pub const MAX_STEP_ID_CHARS: usize = 64;
/// Longest accepted goal, in characters.
pub const MAX_GOAL_CHARS: usize = 4000;
/// Longest accepted step title, in characters.
pub const MAX_STEP_TITLE_CHARS: usize = 200;
/// Longest accepted step description, in characters.
pub const MAX_STEP_DESCRIPTION_CHARS: usize = 8000;

/// Risk of a step, as judged by the planner and then conservatively upgraded.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationStepRisk {
    #[default]
    Low,
    Medium,
    High,
}

/// What a step does. `work | review | gate | synthesize` follow the
/// `orchestration_steps.step_kind` design; `research | implement | verify | deliver`
/// are accepted planner categories.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationStepKind {
    #[default]
    Work,
    Research,
    Implement,
    Review,
    Verify,
    Gate,
    Synthesize,
    Deliver,
}

/// Where a step runs.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationWorkspace {
    #[default]
    ReadOnly,
    Worktree,
    Shared,
}

/// One step of an orchestration plan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct OrchestrationStep {
    #[serde(alias = "key")]
    pub id: String,
    pub title: String,
    #[serde(default, alias = "spec")]
    pub description: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Suggested assistant (`assistant_hint` in the planner output). Availability
    /// and permission are checked later, against the user's assistant catalog.
    #[serde(default, alias = "assistant_hint", skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default)]
    pub risk_level: OrchestrationStepRisk,
    #[serde(default)]
    pub requires_decision_gate: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision_gate_reason: Option<String>,
    #[serde(default, alias = "kind")]
    pub estimated_kind: OrchestrationStepKind,
    #[serde(default)]
    pub workspace: OrchestrationWorkspace,
    #[serde(default)]
    pub acceptance: Vec<String>,
}

/// A decision gate the planner placed after a step.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct OrchestrationGate {
    pub after_step: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
}

/// Steps that can run in parallel because all their dependencies finished in
/// earlier waves. `wave_index` starts at 0.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct OrchestrationWave {
    pub wave_index: usize,
    pub step_ids: Vec<String>,
}

/// A validated, scheduled plan ready for user review. Never executed directly.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct OrchestrationPlan {
    #[serde(alias = "objective")]
    pub goal: String,
    #[serde(default)]
    pub summary: String,
    pub steps: Vec<OrchestrationStep>,
    #[serde(default)]
    pub waves: Vec<OrchestrationWave>,
    #[serde(default)]
    pub gates: Vec<OrchestrationGate>,
    #[serde(default = "default_parallel")]
    pub max_parallel: u32,
    #[serde(default)]
    pub risks: Vec<String>,
    /// Always `true`: a planned DAG waits for the user's confirmation.
    #[serde(default)]
    pub requires_plan_review: bool,
    #[serde(default)]
    pub high_risk_step_ids: Vec<String>,
}

fn default_parallel() -> u32 {
    DEFAULT_ORCHESTRATION_PARALLEL
}

/// Why a plan was rejected. Every variant is deterministic for the same input.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum OrchestrationValidationError {
    EmptyGoal,
    GoalTooLong { max_chars: usize },
    EmptySteps,
    TooManySteps { count: usize, max: usize },
    EmptyStepId { index: usize },
    InvalidStepId { step_id: String },
    DuplicateStepId { step_id: String },
    EmptyStepTitle { step_id: String },
    StepTitleTooLong { step_id: String, max_chars: usize },
    StepDescriptionTooLong { step_id: String, max_chars: usize },
    SelfDependency { step_id: String },
    UnknownDependency { step_id: String, dependency_id: String },
    UnknownGateStep { after_step: String },
    CycleDetected { step_ids: Vec<String> },
    MaxWaveDepthExceeded { depth: usize, max: usize },
    InvalidMaxParallel { value: u32, max: u32 },
}

impl std::fmt::Display for OrchestrationValidationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyGoal => write!(f, "goal is empty"),
            Self::GoalTooLong { max_chars } => write!(f, "goal exceeds {max_chars} characters"),
            Self::EmptySteps => write!(f, "plan has no steps"),
            Self::TooManySteps { count, max } => write!(f, "plan has {count} steps, max is {max}"),
            Self::EmptyStepId { index } => write!(f, "step #{index} has an empty id"),
            Self::InvalidStepId { step_id } => {
                write!(
                    f,
                    "step id '{step_id}' must be 1-{MAX_STEP_ID_CHARS} ASCII letters, digits, '.', '_' or '-'"
                )
            }
            Self::DuplicateStepId { step_id } => write!(f, "duplicate step id '{step_id}'"),
            Self::EmptyStepTitle { step_id } => write!(f, "step '{step_id}' has an empty title"),
            Self::StepTitleTooLong { step_id, max_chars } => {
                write!(f, "step '{step_id}' title exceeds {max_chars} characters")
            }
            Self::StepDescriptionTooLong { step_id, max_chars } => {
                write!(f, "step '{step_id}' description exceeds {max_chars} characters")
            }
            Self::SelfDependency { step_id } => write!(f, "step '{step_id}' depends on itself"),
            Self::UnknownDependency { step_id, dependency_id } => {
                write!(f, "step '{step_id}' depends on unknown step '{dependency_id}'")
            }
            Self::UnknownGateStep { after_step } => write!(f, "gate refers to unknown step '{after_step}'"),
            Self::CycleDetected { step_ids: ids } => write!(f, "dependency cycle among steps: {}", ids.join(", ")),
            Self::MaxWaveDepthExceeded { depth, max } => {
                write!(f, "dependency chain is {depth} waves deep, max is {max}; merge steps")
            }
            Self::InvalidMaxParallel { value, max } => write!(f, "max_parallel {value} is outside 1..={max}"),
        }
    }
}

impl std::error::Error for OrchestrationValidationError {}
