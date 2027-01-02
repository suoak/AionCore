//! Async wave execution coordinator for natural-language orchestration.
//!
//! Drives an [`OrchestrationRunState`] to completion by dispatching ready steps
//! through an [`OrchestrationStepRunner`] on a `tokio::task::JoinSet`, honoring
//! `max_parallel`, pausing on plan approval and decision gates, and streaming
//! deterministic [`OrchestrationEvent`] diffs over `tokio::sync::broadcast`.
//!
//! Pure in-memory coordination: no SQLite migrations or HTTP routes live here.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{Mutex, Notify, broadcast};
use tokio::task::JoinSet;

use super::events::{OrchestrationEvent, diff_run_state_events};
use super::plan_schema::{OrchestrationPlan, OrchestrationStep};
use super::replan::OrchestrationReplanResult;
use super::runtime::{OrchestrationRunState, OrchestrationRunStatus, OrchestrationRuntimeError};
use super::validate::RawOrchestrationPlan;

/// Default capacity of the coordinator's `tokio::sync::broadcast` event channel.
pub const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Context passed to an [`OrchestrationStepRunner`] when executing a single step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepExecutionContext {
    pub step: OrchestrationStep,
    pub goal: String,
    pub dependency_outputs: BTreeMap<String, String>,
}

/// Result returned by an [`OrchestrationStepRunner`] for a completed step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepExecutionOutcome {
    Succeeded { output_summary: Option<String> },
    Failed { error: String },
}

/// Async executor abstraction for running a single orchestration step.
#[async_trait]
pub trait OrchestrationStepRunner: Send + Sync {
    async fn run_step(&self, ctx: StepExecutionContext) -> StepExecutionOutcome;
}

/// Coordinates async wave-by-wave execution of an [`OrchestrationRunState`].
pub struct OrchestrationCoordinator {
    state: Arc<Mutex<OrchestrationRunState>>,
    runner: Arc<dyn OrchestrationStepRunner>,
    event_tx: broadcast::Sender<OrchestrationEvent>,
    notify: Arc<Notify>,
}

impl OrchestrationCoordinator {
    /// Creates a new coordinator starting in `AwaitingPlanApproval`.
    pub fn new(plan: OrchestrationPlan, runner: Arc<dyn OrchestrationStepRunner>) -> Self {
        Self::from_state(OrchestrationRunState::new(plan), runner)
    }

    /// Creates a new coordinator wrapping an existing [`OrchestrationRunState`].
    pub fn from_state(state: OrchestrationRunState, runner: Arc<dyn OrchestrationStepRunner>) -> Self {
        let (event_tx, _) = broadcast::channel(DEFAULT_EVENT_CHANNEL_CAPACITY);
        Self {
            state: Arc::new(Mutex::new(state)),
            runner,
            event_tx,
            notify: Arc::new(Notify::new()),
        }
    }

    /// Subscribes to the coordinator's ordered stream of [`OrchestrationEvent`]s.
    pub fn subscribe(&self) -> broadcast::Receiver<OrchestrationEvent> {
        self.event_tx.subscribe()
    }

    /// Returns a cloned snapshot of the current [`OrchestrationRunState`].
    pub async fn snapshot(&self) -> OrchestrationRunState {
        self.state.lock().await.clone()
    }

    /// Approves the current plan so wave execution can begin or resume.
    pub async fn approve_plan(&self) -> Result<(), OrchestrationRuntimeError> {
        {
            let mut state = self.state.lock().await;
            let before = state.clone();
            state.approve_plan()?;
            self.emit_diff(&before, &state);
        }
        self.notify.notify_waiters();
        Ok(())
    }

    /// Approves a pending decision gate for `step_id`, making it dispatchable.
    pub async fn approve_decision_gate(
        &self,
        step_id: &str,
        note: Option<String>,
    ) -> Result<(), OrchestrationRuntimeError> {
        {
            let mut state = self.state.lock().await;
            let before = state.clone();
            state.approve_decision_gate(step_id, note)?;
            self.emit_diff(&before, &state);
        }
        self.notify.notify_waiters();
        Ok(())
    }

    /// Rejects a pending decision gate for `step_id`, cascading `Skipped` to
    /// downstream dependents.
    pub async fn reject_decision_gate(
        &self,
        step_id: &str,
        reason: Option<String>,
    ) -> Result<(), OrchestrationRuntimeError> {
        {
            let mut state = self.state.lock().await;
            let before = state.clone();
            state.reject_decision_gate(step_id, reason)?;
            self.emit_diff(&before, &state);
        }
        self.notify.notify_waiters();
        Ok(())
    }

    /// Applies a bounded replan to the run and wakes the execution loop.
    pub async fn apply_replan(
        &self,
        new_plan: RawOrchestrationPlan,
        reason: String,
    ) -> Result<OrchestrationReplanResult, OrchestrationRuntimeError> {
        let result = {
            let mut state = self.state.lock().await;
            let before = state.clone();
            let res = state.apply_bounded_replan(new_plan, reason)?;
            self.emit_diff(&before, &state);
            res
        };
        self.notify.notify_waiters();
        Ok(result)
    }

    /// Cancels the run (idempotent if already terminal) and wakes the loop so
    /// in-flight tasks are aborted promptly.
    pub async fn cancel(&self) {
        {
            let mut state = self.state.lock().await;
            if !state.status.is_terminal() {
                let before = state.clone();
                if state.cancel_run().is_ok() {
                    self.emit_diff(&before, &state);
                }
            }
        }
        self.notify.notify_waiters();
    }

    /// Drives the orchestration run until it reaches a terminal status
    /// (`Completed`, `Failed`, or `Canceled`), returning the final snapshot.
    pub async fn drive_to_completion(&self) -> OrchestrationRunState {
        let mut join_set: JoinSet<(String, StepExecutionOutcome)> = JoinSet::new();
        let mut in_flight: HashMap<tokio::task::Id, String> = HashMap::new();

        loop {
            // Register the wake future *before* locking state so no command
            // arriving between releasing the lock and entering `select!` can
            // lose its wakeup signal.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let (terminal_snapshot, to_spawn) = {
                let mut state = self.state.lock().await;

                if state.status.is_terminal() {
                    (Some(state.clone()), Vec::new())
                } else if !state.plan_approved {
                    (None, Vec::new())
                } else {
                    let before_gates = state.clone();
                    let gated = state.advance_gates();
                    if !gated.is_empty() || before_gates.status != state.status {
                        self.emit_diff(&before_gates, &state);
                    }

                    let mut contexts = Vec::new();
                    loop {
                        let ready_ids = state.next_dispatchable_steps();
                        if ready_ids.is_empty() {
                            break;
                        }
                        let mut dispatched_any = false;
                        for step_id in ready_ids {
                            let before_step = state.clone();
                            if state.mark_step_running(&step_id).is_ok() {
                                self.emit_diff(&before_step, &state);
                                if let Some(ctx) = build_step_context(&state, &step_id) {
                                    contexts.push(ctx);
                                    dispatched_any = true;
                                }
                            }
                        }
                        if !dispatched_any {
                            break;
                        }
                    }

                    if state.status.is_terminal() {
                        (Some(state.clone()), contexts)
                    } else {
                        (None, contexts)
                    }
                }
            };

            if let Some(final_state) = terminal_snapshot {
                if final_state.status == OrchestrationRunStatus::Canceled || !join_set.is_empty() {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                }
                return final_state;
            }

            for ctx in to_spawn {
                let step_id = ctx.step.id.clone();
                let tracked_id = step_id.clone();
                let runner = Arc::clone(&self.runner);
                let handle = join_set.spawn(async move {
                    let outcome = runner.run_step(ctx).await;
                    (step_id, outcome)
                });
                in_flight.insert(handle.id(), tracked_id);
            }

            if join_set.is_empty() {
                notified.await;
            } else {
                tokio::select! {
                    maybe_result = join_set.join_next() => {
                        if let Some(result) = maybe_result {
                            match result {
                                Ok((step_id, outcome)) => {
                                    in_flight.retain(|_, v| v != &step_id);
                                    self.record_step_outcome(&step_id, outcome).await;
                                }
                                Err(join_err) => {
                                    if let Some(step_id) = in_flight.remove(&join_err.id())
                                        && !join_err.is_cancelled()
                                    {
                                        self.record_step_outcome(
                                            &step_id,
                                            StepExecutionOutcome::Failed {
                                                error: format!("step runner task failed: {join_err}"),
                                            },
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                    }
                    () = notified => {
                        // Loop around to observe approval, gate resolution, replan, or cancellation.
                    }
                }
            }
        }
    }

    async fn record_step_outcome(&self, step_id: &str, outcome: StepExecutionOutcome) {
        let mut state = self.state.lock().await;
        if state.status.is_terminal() {
            // Ignore stale completions arriving after cancellation or terminal transition.
            return;
        }
        let before = state.clone();
        let res = match outcome {
            StepExecutionOutcome::Succeeded { output_summary } => state.mark_step_succeeded(step_id, output_summary),
            StepExecutionOutcome::Failed { error } => state.mark_step_failed(step_id, error).map(|_| ()),
        };
        if res.is_ok() {
            self.emit_diff(&before, &state);
        }
    }

    fn emit_diff(&self, before: &OrchestrationRunState, after: &OrchestrationRunState) {
        for event in diff_run_state_events(before, after) {
            let _ = self.event_tx.send(event);
        }
    }
}

fn build_step_context(state: &OrchestrationRunState, step_id: &str) -> Option<StepExecutionContext> {
    let step = state.plan.steps.iter().find(|s| s.id == step_id)?.clone();
    let mut dependency_outputs = BTreeMap::new();
    for dep_id in &step.depends_on {
        if let Some(summary) = state.steps.get(dep_id).and_then(|rt| rt.output_summary.as_ref()) {
            dependency_outputs.insert(dep_id.clone(), summary.clone());
        }
    }
    Some(StepExecutionContext {
        step,
        goal: state.plan.goal.clone(),
        dependency_outputs,
    })
}
