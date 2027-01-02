//! In-memory orchestration run manager.
//!
//! Owns active [`OrchestrationCoordinator`] runs together with their background
//! driver tasks, enforces strict per-owner isolation and a bounded number of
//! active runs, and exposes the read / subscribe / command surface that HTTP
//! handlers can plug straight into.
//!
//! Pure in-memory management: no SQLite migrations, routes or persistence live
//! here.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, broadcast};
use tokio::task::JoinHandle;

use super::coordinator::{OrchestrationCoordinator, OrchestrationStepRunner};
use super::events::OrchestrationEvent;
use super::plan_schema::OrchestrationPlan;
use super::replan::OrchestrationReplanResult;
use super::runtime::{
    OrchestrationRunState, OrchestrationRunStatus, OrchestrationRuntimeError, OrchestrationStepStatus,
};
use super::validate::RawOrchestrationPlan;

/// Default upper bound on the number of simultaneously active
/// (non-terminal) orchestration runs held by one manager.
pub const DEFAULT_MAX_ACTIVE_ORCHESTRATION_RUNS: usize = 32;

/// Maximum accepted length (in bytes) of a run ID or owner user ID.
pub const MAX_ORCHESTRATION_ID_LEN: usize = 128;

/// Errors returned by [`OrchestrationRunManager`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OrchestrationManagerError {
    /// No run with this ID is visible to the requesting owner. Also returned
    /// when the run exists but belongs to a different owner, so existence is
    /// never leaked across users.
    #[error("orchestration run '{0}' not found")]
    RunNotFound(String),
    /// A run with this ID already exists.
    #[error("orchestration run '{0}' already exists")]
    DuplicateRunId(String),
    /// The active-run cap has been reached.
    #[error("too many active orchestration runs (max_active is {max_active})")]
    TooManyActiveRuns { max_active: usize },
    /// The run ID is empty or otherwise invalid.
    #[error("invalid orchestration run id")]
    InvalidRunId,
    /// The owner user ID is empty or otherwise invalid.
    #[error("invalid orchestration owner user id")]
    InvalidOwner,
    /// The underlying run state machine rejected the command.
    #[error(transparent)]
    Runtime(#[from] OrchestrationRuntimeError),
}

/// Compact, serializable overview of one orchestration run.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct OrchestrationRunSummary {
    pub run_id: String,
    pub owner_user_id: String,
    pub goal: String,
    pub status: OrchestrationRunStatus,
    pub total_steps: usize,
    pub completed_steps: usize,
    pub waiting_gate_steps: usize,
    pub replan_count: u8,
}

impl OrchestrationRunSummary {
    fn from_state(run_id: &str, owner_user_id: &str, state: &OrchestrationRunState) -> Self {
        let completed_steps = state
            .steps
            .values()
            .filter(|step| step.status == OrchestrationStepStatus::Succeeded)
            .count();
        let waiting_gate_steps = state
            .steps
            .values()
            .filter(|step| step.status == OrchestrationStepStatus::WaitingDecisionGate)
            .count();
        Self {
            run_id: run_id.to_string(),
            owner_user_id: owner_user_id.to_string(),
            goal: state.plan.goal.clone(),
            status: state.status,
            total_steps: state.plan.steps.len(),
            completed_steps,
            waiting_gate_steps,
            replan_count: state.replan_count,
        }
    }
}

struct ManagedRun {
    owner_user_id: String,
    coordinator: Arc<OrchestrationCoordinator>,
    driver: Option<JoinHandle<OrchestrationRunState>>,
}

impl ManagedRun {
    /// Aborts the driver task if it is still running (used when the run is
    /// removed or the manager is dropped).
    fn abort_driver(&mut self) {
        if let Some(handle) = self.driver.take()
            && !handle.is_finished()
        {
            handle.abort();
        }
    }
}

/// Thread-safe, owner-isolated registry of in-memory orchestration runs.
pub struct OrchestrationRunManager {
    max_active_runs: usize,
    runs: Mutex<HashMap<String, ManagedRun>>,
}

impl Default for OrchestrationRunManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for OrchestrationRunManager {
    fn drop(&mut self) {
        for run in self.runs.get_mut().values_mut() {
            run.abort_driver();
        }
    }
}

fn validate_run_id(run_id: &str) -> Result<(), OrchestrationManagerError> {
    if is_valid_id(run_id) {
        Ok(())
    } else {
        Err(OrchestrationManagerError::InvalidRunId)
    }
}

fn validate_owner(owner_user_id: &str) -> Result<(), OrchestrationManagerError> {
    if is_valid_id(owner_user_id) {
        Ok(())
    } else {
        Err(OrchestrationManagerError::InvalidOwner)
    }
}

fn is_valid_id(id: &str) -> bool {
    !id.trim().is_empty() && id.len() <= MAX_ORCHESTRATION_ID_LEN && !id.chars().any(char::is_control)
}

impl OrchestrationRunManager {
    /// Creates a manager with [`DEFAULT_MAX_ACTIVE_ORCHESTRATION_RUNS`].
    pub fn new() -> Self {
        Self::with_max_active_runs(DEFAULT_MAX_ACTIVE_ORCHESTRATION_RUNS)
    }

    /// Creates a manager allowing at most `max_active_runs` simultaneously
    /// active (non-terminal) runs. A value of `0` is raised to `1`.
    pub fn with_max_active_runs(max_active_runs: usize) -> Self {
        Self {
            max_active_runs: max_active_runs.max(1),
            runs: Mutex::new(HashMap::new()),
        }
    }

    /// Returns the configured active-run cap.
    pub fn max_active_runs(&self) -> usize {
        self.max_active_runs
    }

    /// Creates a run owned by `owner_user_id`, spawns its background driver
    /// task (which waits for plan approval before dispatching any step) and
    /// returns the initial snapshot.
    ///
    /// Run IDs are globally unique. When `run_id` already exists for another
    /// owner the call fails with [`OrchestrationManagerError::RunNotFound`]
    /// instead of `DuplicateRunId`, so a caller cannot probe other users' IDs.
    pub async fn create_run(
        &self,
        owner_user_id: &str,
        run_id: &str,
        plan: OrchestrationPlan,
        runner: Arc<dyn OrchestrationStepRunner>,
    ) -> Result<OrchestrationRunState, OrchestrationManagerError> {
        validate_owner(owner_user_id)?;
        validate_run_id(run_id)?;

        let mut runs = self.runs.lock().await;

        if let Some(existing) = runs.get(run_id) {
            return if existing.owner_user_id == owner_user_id {
                Err(OrchestrationManagerError::DuplicateRunId(run_id.to_string()))
            } else {
                Err(OrchestrationManagerError::RunNotFound(run_id.to_string()))
            };
        }

        let mut active = 0usize;
        for run in runs.values() {
            if !run.coordinator.snapshot().await.status.is_terminal() {
                active += 1;
            }
        }
        if active >= self.max_active_runs {
            return Err(OrchestrationManagerError::TooManyActiveRuns {
                max_active: self.max_active_runs,
            });
        }

        let coordinator = Arc::new(OrchestrationCoordinator::new(plan, runner));
        let driver = {
            let coordinator = Arc::clone(&coordinator);
            tokio::spawn(async move { coordinator.drive_to_completion().await })
        };
        let snapshot = coordinator.snapshot().await;
        runs.insert(
            run_id.to_string(),
            ManagedRun {
                owner_user_id: owner_user_id.to_string(),
                coordinator,
                driver: Some(driver),
            },
        );
        Ok(snapshot)
    }

    /// Looks up a run, enforcing owner isolation. The manager lock is held only
    /// long enough to clone the coordinator handle.
    async fn lookup(
        &self,
        owner_user_id: &str,
        run_id: &str,
    ) -> Result<Arc<OrchestrationCoordinator>, OrchestrationManagerError> {
        validate_owner(owner_user_id)?;
        validate_run_id(run_id)?;
        let runs = self.runs.lock().await;
        match runs.get(run_id) {
            Some(run) if run.owner_user_id == owner_user_id => Ok(Arc::clone(&run.coordinator)),
            _ => Err(OrchestrationManagerError::RunNotFound(run_id.to_string())),
        }
    }

    /// Returns the current snapshot of an owned run.
    pub async fn get_snapshot(
        &self,
        owner_user_id: &str,
        run_id: &str,
    ) -> Result<OrchestrationRunState, OrchestrationManagerError> {
        let coordinator = self.lookup(owner_user_id, run_id).await?;
        Ok(coordinator.snapshot().await)
    }

    /// Subscribes to the live event stream of an owned run.
    pub async fn subscribe(
        &self,
        owner_user_id: &str,
        run_id: &str,
    ) -> Result<broadcast::Receiver<OrchestrationEvent>, OrchestrationManagerError> {
        let coordinator = self.lookup(owner_user_id, run_id).await?;
        Ok(coordinator.subscribe())
    }

    /// Approves the plan of an owned run.
    pub async fn approve_plan(&self, owner_user_id: &str, run_id: &str) -> Result<(), OrchestrationManagerError> {
        let coordinator = self.lookup(owner_user_id, run_id).await?;
        coordinator.approve_plan().await?;
        Ok(())
    }

    /// Approves a pending decision gate of an owned run.
    pub async fn approve_decision_gate(
        &self,
        owner_user_id: &str,
        run_id: &str,
        step_id: &str,
        note: Option<String>,
    ) -> Result<(), OrchestrationManagerError> {
        let coordinator = self.lookup(owner_user_id, run_id).await?;
        coordinator.approve_decision_gate(step_id, note).await?;
        Ok(())
    }

    /// Rejects a pending decision gate of an owned run.
    pub async fn reject_decision_gate(
        &self,
        owner_user_id: &str,
        run_id: &str,
        step_id: &str,
        reason: Option<String>,
    ) -> Result<(), OrchestrationManagerError> {
        let coordinator = self.lookup(owner_user_id, run_id).await?;
        coordinator.reject_decision_gate(step_id, reason).await?;
        Ok(())
    }

    /// Applies a bounded replan to an owned run.
    pub async fn apply_replan(
        &self,
        owner_user_id: &str,
        run_id: &str,
        new_plan: RawOrchestrationPlan,
        reason: String,
    ) -> Result<OrchestrationReplanResult, OrchestrationManagerError> {
        let coordinator = self.lookup(owner_user_id, run_id).await?;
        Ok(coordinator.apply_replan(new_plan, reason).await?)
    }

    /// Cancels an owned run. Idempotent for runs that are already terminal.
    pub async fn cancel(&self, owner_user_id: &str, run_id: &str) -> Result<(), OrchestrationManagerError> {
        let coordinator = self.lookup(owner_user_id, run_id).await?;
        coordinator.cancel().await;
        Ok(())
    }

    /// Lists all runs owned by `owner_user_id`, sorted by `run_id`.
    pub async fn list_runs_for_owner(&self, owner_user_id: &str) -> Vec<OrchestrationRunSummary> {
        if validate_owner(owner_user_id).is_err() {
            return Vec::new();
        }
        let owned: Vec<(String, Arc<OrchestrationCoordinator>)> = {
            let runs = self.runs.lock().await;
            runs.iter()
                .filter(|(_, run)| run.owner_user_id == owner_user_id)
                .map(|(id, run)| (id.clone(), Arc::clone(&run.coordinator)))
                .collect()
        };
        let mut summaries = Vec::with_capacity(owned.len());
        for (run_id, coordinator) in owned {
            let state = coordinator.snapshot().await;
            summaries.push(OrchestrationRunSummary::from_state(&run_id, owner_user_id, &state));
        }
        summaries.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        summaries
    }

    /// Removes terminal (`Completed` / `Failed` / `Canceled`) runs owned by
    /// `owner_user_id`, aborting any driver that has not yet exited, and
    /// returns how many runs were removed. Active runs and other owners' runs
    /// are left untouched.
    pub async fn prune_terminal_runs(&self, owner_user_id: &str) -> usize {
        if validate_owner(owner_user_id).is_err() {
            return 0;
        }
        let mut runs = self.runs.lock().await;
        let mut terminal_ids = Vec::new();
        for (id, run) in runs.iter() {
            if run.owner_user_id == owner_user_id && run.coordinator.snapshot().await.status.is_terminal() {
                terminal_ids.push(id.clone());
            }
        }
        for id in &terminal_ids {
            if let Some(mut run) = runs.remove(id) {
                run.abort_driver();
            }
        }
        terminal_ids.len()
    }

    /// Cancels every non-terminal run and waits for all driver tasks to exit.
    /// Entries are kept so owners can still read the final `Canceled` snapshot.
    pub async fn shutdown_all(&self) {
        let (coordinators, handles) = {
            let mut runs = self.runs.lock().await;
            let mut coordinators = Vec::with_capacity(runs.len());
            let mut handles = Vec::with_capacity(runs.len());
            for run in runs.values_mut() {
                coordinators.push(Arc::clone(&run.coordinator));
                if let Some(handle) = run.driver.take() {
                    handles.push(handle);
                }
            }
            (coordinators, handles)
        };
        for coordinator in coordinators {
            coordinator.cancel().await;
        }
        for handle in handles {
            let _ = handle.await;
        }
    }

    /// Returns the total number of stored runs across all owners (including
    /// terminal runs that have not been pruned).
    pub async fn stored_run_count(&self) -> usize {
        self.runs.lock().await.len()
    }
}
