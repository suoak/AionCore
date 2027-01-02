//! Natural-language orchestration: plan schema, validation, wave scheduling,
//! planner-output parsing (Batch 1 PR-2A), wave execution state machine /
//! bounded replanning (Batch 2 PR-4A), planner prompt builders / UI events,
//! the async wave execution coordinator,
//! step execution prompts and outcome parsing, the multi-run manager,
//! and the LLM text completion bridge.
//!
//! This module is pure and deterministic. It adds no migration, route or
//! persistence; storing plans and runs in SQLite and exposing them over the
//! task API is wired separately.

pub mod coordinator;
pub mod events;
pub mod executor_bridge;
pub mod manager;
pub mod plan_schema;
pub mod planner;
pub mod prompt;
pub mod replan;
pub mod runtime;
pub mod step_execution;
pub mod validate;

pub use coordinator::{
    DEFAULT_EVENT_CHANNEL_CAPACITY, OrchestrationCoordinator, OrchestrationStepRunner, StepExecutionContext,
    StepExecutionOutcome,
};
pub use events::{OrchestrationEvent, diff_run_state_events};
pub use executor_bridge::{
    CompletionClientError, CompletionRequest, DEFAULT_PLAN_COMPLETION_TIMEOUT, DEFAULT_STEP_COMPLETION_TIMEOUT,
    LlmOrchestrationPlanner, OrchestrationTextCompletionClient, PlannedOrchestration, PromptDrivenStepRunner,
    ReplanProposalError,
};
pub use manager::{
    DEFAULT_MAX_ACTIVE_ORCHESTRATION_RUNS, MAX_ORCHESTRATION_ID_LEN, OrchestrationManagerError,
    OrchestrationRunManager, OrchestrationRunSummary,
};
pub use plan_schema::{
    DEFAULT_ORCHESTRATION_PARALLEL, MAX_ORCHESTRATION_PARALLEL, MAX_ORCHESTRATION_STEPS, MAX_ORCHESTRATION_WAVES,
    OrchestrationGate, OrchestrationPlan, OrchestrationStep, OrchestrationStepKind, OrchestrationStepRisk,
    OrchestrationValidationError, OrchestrationWave, OrchestrationWorkspace,
};
pub use planner::{OrchestrationPlanParseError, build_fallback_single_step_plan, parse_orchestration_plan_json};
pub use prompt::{
    OrchestrationPromptContext, OrchestrationPromptMessages, OrchestrationReplanPromptContext, build_planning_messages,
    build_replan_messages, sanitize_prompt_text,
};
pub use replan::{OrchestrationReplanResult, apply_bounded_replan};
pub use runtime::{
    DEFAULT_MAX_REPLANS, OrchestrationRunState, OrchestrationRunStatus, OrchestrationRuntimeError,
    OrchestrationStepRuntime, OrchestrationStepStatus,
};
pub use step_execution::{
    MAX_DEPENDENCY_OUTPUT_CHARS, MAX_STEP_EXECUTION_OUTPUT_CHARS, build_step_execution_messages,
    parse_step_execution_outcome,
};
pub use validate::{
    RawOrchestrationGate, RawOrchestrationPlan, RawOrchestrationStep, detect_high_risk_actions, schedule_waves,
    validate_and_schedule_plan,
};

#[cfg(test)]
mod coordinator_tests;
#[cfg(test)]
mod executor_bridge_tests;
#[cfg(test)]
mod manager_tests;
#[cfg(test)]
mod prompt_events_tests;
#[cfg(test)]
mod runtime_tests;
#[cfg(test)]
mod step_execution_tests;
#[cfg(test)]
mod tests;
