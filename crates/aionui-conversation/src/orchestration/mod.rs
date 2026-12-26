//! Natural-language orchestration: plan schema, validation, wave scheduling
//! and planner-output parsing (Batch 1 PR-2A).
//!
//! This module is pure and deterministic. It adds no migration, route or
//! persistence; storing plans as orchestration_plan artifacts and exposing
//! them over the task API is wired separately (PR-2B).

pub mod plan_schema;
pub mod planner;
pub mod validate;

pub use plan_schema::{
    DEFAULT_ORCHESTRATION_PARALLEL, MAX_ORCHESTRATION_PARALLEL, MAX_ORCHESTRATION_STEPS, MAX_ORCHESTRATION_WAVES,
    OrchestrationGate, OrchestrationPlan, OrchestrationStep, OrchestrationStepKind, OrchestrationStepRisk,
    OrchestrationValidationError, OrchestrationWave, OrchestrationWorkspace,
};
pub use planner::{OrchestrationPlanParseError, build_fallback_single_step_plan, parse_orchestration_plan_json};
pub use validate::{
    RawOrchestrationGate, RawOrchestrationPlan, RawOrchestrationStep, detect_high_risk_actions, schedule_waves,
    validate_and_schedule_plan,
};

#[cfg(test)]
mod tests;
