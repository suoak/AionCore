//! Bounded replanning for orchestration runs (Batch 2 PR-4A).
//!
//! Validates replacement plans through `validate_and_schedule_plan`, preserves
//! already-`Succeeded` steps with matching IDs, enforces `max_replans`, and
//! re-triggers `AwaitingPlanApproval` whenever a replan introduces a new
//! high-risk or decision-gated step.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::plan_schema::OrchestrationStepRisk;
use super::runtime::{
    OrchestrationRunState, OrchestrationRunStatus, OrchestrationRuntimeError, OrchestrationStepRuntime,
    OrchestrationStepStatus,
};
use super::validate::{RawOrchestrationPlan, validate_and_schedule_plan};

/// Summary returned after a bounded replan succeeds.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct OrchestrationReplanResult {
    pub replan_count: u8,
    pub preserved_step_ids: Vec<String>,
    pub reset_or_added_step_ids: Vec<String>,
    pub requires_plan_approval: bool,
    pub newly_gated_step_ids: Vec<String>,
    pub status: OrchestrationRunStatus,
}

impl OrchestrationRunState {
    /// Applies a bounded replan to this orchestration run.
    ///
    /// Rules enforced:
    /// - `reason` must be non-empty after trimming.
    /// - Refuses replanning if the run is already `Completed` or `Canceled`.
    /// - Refuses replanning while any step is currently `Running`.
    /// - Enforces `replan_count < max_replans`.
    /// - Validates `new_raw_plan` with `validate_and_schedule_plan`.
    /// - Preserves already-`Succeeded` steps whose IDs remain in the new plan
    ///   (keeping their status and `output_summary`), and resets all other steps
    ///   to `Pending`.
    /// - Re-triggers `AwaitingPlanApproval` if the replan introduces any new
    ///   high-risk or decision-gated step (or if the run was not yet approved);
    ///   otherwise resumes `Running`.
    pub fn apply_bounded_replan(
        &mut self,
        new_raw_plan: RawOrchestrationPlan,
        reason: String,
    ) -> Result<OrchestrationReplanResult, OrchestrationRuntimeError> {
        apply_bounded_replan(self, new_raw_plan, reason)
    }
}

/// Applies a bounded replan to an existing `OrchestrationRunState`.
pub fn apply_bounded_replan(
    state: &mut OrchestrationRunState,
    new_raw_plan: RawOrchestrationPlan,
    reason: String,
) -> Result<OrchestrationReplanResult, OrchestrationRuntimeError> {
    let trimmed_reason = reason.trim();
    if trimmed_reason.is_empty() {
        return Err(OrchestrationRuntimeError::EmptyReplanReason);
    }

    if matches!(
        state.status,
        OrchestrationRunStatus::Completed | OrchestrationRunStatus::Canceled
    ) {
        return Err(OrchestrationRuntimeError::RunAlreadyTerminal { status: state.status });
    }

    let running_step_ids = state.running_step_ids();
    if !running_step_ids.is_empty() {
        return Err(OrchestrationRuntimeError::CannotReplanWhileStepsRunning { running_step_ids });
    }

    if state.replan_count >= state.max_replans {
        return Err(OrchestrationRuntimeError::ReplanLimitExceeded {
            replan_count: state.replan_count,
            max_replans: state.max_replans,
        });
    }

    let new_plan = validate_and_schedule_plan(new_raw_plan)
        .map_err(|errors| OrchestrationRuntimeError::InvalidReplan { errors })?;

    let old_gated_step_ids: BTreeSet<String> = state
        .plan
        .steps
        .iter()
        .filter(|step| step.requires_decision_gate || step.risk_level == OrchestrationStepRisk::High)
        .map(|step| step.id.clone())
        .collect();

    let mut new_steps: BTreeMap<String, OrchestrationStepRuntime> = BTreeMap::new();
    let mut preserved_step_ids: Vec<String> = Vec::new();
    let mut reset_or_added_step_ids: Vec<String> = Vec::new();
    let mut newly_gated_step_ids: Vec<String> = Vec::new();

    for step in &new_plan.steps {
        let preserved = state
            .steps
            .get(&step.id)
            .filter(|rt| rt.status == OrchestrationStepStatus::Succeeded)
            .cloned();

        if let Some(prev_succeeded) = preserved {
            preserved_step_ids.push(step.id.clone());
            new_steps.insert(step.id.clone(), prev_succeeded);
        } else {
            if (step.requires_decision_gate || step.risk_level == OrchestrationStepRisk::High)
                && !old_gated_step_ids.contains(&step.id)
            {
                newly_gated_step_ids.push(step.id.clone());
            }
            reset_or_added_step_ids.push(step.id.clone());
            new_steps.insert(step.id.clone(), OrchestrationStepRuntime::new_pending(step.id.clone()));
        }
    }

    preserved_step_ids.sort();
    reset_or_added_step_ids.sort();
    newly_gated_step_ids.sort();

    let requires_plan_approval = !state.plan_approved || !newly_gated_step_ids.is_empty();

    state.plan = new_plan;
    state.steps = new_steps;
    state.replan_count = state.replan_count.saturating_add(1);
    state.last_replan_reason = Some(trimmed_reason.to_string());

    if requires_plan_approval {
        state.plan_approved = false;
        state.status = OrchestrationRunStatus::AwaitingPlanApproval;
    } else {
        state.plan_approved = true;
        state.status = OrchestrationRunStatus::Running;
        state.recompute_run_status();
    }

    Ok(OrchestrationReplanResult {
        replan_count: state.replan_count,
        preserved_step_ids,
        reset_or_added_step_ids,
        requires_plan_approval,
        newly_gated_step_ids,
        status: state.status,
    })
}
