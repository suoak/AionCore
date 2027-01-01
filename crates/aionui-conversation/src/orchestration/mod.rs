//! Natural-language orchestration: plan schema, validation, wave scheduling,
//! planner-output parsing (Batch 1 PR-2A), and wave execution state machine /
//! bounded replanning (Batch 2 PR-4A).
//!
//! This module is pure and deterministic. It adds no migration, route or
//! persistence; storing plans and runs in SQLite and exposing them over the
//! task API is wired separately.

pub mod plan_schema;
pub mod planner;
pub mod replan;
pub mod runtime;
pub mod validate;

pub use plan_schema::{
    DEFAULT_ORCHESTRATION_PARALLEL, MAX_ORCHESTRATION_PARALLEL, MAX_ORCHESTRATION_STEPS, MAX_ORCHESTRATION_WAVES,
    OrchestrationGate, OrchestrationPlan, OrchestrationStep, OrchestrationStepKind, OrchestrationStepRisk,
    OrchestrationValidationError, OrchestrationWave, OrchestrationWorkspace,
};
pub use planner::{OrchestrationPlanParseError, build_fallback_single_step_plan, parse_orchestration_plan_json};
pub use replan::{OrchestrationReplanResult, apply_bounded_replan};
pub use runtime::{
    DEFAULT_MAX_REPLANS, OrchestrationRunState, OrchestrationRunStatus, OrchestrationRuntimeError,
    OrchestrationStepRuntime, OrchestrationStepStatus,
};
pub use validate::{
    RawOrchestrationGate, RawOrchestrationPlan, RawOrchestrationStep, detect_high_risk_actions, schedule_waves,
    validate_and_schedule_plan,
};

#[cfg(test)]
mod runtime_tests;
#[cfg(test)]
mod tests;
