//! Wave-by-wave orchestration execution state machine (Batch 2 PR-4A).
//!
//! Pure, deterministic runtime state for executing a validated
//! `OrchestrationPlan`. Nothing here touches the database, spawns a worker, or
//! performs network/filesystem I/O; persistence and session dispatch wire into
//! these transitions in a follow-up PR.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use super::plan_schema::{OrchestrationPlan, OrchestrationStep, OrchestrationValidationError};

/// Default upper bound on how many times a run may be replanned.
pub const DEFAULT_MAX_REPLANS: u8 = 2;

/// Lifecycle status of an orchestration run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationRunStatus {
    AwaitingPlanApproval,
    Running,
    WaitingDecisionGate,
    Completed,
    Failed,
    Canceled,
}

impl OrchestrationRunStatus {
    /// Returns `true` when the run has reached a terminal state.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Canceled)
    }
}

/// Lifecycle status of a single step within an orchestration run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrationStepStatus {
    Pending,
    WaitingDecisionGate,
    Running,
    Succeeded,
    Failed,
    Skipped,
    Canceled,
}

impl OrchestrationStepStatus {
    /// Returns `true` when the step will not execute further in the current plan.
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Skipped | Self::Canceled)
    }
}

/// Per-step runtime record inside an `OrchestrationRunState`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct OrchestrationStepRuntime {
    pub step_id: String,
    pub status: OrchestrationStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub gate_approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_decision_note: Option<String>,
    #[serde(default)]
    pub attempt: u32,
}

impl OrchestrationStepRuntime {
    pub(crate) fn new_pending(step_id: String) -> Self {
        Self {
            step_id,
            status: OrchestrationStepStatus::Pending,
            output_summary: None,
            error: None,
            gate_approved: false,
            gate_decision_note: None,
            attempt: 0,
        }
    }
}

/// Structured error returned for invalid orchestration state transitions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum OrchestrationRuntimeError {
    PlanNotApproved,
    PlanAlreadyApproved,
    RunNotActive {
        status: OrchestrationRunStatus,
    },
    RunAlreadyTerminal {
        status: OrchestrationRunStatus,
    },
    UnknownStep {
        step_id: String,
    },
    InvalidStepTransition {
        step_id: String,
        current: OrchestrationStepStatus,
        expected: String,
    },
    DependenciesNotSatisfied {
        step_id: String,
        unsatisfied: Vec<String>,
    },
    DecisionGateNotApproved {
        step_id: String,
    },
    DecisionGateNotRequired {
        step_id: String,
    },
    ConcurrencyLimitReached {
        running: usize,
        max_parallel: u32,
    },
    ReplanLimitExceeded {
        replan_count: u8,
        max_replans: u8,
    },
    CannotReplanWhileStepsRunning {
        running_step_ids: Vec<String>,
    },
    EmptyReplanReason,
    InvalidReplan {
        errors: Vec<OrchestrationValidationError>,
    },
}

impl std::fmt::Display for OrchestrationRuntimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PlanNotApproved => write!(f, "orchestration plan has not been approved yet"),
            Self::PlanAlreadyApproved => write!(f, "orchestration plan is already approved"),
            Self::RunNotActive { status } => write!(f, "orchestration run is not active (status: {status:?})"),
            Self::RunAlreadyTerminal { status } => {
                write!(f, "orchestration run is already in terminal state ({status:?})")
            }
            Self::UnknownStep { step_id } => write!(f, "unknown orchestration step '{step_id}'"),
            Self::InvalidStepTransition {
                step_id,
                current,
                expected,
            } => write!(
                f,
                "invalid transition for step '{step_id}': current status is {current:?}, expected {expected}"
            ),
            Self::DependenciesNotSatisfied { step_id, unsatisfied } => write!(
                f,
                "step '{step_id}' has unsatisfied dependencies: {}",
                unsatisfied.join(", ")
            ),
            Self::DecisionGateNotApproved { step_id } => {
                write!(f, "step '{step_id}' requires decision gate approval before dispatch")
            }
            Self::DecisionGateNotRequired { step_id } => {
                write!(f, "step '{step_id}' does not require a decision gate")
            }
            Self::ConcurrencyLimitReached { running, max_parallel } => write!(
                f,
                "concurrency limit reached ({running} running, max_parallel is {max_parallel})"
            ),
            Self::ReplanLimitExceeded {
                replan_count,
                max_replans,
            } => write!(f, "replan limit exceeded ({replan_count}/{max_replans})"),
            Self::CannotReplanWhileStepsRunning { running_step_ids } => write!(
                f,
                "cannot replan while steps are running: {}",
                running_step_ids.join(", ")
            ),
            Self::EmptyReplanReason => write!(f, "replan reason cannot be empty"),
            Self::InvalidReplan { errors } => {
                write!(f, "replan failed validation ({} error(s))", errors.len())
            }
        }
    }
}

impl std::error::Error for OrchestrationRuntimeError {}

/// Deterministic runtime state for a validated `OrchestrationPlan`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct OrchestrationRunState {
    pub plan: OrchestrationPlan,
    pub status: OrchestrationRunStatus,
    pub plan_approved: bool,
    pub steps: BTreeMap<String, OrchestrationStepRuntime>,
    #[serde(default)]
    pub replan_count: u8,
    #[serde(default = "default_max_replans")]
    pub max_replans: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_replan_reason: Option<String>,
}

fn default_max_replans() -> u8 {
    DEFAULT_MAX_REPLANS
}

impl OrchestrationRunState {
    /// Creates a new orchestration run in `AwaitingPlanApproval`.
    ///
    /// No step may be dispatched until `approve_plan` is called, enforcing the
    /// `requires_plan_review` invariant.
    pub fn new(plan: OrchestrationPlan) -> Self {
        let steps = plan
            .steps
            .iter()
            .map(|step| (step.id.clone(), OrchestrationStepRuntime::new_pending(step.id.clone())))
            .collect();
        Self {
            plan,
            status: OrchestrationRunStatus::AwaitingPlanApproval,
            plan_approved: false,
            steps,
            replan_count: 0,
            max_replans: DEFAULT_MAX_REPLANS,
            last_replan_reason: None,
        }
    }

    /// Overrides the maximum allowed replans for this run.
    pub fn with_max_replans(mut self, max_replans: u8) -> Self {
        self.max_replans = max_replans;
        self
    }

    /// Approves the current plan and transitions the run from
    /// `AwaitingPlanApproval` to `Running`.
    pub fn approve_plan(&mut self) -> Result<(), OrchestrationRuntimeError> {
        if self.status.is_terminal() {
            return Err(OrchestrationRuntimeError::RunAlreadyTerminal { status: self.status });
        }
        if self.plan_approved || self.status != OrchestrationRunStatus::AwaitingPlanApproval {
            return Err(OrchestrationRuntimeError::PlanAlreadyApproved);
        }
        self.plan_approved = true;
        self.status = OrchestrationRunStatus::Running;
        self.recompute_run_status();
        Ok(())
    }

    /// Returns the IDs of currently `Running` steps in deterministic sorted order.
    pub fn running_step_ids(&self) -> Vec<String> {
        self.steps
            .values()
            .filter(|rt| rt.status == OrchestrationStepStatus::Running)
            .map(|rt| rt.step_id.clone())
            .collect()
    }

    /// Computes the next batch of step IDs eligible to be dispatched now.
    ///
    /// Honors `plan.max_parallel` minus the number of currently running steps,
    /// requires plan approval, requires all `depends_on` to be `Succeeded`,
    /// skips steps with an unapproved decision gate, and orders candidates
    /// deterministically by `(wave_index, step_id)`.
    pub fn next_dispatchable_steps(&self) -> Vec<String> {
        if !self.plan_approved
            || self.status.is_terminal()
            || self.status == OrchestrationRunStatus::AwaitingPlanApproval
        {
            return Vec::new();
        }
        let running = self.running_step_count();
        let max_parallel = self.effective_max_parallel();
        if running >= max_parallel {
            return Vec::new();
        }
        let remaining_capacity = max_parallel - running;

        let mut candidates: Vec<(usize, String)> = self
            .plan
            .steps
            .iter()
            .filter_map(|step| {
                let rt = self.steps.get(&step.id)?;
                if rt.status != OrchestrationStepStatus::Pending {
                    return None;
                }
                if !self.are_dependencies_succeeded(step) {
                    return None;
                }
                if self.step_needs_gate(step, rt) {
                    return None;
                }
                Some((self.step_wave_index(&step.id), step.id.clone()))
            })
            .collect();

        candidates.sort();
        candidates
            .into_iter()
            .take(remaining_capacity)
            .map(|(_, step_id)| step_id)
            .collect()
    }

    /// Moves all dependency-ready steps that require an unapproved decision gate
    /// from `Pending` into `WaitingDecisionGate`, returning their IDs in
    /// deterministic `(wave_index, step_id)` order.
    ///
    /// If no other steps are running or dispatchable, the run transitions to
    /// `WaitingDecisionGate`.
    pub fn advance_gates(&mut self) -> Vec<String> {
        if !self.plan_approved
            || self.status.is_terminal()
            || self.status == OrchestrationRunStatus::AwaitingPlanApproval
        {
            return Vec::new();
        }

        let mut gated: Vec<(usize, String)> = self
            .plan
            .steps
            .iter()
            .filter_map(|step| {
                let rt = self.steps.get(&step.id)?;
                if rt.status != OrchestrationStepStatus::Pending {
                    return None;
                }
                if !self.are_dependencies_succeeded(step) {
                    return None;
                }
                if !self.step_needs_gate(step, rt) {
                    return None;
                }
                Some((self.step_wave_index(&step.id), step.id.clone()))
            })
            .collect();

        gated.sort();
        let transitioned: Vec<String> = gated.into_iter().map(|(_, id)| id).collect();
        for step_id in &transitioned {
            if let Some(rt) = self.steps.get_mut(step_id) {
                rt.status = OrchestrationStepStatus::WaitingDecisionGate;
            }
        }
        self.recompute_run_status();
        transitioned
    }

    /// Marks a ready `Pending` step as `Running` and increments its attempt count.
    pub fn mark_step_running(&mut self, step_id: &str) -> Result<(), OrchestrationRuntimeError> {
        if self.status.is_terminal() {
            return Err(OrchestrationRuntimeError::RunAlreadyTerminal { status: self.status });
        }
        if !self.plan_approved || self.status == OrchestrationRunStatus::AwaitingPlanApproval {
            return Err(OrchestrationRuntimeError::PlanNotApproved);
        }

        let step = self
            .step_def(step_id)
            .ok_or_else(|| OrchestrationRuntimeError::UnknownStep {
                step_id: step_id.to_string(),
            })?
            .clone();

        let rt = self
            .steps
            .get(step_id)
            .ok_or_else(|| OrchestrationRuntimeError::UnknownStep {
                step_id: step_id.to_string(),
            })?;

        if rt.status != OrchestrationStepStatus::Pending {
            return Err(OrchestrationRuntimeError::InvalidStepTransition {
                step_id: step_id.to_string(),
                current: rt.status,
                expected: "pending".to_string(),
            });
        }

        let unsatisfied = self.unsatisfied_dependencies(&step);
        if !unsatisfied.is_empty() {
            return Err(OrchestrationRuntimeError::DependenciesNotSatisfied {
                step_id: step_id.to_string(),
                unsatisfied,
            });
        }

        if self.step_needs_gate(&step, rt) {
            return Err(OrchestrationRuntimeError::DecisionGateNotApproved {
                step_id: step_id.to_string(),
            });
        }

        let running = self.running_step_count();
        let max_parallel = self.effective_max_parallel();
        if running >= max_parallel {
            return Err(OrchestrationRuntimeError::ConcurrencyLimitReached {
                running,
                max_parallel: self.plan.max_parallel,
            });
        }

        if let Some(rt_mut) = self.steps.get_mut(step_id) {
            rt_mut.status = OrchestrationStepStatus::Running;
            rt_mut.attempt = rt_mut.attempt.saturating_add(1);
            rt_mut.error = None;
        }
        self.status = OrchestrationRunStatus::Running;
        Ok(())
    }

    /// Approves the decision gate for a step in `WaitingDecisionGate`, making
    /// it dispatchable on the next `next_dispatchable_steps()` call and resuming
    /// the run to `Running`.
    pub fn approve_decision_gate(
        &mut self,
        step_id: &str,
        note: Option<String>,
    ) -> Result<(), OrchestrationRuntimeError> {
        if self.status.is_terminal() {
            return Err(OrchestrationRuntimeError::RunAlreadyTerminal { status: self.status });
        }
        if !self.plan_approved || self.status == OrchestrationRunStatus::AwaitingPlanApproval {
            return Err(OrchestrationRuntimeError::PlanNotApproved);
        }

        let step = self
            .step_def(step_id)
            .ok_or_else(|| OrchestrationRuntimeError::UnknownStep {
                step_id: step_id.to_string(),
            })?;
        if !step.requires_decision_gate {
            return Err(OrchestrationRuntimeError::DecisionGateNotRequired {
                step_id: step_id.to_string(),
            });
        }

        let rt = self
            .steps
            .get_mut(step_id)
            .ok_or_else(|| OrchestrationRuntimeError::UnknownStep {
                step_id: step_id.to_string(),
            })?;
        if rt.status != OrchestrationStepStatus::WaitingDecisionGate {
            return Err(OrchestrationRuntimeError::InvalidStepTransition {
                step_id: step_id.to_string(),
                current: rt.status,
                expected: "waiting_decision_gate".to_string(),
            });
        }

        rt.gate_approved = true;
        rt.gate_decision_note = note;
        rt.status = OrchestrationStepStatus::Pending;
        self.recompute_run_status();
        Ok(())
    }

    /// Rejects the decision gate for a step in `WaitingDecisionGate`.
    ///
    /// Marks the step `Canceled`, propagates `Skipped` to all transitive
    /// downstream dependents that have not started, and recomputes run status
    /// without killing independent branches. Returns the sorted list of
    /// downstream step IDs marked `Skipped`.
    pub fn reject_decision_gate(
        &mut self,
        step_id: &str,
        reason: Option<String>,
    ) -> Result<Vec<String>, OrchestrationRuntimeError> {
        if self.status.is_terminal() {
            return Err(OrchestrationRuntimeError::RunAlreadyTerminal { status: self.status });
        }
        if !self.plan_approved || self.status == OrchestrationRunStatus::AwaitingPlanApproval {
            return Err(OrchestrationRuntimeError::PlanNotApproved);
        }

        let step = self
            .step_def(step_id)
            .ok_or_else(|| OrchestrationRuntimeError::UnknownStep {
                step_id: step_id.to_string(),
            })?;
        if !step.requires_decision_gate {
            return Err(OrchestrationRuntimeError::DecisionGateNotRequired {
                step_id: step_id.to_string(),
            });
        }

        let rt = self
            .steps
            .get_mut(step_id)
            .ok_or_else(|| OrchestrationRuntimeError::UnknownStep {
                step_id: step_id.to_string(),
            })?;
        if rt.status != OrchestrationStepStatus::WaitingDecisionGate {
            return Err(OrchestrationRuntimeError::InvalidStepTransition {
                step_id: step_id.to_string(),
                current: rt.status,
                expected: "waiting_decision_gate".to_string(),
            });
        }

        rt.status = OrchestrationStepStatus::Canceled;
        rt.gate_decision_note = reason.clone();
        rt.error = reason;

        let skipped = self.skip_downstream_dependents(step_id);
        self.recompute_run_status();
        Ok(skipped)
    }

    /// Marks a `Running` step as `Succeeded` and recomputes run status.
    pub fn mark_step_succeeded(
        &mut self,
        step_id: &str,
        output_summary: Option<String>,
    ) -> Result<(), OrchestrationRuntimeError> {
        if self.status.is_terminal() {
            return Err(OrchestrationRuntimeError::RunAlreadyTerminal { status: self.status });
        }

        let rt = self
            .steps
            .get_mut(step_id)
            .ok_or_else(|| OrchestrationRuntimeError::UnknownStep {
                step_id: step_id.to_string(),
            })?;
        if rt.status != OrchestrationStepStatus::Running {
            return Err(OrchestrationRuntimeError::InvalidStepTransition {
                step_id: step_id.to_string(),
                current: rt.status,
                expected: "running".to_string(),
            });
        }

        rt.status = OrchestrationStepStatus::Succeeded;
        rt.output_summary = output_summary;
        rt.error = None;
        self.recompute_run_status();
        Ok(())
    }

    /// Marks a `Running` step as `Failed`, cascades `Skipped` to all transitive
    /// downstream `Pending`/`WaitingDecisionGate` dependents, and recomputes run
    /// status (`Failed` once no other steps remain `Running`).
    ///
    /// Returns the sorted list of downstream step IDs marked `Skipped`.
    pub fn mark_step_failed(&mut self, step_id: &str, error: String) -> Result<Vec<String>, OrchestrationRuntimeError> {
        if self.status.is_terminal() {
            return Err(OrchestrationRuntimeError::RunAlreadyTerminal { status: self.status });
        }

        let rt = self
            .steps
            .get_mut(step_id)
            .ok_or_else(|| OrchestrationRuntimeError::UnknownStep {
                step_id: step_id.to_string(),
            })?;
        if rt.status != OrchestrationStepStatus::Running {
            return Err(OrchestrationRuntimeError::InvalidStepTransition {
                step_id: step_id.to_string(),
                current: rt.status,
                expected: "running".to_string(),
            });
        }

        rt.status = OrchestrationStepStatus::Failed;
        rt.error = Some(error);

        let skipped = self.skip_downstream_dependents(step_id);
        self.recompute_run_status();
        Ok(skipped)
    }

    /// Cancels the orchestration run and marks all non-terminal steps `Canceled`.
    pub fn cancel_run(&mut self) -> Result<(), OrchestrationRuntimeError> {
        if self.status.is_terminal() {
            return Err(OrchestrationRuntimeError::RunAlreadyTerminal { status: self.status });
        }
        for rt in self.steps.values_mut() {
            if !rt.status.is_terminal() {
                rt.status = OrchestrationStepStatus::Canceled;
            }
        }
        self.status = OrchestrationRunStatus::Canceled;
        Ok(())
    }

    pub(crate) fn recompute_run_status(&mut self) {
        if self.status == OrchestrationRunStatus::Canceled {
            return;
        }
        if !self.plan_approved {
            self.status = OrchestrationRunStatus::AwaitingPlanApproval;
            return;
        }

        let running_count = self.running_step_count();
        if running_count > 0 {
            self.status = OrchestrationRunStatus::Running;
            return;
        }

        let has_failed = self
            .steps
            .values()
            .any(|rt| rt.status == OrchestrationStepStatus::Failed);
        if has_failed {
            self.status = OrchestrationRunStatus::Failed;
            return;
        }

        if self.has_any_dispatchable_step() {
            self.status = OrchestrationRunStatus::Running;
            return;
        }

        let has_waiting_gate = self
            .steps
            .values()
            .any(|rt| rt.status == OrchestrationStepStatus::WaitingDecisionGate);
        if has_waiting_gate {
            self.status = OrchestrationRunStatus::WaitingDecisionGate;
            return;
        }

        let has_pending = self
            .steps
            .values()
            .any(|rt| rt.status == OrchestrationStepStatus::Pending);
        if has_pending {
            self.status = OrchestrationRunStatus::Running;
            return;
        }

        let has_canceled = self
            .steps
            .values()
            .any(|rt| rt.status == OrchestrationStepStatus::Canceled);
        if has_canceled {
            self.status = OrchestrationRunStatus::Canceled;
        } else {
            self.status = OrchestrationRunStatus::Completed;
        }
    }

    fn effective_max_parallel(&self) -> usize {
        self.plan.max_parallel.max(1) as usize
    }

    fn running_step_count(&self) -> usize {
        self.steps
            .values()
            .filter(|rt| rt.status == OrchestrationStepStatus::Running)
            .count()
    }

    fn step_def(&self, step_id: &str) -> Option<&OrchestrationStep> {
        self.plan.steps.iter().find(|s| s.id == step_id)
    }

    fn step_wave_index(&self, step_id: &str) -> usize {
        for wave in &self.plan.waves {
            if wave.step_ids.iter().any(|id| id == step_id) {
                return wave.wave_index;
            }
        }
        usize::MAX
    }

    fn are_dependencies_succeeded(&self, step: &OrchestrationStep) -> bool {
        step.depends_on.iter().all(|dep| {
            self.steps
                .get(dep)
                .is_some_and(|rt| rt.status == OrchestrationStepStatus::Succeeded)
        })
    }

    fn unsatisfied_dependencies(&self, step: &OrchestrationStep) -> Vec<String> {
        let mut unsatisfied: Vec<String> = step
            .depends_on
            .iter()
            .filter(|dep| {
                !self
                    .steps
                    .get(dep.as_str())
                    .is_some_and(|rt| rt.status == OrchestrationStepStatus::Succeeded)
            })
            .cloned()
            .collect();
        unsatisfied.sort();
        unsatisfied
    }

    fn step_needs_gate(&self, step: &OrchestrationStep, rt: &OrchestrationStepRuntime) -> bool {
        step.requires_decision_gate && !rt.gate_approved
    }

    fn has_any_dispatchable_step(&self) -> bool {
        self.plan.steps.iter().any(|step| {
            self.steps.get(&step.id).is_some_and(|rt| {
                rt.status == OrchestrationStepStatus::Pending
                    && self.are_dependencies_succeeded(step)
                    && !self.step_needs_gate(step, rt)
            })
        })
    }

    fn skip_downstream_dependents(&mut self, root_step_id: &str) -> Vec<String> {
        let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for step in &self.plan.steps {
            for dep in &step.depends_on {
                dependents.entry(dep.clone()).or_default().push(step.id.clone());
            }
        }

        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut queue: VecDeque<String> = VecDeque::new();
        queue.push_back(root_step_id.to_string());

        while let Some(current) = queue.pop_front() {
            if let Some(children) = dependents.get(&current) {
                for child in children {
                    if visited.insert(child.clone()) {
                        queue.push_back(child.clone());
                    }
                }
            }
        }

        let mut skipped = Vec::new();
        for step_id in visited {
            if let Some(rt) = self.steps.get_mut(&step_id)
                && matches!(
                    rt.status,
                    OrchestrationStepStatus::Pending | OrchestrationStepStatus::WaitingDecisionGate
                )
            {
                rt.status = OrchestrationStepStatus::Skipped;
                skipped.push(step_id);
            }
        }
        skipped
    }
}
