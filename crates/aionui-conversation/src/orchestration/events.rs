//! Strongly typed orchestration events and a deterministic run-state diff.
//!
//! Pure and deterministic: [`diff_run_state_events`] compares two snapshots of
//! an [`OrchestrationRunState`] and returns the ordered, serializable events a
//! UI needs to reflect the transition. Nothing here persists or broadcasts.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::runtime::{
    OrchestrationRunState, OrchestrationRunStatus, OrchestrationStepRuntime, OrchestrationStepStatus,
};

/// An orchestration event streamed to the UI.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum OrchestrationEvent {
    /// The user approved the plan (initial approval or approval after a replan).
    PlanApproved { replan_count: u8 },
    /// The run moved from one lifecycle status to another.
    RunStatusChanged {
        from: OrchestrationRunStatus,
        to: OrchestrationRunStatus,
    },
    /// A step changed status, or its recorded output / error changed.
    /// `from` is `None` when the step was added by a replan.
    StepStatusChanged {
        step_id: String,
        from: Option<OrchestrationStepStatus>,
        to: OrchestrationStepStatus,
        attempt: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_summary: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// A step started waiting for the user's decision-gate approval.
    DecisionGateOpened {
        step_id: String,
        title: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A waiting decision gate was approved or rejected by the user.
    DecisionGateResolved {
        step_id: String,
        approved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
    /// A bounded replan replaced the plan.
    ReplanApplied {
        replan_count: u8,
        remaining_replans: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        preserved_step_ids: Vec<String>,
        reset_or_added_step_ids: Vec<String>,
        removed_step_ids: Vec<String>,
        requires_plan_approval: bool,
    },
    /// The run reached a terminal status (`completed`, `failed` or `canceled`).
    RunFinished {
        status: OrchestrationRunStatus,
        succeeded_step_ids: Vec<String>,
        failed_step_ids: Vec<String>,
    },
}

fn ids_with_status(state: &OrchestrationRunState, status: OrchestrationStepStatus) -> Vec<String> {
    state
        .steps
        .values()
        .filter(|rt| rt.status == status)
        .map(|rt| rt.step_id.clone())
        .collect()
}

fn step_title(state: &OrchestrationRunState, step_id: &str) -> String {
    state
        .plan
        .steps
        .iter()
        .find(|s| s.id == step_id)
        .map(|s| s.title.clone())
        .unwrap_or_default()
}

fn gate_reason(state: &OrchestrationRunState, step_id: &str) -> Option<String> {
    state
        .plan
        .steps
        .iter()
        .find(|s| s.id == step_id)
        .and_then(|s| s.decision_gate_reason.clone())
}

fn step_changed(before: &OrchestrationStepRuntime, after: &OrchestrationStepRuntime) -> bool {
    before.status != after.status
        || before.output_summary != after.output_summary
        || before.error != after.error
        || before.attempt != after.attempt
}

/// Compute the ordered UI events describing the transition from `before` to `after`.
///
/// Returns an empty vector when nothing observable changed. Event order:
/// `ReplanApplied`, `PlanApproved`, per-step events in sorted step-id order
/// (`StepStatusChanged`, then `DecisionGateOpened` / `DecisionGateResolved`),
/// `RunStatusChanged`, and finally `RunFinished` when the run became terminal.
///
/// A waiting gate counts as resolved only when the user approved it (the step
/// returns to `Pending` with `gate_approved`) or rejected it (the step is
/// `Canceled` while the run itself was not canceled). Gates closed because the
/// run was canceled, or skipped because an upstream step failed, only produce
/// `StepStatusChanged`.
pub fn diff_run_state_events(before: &OrchestrationRunState, after: &OrchestrationRunState) -> Vec<OrchestrationEvent> {
    let mut events = Vec::new();
    if before == after {
        return events;
    }

    let replanned = after.replan_count > before.replan_count;
    if replanned {
        let mut preserved_step_ids = Vec::new();
        let mut reset_or_added_step_ids = Vec::new();
        for (id, rt) in &after.steps {
            let preserved = rt.status == OrchestrationStepStatus::Succeeded
                && before
                    .steps
                    .get(id)
                    .is_some_and(|prev| prev.status == OrchestrationStepStatus::Succeeded);
            if preserved {
                preserved_step_ids.push(id.clone());
            } else {
                reset_or_added_step_ids.push(id.clone());
            }
        }
        let removed_step_ids = before
            .steps
            .keys()
            .filter(|id| !after.steps.contains_key(*id))
            .cloned()
            .collect();
        events.push(OrchestrationEvent::ReplanApplied {
            replan_count: after.replan_count,
            remaining_replans: after.max_replans.saturating_sub(after.replan_count),
            reason: after.last_replan_reason.clone(),
            preserved_step_ids,
            reset_or_added_step_ids,
            removed_step_ids,
            requires_plan_approval: !after.plan_approved,
        });
    }

    if !before.plan_approved && after.plan_approved {
        events.push(OrchestrationEvent::PlanApproved {
            replan_count: after.replan_count,
        });
    }

    let run_canceled = after.status == OrchestrationRunStatus::Canceled
        && before.status != OrchestrationRunStatus::Canceled
        && after.steps.values().all(|rt| {
            rt.status != OrchestrationStepStatus::Skipped
                || before
                    .steps
                    .get(&rt.step_id)
                    .is_some_and(|p| p.status == OrchestrationStepStatus::Skipped)
        });

    let ids: BTreeSet<&String> = before.steps.keys().chain(after.steps.keys()).collect();
    for id in ids {
        let prev = before.steps.get(id);
        let next = after.steps.get(id);
        let Some(next) = next else {
            // Removed by a replan: reported through ReplanApplied.removed_step_ids.
            continue;
        };
        let status_changed = prev.is_none_or(|p| p.status != next.status);
        let changed = prev.is_none_or(|p| step_changed(p, next));
        if changed && (!replanned || status_changed || prev.is_some_and(|p| p.output_summary != next.output_summary)) {
            events.push(OrchestrationEvent::StepStatusChanged {
                step_id: id.clone(),
                from: prev.map(|p| p.status),
                to: next.status,
                attempt: next.attempt,
                output_summary: next.output_summary.clone(),
                error: next.error.clone(),
            });
        }

        let was_waiting = prev.is_some_and(|p| p.status == OrchestrationStepStatus::WaitingDecisionGate);
        if next.status == OrchestrationStepStatus::WaitingDecisionGate && !was_waiting {
            events.push(OrchestrationEvent::DecisionGateOpened {
                step_id: id.clone(),
                title: step_title(after, id),
                reason: gate_reason(after, id),
            });
        }
        if was_waiting && !replanned {
            let approved = next.gate_approved && next.status != OrchestrationStepStatus::WaitingDecisionGate;
            let rejected = next.status == OrchestrationStepStatus::Canceled && !run_canceled;
            if approved || rejected {
                events.push(OrchestrationEvent::DecisionGateResolved {
                    step_id: id.clone(),
                    approved,
                    note: next.gate_decision_note.clone(),
                });
            }
        }
    }

    if before.status != after.status {
        events.push(OrchestrationEvent::RunStatusChanged {
            from: before.status,
            to: after.status,
        });
        if after.status.is_terminal() {
            events.push(OrchestrationEvent::RunFinished {
                status: after.status,
                succeeded_step_ids: ids_with_status(after, OrchestrationStepStatus::Succeeded),
                failed_step_ids: ids_with_status(after, OrchestrationStepStatus::Failed),
            });
        }
    }

    events
}
