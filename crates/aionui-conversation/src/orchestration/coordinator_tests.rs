//! Async tests for [`OrchestrationCoordinator`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{Mutex, Notify, broadcast};

use super::coordinator::{
    OrchestrationCoordinator, OrchestrationStepRunner, StepExecutionContext, StepExecutionOutcome,
};
use super::events::OrchestrationEvent;
use super::plan_schema::{OrchestrationPlan, OrchestrationStepKind, OrchestrationStepRisk};
use super::runtime::{OrchestrationRunStatus, OrchestrationStepStatus};
use super::validate::{RawOrchestrationPlan, RawOrchestrationStep, validate_and_schedule_plan};

fn raw_step(id: &str, title: &str, deps: &[&str], risk: OrchestrationStepRisk, gate: bool) -> RawOrchestrationStep {
    RawOrchestrationStep {
        id: Some(id.to_string()),
        title: Some(title.to_string()),
        description: Some(format!("Execute {title}")),
        depends_on: deps.iter().map(|d| (*d).to_string()).collect(),
        role: None,
        risk_level: Some(risk),
        requires_decision_gate: Some(gate),
        decision_gate_reason: gate.then(|| format!("Approval required for {id}")),
        estimated_kind: Some(OrchestrationStepKind::Work),
        workspace: None,
        acceptance: Vec::new(),
    }
}

fn build_plan(goal: &str, max_parallel: u32, steps: Vec<RawOrchestrationStep>) -> OrchestrationPlan {
    validate_and_schedule_plan(RawOrchestrationPlan {
        goal: Some(goal.to_string()),
        summary: Some("Test plan".to_string()),
        steps,
        gates: Vec::new(),
        max_parallel: Some(max_parallel),
        risks: Vec::new(),
    })
    .expect("test plan should be valid")
}

fn drain_events(rx: &mut broadcast::Receiver<OrchestrationEvent>) -> Vec<OrchestrationEvent> {
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        out.push(ev);
    }
    out
}

async fn wait_for_event<F>(rx: &mut broadcast::Receiver<OrchestrationEvent>, mut predicate: F) -> OrchestrationEvent
where
    F: FnMut(&OrchestrationEvent) -> bool,
{
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(ev) if predicate(&ev) => return ev,
                Ok(_) => continue,
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("event channel closed unexpectedly"),
            }
        }
    })
    .await
    .expect("timed out waiting for expected orchestration event")
}

struct DiamondRunner {
    active: AtomicUsize,
    peak_active: AtomicUsize,
    observed_deps: Mutex<BTreeMap<String, BTreeMap<String, String>>>,
    step_delay: Duration,
}

impl DiamondRunner {
    fn new(step_delay: Duration) -> Self {
        Self {
            active: AtomicUsize::new(0),
            peak_active: AtomicUsize::new(0),
            observed_deps: Mutex::new(BTreeMap::new()),
            step_delay,
        }
    }
}

#[async_trait]
impl OrchestrationStepRunner for DiamondRunner {
    async fn run_step(&self, ctx: StepExecutionContext) -> StepExecutionOutcome {
        let now_active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_active.fetch_max(now_active, Ordering::SeqCst);

        self.observed_deps
            .lock()
            .await
            .insert(ctx.step.id.clone(), ctx.dependency_outputs.clone());

        tokio::time::sleep(self.step_delay).await;
        self.active.fetch_sub(1, Ordering::SeqCst);

        StepExecutionOutcome::Succeeded {
            output_summary: Some(format!("output-from-{}", ctx.step.id)),
        }
    }
}

#[tokio::test]
async fn waits_for_plan_approval_enforces_max_parallel_and_passes_dependency_outputs() {
    // Wave 0: root
    // Wave 1: b1, b2, b3 (3 parallel branches, capped by max_parallel = 2)
    // Wave 2: join (depends on b1, b2, b3)
    let plan = build_plan(
        "Diamond DAG concurrency test",
        2,
        vec![
            raw_step("root", "Root step", &[], OrchestrationStepRisk::Low, false),
            raw_step("b1", "Branch 1", &["root"], OrchestrationStepRisk::Low, false),
            raw_step("b2", "Branch 2", &["root"], OrchestrationStepRisk::Low, false),
            raw_step("b3", "Branch 3", &["root"], OrchestrationStepRisk::Low, false),
            raw_step(
                "join",
                "Join step",
                &["b1", "b2", "b3"],
                OrchestrationStepRisk::Low,
                false,
            ),
        ],
    );

    let runner = Arc::new(DiamondRunner::new(Duration::from_millis(25)));
    let coordinator = Arc::new(OrchestrationCoordinator::new(plan, runner.clone()));
    let mut rx = coordinator.subscribe();

    let driver = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move { coordinator.drive_to_completion().await })
    };

    // Give the driver a chance to start; it must remain paused awaiting approval.
    tokio::time::sleep(Duration::from_millis(30)).await;
    let paused = coordinator.snapshot().await;
    assert_eq!(paused.status, OrchestrationRunStatus::AwaitingPlanApproval);
    assert_eq!(runner.peak_active.load(Ordering::SeqCst), 0);

    coordinator.approve_plan().await.expect("approve_plan should succeed");

    let final_state = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("driver should finish")
        .expect("driver task should not panic");

    assert_eq!(final_state.status, OrchestrationRunStatus::Completed);
    assert!(
        runner.peak_active.load(Ordering::SeqCst) <= 2,
        "peak concurrent steps exceeded max_parallel=2: {}",
        runner.peak_active.load(Ordering::SeqCst)
    );
    assert_eq!(
        runner.peak_active.load(Ordering::SeqCst),
        2,
        "expected wave 1 to utilize max_parallel=2"
    );

    // Verify upstream outputs were propagated into downstream dependency_outputs.
    let observed = runner.observed_deps.lock().await;
    assert!(observed.get("root").expect("root ran").is_empty());
    assert_eq!(
        observed.get("b1").expect("b1 ran").get("root").map(String::as_str),
        Some("output-from-root")
    );
    let join_deps = observed.get("join").expect("join ran");
    assert_eq!(join_deps.get("b1").map(String::as_str), Some("output-from-b1"));
    assert_eq!(join_deps.get("b2").map(String::as_str), Some("output-from-b2"));
    assert_eq!(join_deps.get("b3").map(String::as_str), Some("output-from-b3"));

    let events = drain_events(&mut rx);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, OrchestrationEvent::PlanApproved { replan_count: 0 }))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        OrchestrationEvent::RunFinished {
            status: OrchestrationRunStatus::Completed,
            succeeded_step_ids,
            failed_step_ids,
        } if succeeded_step_ids.len() == 5 && failed_step_ids.is_empty()
    )));
}

struct InstantOkRunner;

#[async_trait]
impl OrchestrationStepRunner for InstantOkRunner {
    async fn run_step(&self, ctx: StepExecutionContext) -> StepExecutionOutcome {
        StepExecutionOutcome::Succeeded {
            output_summary: Some(format!("done:{}", ctx.step.id)),
        }
    }
}

#[tokio::test]
async fn high_risk_step_pauses_at_decision_gate_and_resumes_after_approval() {
    let plan = build_plan(
        "Deploy after review",
        2,
        vec![
            raw_step("prep", "Prepare artifacts", &[], OrchestrationStepRisk::Low, false),
            raw_step(
                "release",
                "Release package",
                &["prep"],
                OrchestrationStepRisk::High,
                true,
            ),
            raw_step(
                "verify",
                "Verify output",
                &["release"],
                OrchestrationStepRisk::Low,
                false,
            ),
        ],
    );

    let coordinator = Arc::new(OrchestrationCoordinator::new(plan, Arc::new(InstantOkRunner)));
    let mut rx = coordinator.subscribe();

    let driver = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move { coordinator.drive_to_completion().await })
    };

    coordinator.approve_plan().await.expect("approve_plan");

    let opened = wait_for_event(
        &mut rx,
        |ev| matches!(ev, OrchestrationEvent::DecisionGateOpened { step_id, .. } if step_id == "release"),
    )
    .await;
    assert!(matches!(
        opened,
        OrchestrationEvent::DecisionGateOpened { ref step_id, .. } if step_id == "release"
    ));

    let waiting = coordinator.snapshot().await;
    assert_eq!(waiting.status, OrchestrationRunStatus::WaitingDecisionGate);
    assert_eq!(
        waiting.steps.get("release").unwrap().status,
        OrchestrationStepStatus::WaitingDecisionGate
    );

    coordinator
        .approve_decision_gate("release", Some("looks good".to_string()))
        .await
        .expect("approve_decision_gate");

    let resolved = wait_for_event(&mut rx, |ev| {
        matches!(
            ev,
            OrchestrationEvent::DecisionGateResolved {
                step_id,
                approved: true,
                ..
            } if step_id == "release"
        )
    })
    .await;
    assert!(matches!(
        resolved,
        OrchestrationEvent::DecisionGateResolved {
            approved: true,
            note: Some(ref n),
            ..
        } if n == "looks good"
    ));

    let final_state = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("driver should complete")
        .expect("driver join");

    assert_eq!(final_state.status, OrchestrationRunStatus::Completed);
    assert_eq!(
        final_state.steps.get("verify").unwrap().status,
        OrchestrationStepStatus::Succeeded
    );
}

#[tokio::test]
async fn rejecting_decision_gate_cascades_skipped_to_downstream_and_finishes() {
    let plan = build_plan(
        "Reject gate test",
        2,
        vec![
            raw_step("prep", "Prepare", &[], OrchestrationStepRisk::Low, false),
            raw_step(
                "gate_step",
                "Publish externally",
                &["prep"],
                OrchestrationStepRisk::High,
                true,
            ),
            raw_step(
                "after_gate",
                "Post-publish check",
                &["gate_step"],
                OrchestrationStepRisk::Low,
                false,
            ),
        ],
    );

    let coordinator = Arc::new(OrchestrationCoordinator::new(plan, Arc::new(InstantOkRunner)));
    let mut rx = coordinator.subscribe();

    let driver = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move { coordinator.drive_to_completion().await })
    };

    coordinator.approve_plan().await.expect("approve_plan");

    wait_for_event(
        &mut rx,
        |ev| matches!(ev, OrchestrationEvent::DecisionGateOpened { step_id, .. } if step_id == "gate_step"),
    )
    .await;

    coordinator
        .reject_decision_gate("gate_step", Some("not ready".to_string()))
        .await
        .expect("reject_decision_gate");

    let final_state = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("driver should finish without hanging")
        .expect("driver join");

    assert_eq!(final_state.status, OrchestrationRunStatus::Canceled);
    assert_eq!(
        final_state.steps.get("prep").unwrap().status,
        OrchestrationStepStatus::Succeeded
    );
    assert_eq!(
        final_state.steps.get("gate_step").unwrap().status,
        OrchestrationStepStatus::Canceled
    );
    assert_eq!(
        final_state.steps.get("after_gate").unwrap().status,
        OrchestrationStepStatus::Skipped
    );

    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        OrchestrationEvent::DecisionGateResolved {
            step_id,
            approved: false,
            ..
        } if step_id == "gate_step"
    )));
}

struct PartialFailRunner;

#[async_trait]
impl OrchestrationStepRunner for PartialFailRunner {
    async fn run_step(&self, ctx: StepExecutionContext) -> StepExecutionOutcome {
        match ctx.step.id.as_str() {
            "fail_branch" => {
                tokio::time::sleep(Duration::from_millis(10)).await;
                StepExecutionOutcome::Failed {
                    error: "boom".to_string(),
                }
            }
            "ok_sibling" => {
                tokio::time::sleep(Duration::from_millis(40)).await;
                StepExecutionOutcome::Succeeded {
                    output_summary: Some("sibling-ok".to_string()),
                }
            }
            other => StepExecutionOutcome::Succeeded {
                output_summary: Some(format!("ok-{other}")),
            },
        }
    }
}

#[tokio::test]
async fn step_failure_cascades_skipped_lets_sibling_finish_and_emits_run_finished() {
    let plan = build_plan(
        "Failure cascade test",
        2,
        vec![
            raw_step("fail_branch", "Failing branch", &[], OrchestrationStepRisk::Low, false),
            raw_step("ok_sibling", "Healthy sibling", &[], OrchestrationStepRisk::Low, false),
            raw_step(
                "downstream",
                "Dependent step",
                &["fail_branch"],
                OrchestrationStepRisk::Low,
                false,
            ),
        ],
    );

    let coordinator = Arc::new(OrchestrationCoordinator::new(plan, Arc::new(PartialFailRunner)));
    let mut rx = coordinator.subscribe();

    let driver = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move { coordinator.drive_to_completion().await })
    };

    coordinator.approve_plan().await.expect("approve_plan");

    let final_state = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("driver should finish")
        .expect("driver join");

    assert_eq!(final_state.status, OrchestrationRunStatus::Failed);
    assert_eq!(
        final_state.steps.get("fail_branch").unwrap().status,
        OrchestrationStepStatus::Failed
    );
    assert_eq!(
        final_state.steps.get("ok_sibling").unwrap().status,
        OrchestrationStepStatus::Succeeded
    );
    assert_eq!(
        final_state.steps.get("downstream").unwrap().status,
        OrchestrationStepStatus::Skipped
    );

    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        OrchestrationEvent::RunFinished {
            status: OrchestrationRunStatus::Failed,
            succeeded_step_ids,
            failed_step_ids,
        } if succeeded_step_ids == &vec!["ok_sibling".to_string()]
            && failed_step_ids == &vec!["fail_branch".to_string()]
    )));
}

struct BlockingRunner {
    started: Arc<Notify>,
    aborted_count: Arc<AtomicUsize>,
}

struct AbortGuard(Arc<AtomicUsize>);

impl Drop for AbortGuard {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

#[async_trait]
impl OrchestrationStepRunner for BlockingRunner {
    async fn run_step(&self, _ctx: StepExecutionContext) -> StepExecutionOutcome {
        let _guard = AbortGuard(Arc::clone(&self.aborted_count));
        self.started.notify_waiters();
        std::future::pending::<()>().await;
        unreachable!()
    }
}

#[tokio::test]
async fn cancel_while_running_aborts_in_flight_tasks_and_exits_canceled() {
    let plan = build_plan(
        "Cancel in-flight test",
        2,
        vec![
            raw_step("s1", "Slow step 1", &[], OrchestrationStepRisk::Low, false),
            raw_step("s2", "Slow step 2", &[], OrchestrationStepRisk::Low, false),
        ],
    );

    let started = Arc::new(Notify::new());
    let aborted_count = Arc::new(AtomicUsize::new(0));
    let runner = Arc::new(BlockingRunner {
        started: Arc::clone(&started),
        aborted_count: Arc::clone(&aborted_count),
    });

    let coordinator = Arc::new(OrchestrationCoordinator::new(plan, runner));
    let mut rx = coordinator.subscribe();

    let driver = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move { coordinator.drive_to_completion().await })
    };

    coordinator.approve_plan().await.expect("approve_plan");

    // Wait until at least one step is actively running.
    wait_for_event(&mut rx, |ev| {
        matches!(
            ev,
            OrchestrationEvent::StepStatusChanged {
                to: OrchestrationStepStatus::Running,
                ..
            }
        )
    })
    .await;

    coordinator.cancel().await;

    let final_state = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("driver should exit promptly after cancel")
        .expect("driver join");

    assert_eq!(final_state.status, OrchestrationRunStatus::Canceled);
    assert_eq!(
        final_state.steps.get("s1").unwrap().status,
        OrchestrationStepStatus::Canceled
    );
    assert_eq!(
        final_state.steps.get("s2").unwrap().status,
        OrchestrationStepStatus::Canceled
    );
    assert!(
        aborted_count.load(Ordering::SeqCst) >= 1,
        "in-flight step task(s) should have been aborted and dropped"
    );

    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        OrchestrationEvent::RunFinished {
            status: OrchestrationRunStatus::Canceled,
            ..
        }
    )));
}

#[tokio::test]
async fn apply_replan_while_waiting_gate_preserves_succeeded_steps_and_completes() {
    let plan = build_plan(
        "Initial plan with gate",
        2,
        vec![
            raw_step("prep", "Prepare", &[], OrchestrationStepRisk::Low, false),
            raw_step("risky", "Deploy", &["prep"], OrchestrationStepRisk::High, true),
        ],
    );

    let coordinator = Arc::new(OrchestrationCoordinator::new(plan, Arc::new(InstantOkRunner)));
    let mut rx = coordinator.subscribe();

    let driver = {
        let coordinator = Arc::clone(&coordinator);
        tokio::spawn(async move { coordinator.drive_to_completion().await })
    };

    coordinator.approve_plan().await.expect("approve_plan");

    wait_for_event(
        &mut rx,
        |ev| matches!(ev, OrchestrationEvent::DecisionGateOpened { step_id, .. } if step_id == "risky"),
    )
    .await;

    // Replan to replace the risky step with a low-risk local verification step.
    let replan_res = coordinator
        .apply_replan(
            RawOrchestrationPlan {
                goal: Some("Replanned safe goal".to_string()),
                summary: Some("Safe alternative".to_string()),
                steps: vec![
                    raw_step("prep", "Prepare", &[], OrchestrationStepRisk::Low, false),
                    raw_step(
                        "safe_finish",
                        "Local check",
                        &["prep"],
                        OrchestrationStepRisk::Low,
                        false,
                    ),
                ],
                gates: Vec::new(),
                max_parallel: Some(2),
                risks: Vec::new(),
            },
            "Switch to safe local check".to_string(),
        )
        .await
        .expect("apply_replan should succeed");

    assert_eq!(replan_res.replan_count, 1);
    assert_eq!(replan_res.preserved_step_ids, vec!["prep".to_string()]);
    assert!(!replan_res.requires_plan_approval);

    let final_state = tokio::time::timeout(Duration::from_secs(5), driver)
        .await
        .expect("driver should complete after replan")
        .expect("driver join");

    assert_eq!(final_state.status, OrchestrationRunStatus::Completed);
    assert_eq!(
        final_state.steps.get("prep").unwrap().status,
        OrchestrationStepStatus::Succeeded
    );
    assert_eq!(
        final_state.steps.get("safe_finish").unwrap().status,
        OrchestrationStepStatus::Succeeded
    );

    let events = drain_events(&mut rx);
    assert!(events.iter().any(|e| matches!(
        e,
        OrchestrationEvent::ReplanApplied {
            replan_count: 1,
            requires_plan_approval: false,
            ..
        }
    )));
}
