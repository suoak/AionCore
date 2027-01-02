//! Async tests for [`OrchestrationRunManager`].

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::broadcast;

use super::coordinator::{OrchestrationStepRunner, StepExecutionContext, StepExecutionOutcome};
use super::events::OrchestrationEvent;
use super::manager::{OrchestrationManagerError, OrchestrationRunManager};
use super::plan_schema::{OrchestrationPlan, OrchestrationStepKind, OrchestrationStepRisk};
use super::runtime::{OrchestrationRunStatus, OrchestrationRuntimeError, OrchestrationStepStatus};
use super::validate::{RawOrchestrationPlan, RawOrchestrationStep, validate_and_schedule_plan};

fn raw_step(id: &str, deps: &[&str], risk: OrchestrationStepRisk, gate: bool) -> RawOrchestrationStep {
    RawOrchestrationStep {
        id: Some(id.to_string()),
        title: Some(format!("Step {id}")),
        description: Some(format!("Execute {id}")),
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

fn simple_plan(goal: &str) -> OrchestrationPlan {
    validate_and_schedule_plan(RawOrchestrationPlan {
        goal: Some(goal.to_string()),
        summary: Some("Test plan".to_string()),
        steps: vec![
            raw_step("a", &[], OrchestrationStepRisk::Low, false),
            raw_step("b", &["a"], OrchestrationStepRisk::Low, false),
        ],
        gates: Vec::new(),
        max_parallel: Some(2),
        risks: Vec::new(),
    })
    .expect("valid plan")
}

fn gated_plan(goal: &str) -> OrchestrationPlan {
    validate_and_schedule_plan(RawOrchestrationPlan {
        goal: Some(goal.to_string()),
        summary: Some("Gated plan".to_string()),
        steps: vec![
            raw_step("prep", &[], OrchestrationStepRisk::Low, false),
            raw_step("release", &["prep"], OrchestrationStepRisk::High, true),
            raw_step("verify", &["release"], OrchestrationStepRisk::Low, false),
        ],
        gates: Vec::new(),
        max_parallel: Some(2),
        risks: Vec::new(),
    })
    .expect("valid plan")
}

/// Runner whose steps block until the test releases them, so a run can be
/// observed mid-execution.
struct GatedRunner {
    release: tokio::sync::Notify,
}

#[async_trait]
impl OrchestrationStepRunner for GatedRunner {
    async fn run_step(&self, ctx: StepExecutionContext) -> StepExecutionOutcome {
        self.release.notified().await;
        StepExecutionOutcome::Succeeded {
            output_summary: Some(format!("done:{}", ctx.step.id)),
        }
    }
}

struct OkRunner;

#[async_trait]
impl OrchestrationStepRunner for OkRunner {
    async fn run_step(&self, ctx: StepExecutionContext) -> StepExecutionOutcome {
        tokio::time::sleep(Duration::from_millis(5)).await;
        StepExecutionOutcome::Succeeded {
            output_summary: Some(format!("done:{}", ctx.step.id)),
        }
    }
}

fn runner() -> Arc<dyn OrchestrationStepRunner> {
    Arc::new(OkRunner)
}

async fn wait_for_status(
    manager: &OrchestrationRunManager,
    owner: &str,
    run_id: &str,
    predicate: impl Fn(OrchestrationRunStatus) -> bool,
) -> OrchestrationRunStatus {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = manager.get_snapshot(owner, run_id).await.expect("snapshot").status;
            if predicate(status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for run status")
}

async fn wait_for_event(
    rx: &mut broadcast::Receiver<OrchestrationEvent>,
    mut predicate: impl FnMut(&OrchestrationEvent) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await {
                Ok(ev) if predicate(&ev) => return,
                Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => panic!("event channel closed"),
            }
        }
    })
    .await
    .expect("timed out waiting for event");
}

#[tokio::test]
async fn create_approve_complete_snapshot_and_list() {
    let manager = OrchestrationRunManager::new();
    let initial = manager
        .create_run("alice", "run-b", simple_plan("Goal B"), runner())
        .await
        .expect("create");
    assert_eq!(initial.status, OrchestrationRunStatus::AwaitingPlanApproval);
    manager
        .create_run("alice", "run-a", simple_plan("Goal A"), runner())
        .await
        .expect("create");
    manager
        .create_run("bob", "run-c", simple_plan("Goal C"), runner())
        .await
        .expect("create");

    // Nothing runs before approval.
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        manager.get_snapshot("alice", "run-b").await.unwrap().status,
        OrchestrationRunStatus::AwaitingPlanApproval
    );

    let mut rx = manager.subscribe("alice", "run-b").await.expect("subscribe");
    manager.approve_plan("alice", "run-b").await.expect("approve");
    wait_for_event(&mut rx, |ev| {
        matches!(
            ev,
            OrchestrationEvent::RunFinished {
                status: OrchestrationRunStatus::Completed,
                ..
            }
        )
    })
    .await;

    let status = wait_for_status(&manager, "alice", "run-b", OrchestrationRunStatus::is_terminal).await;
    assert_eq!(status, OrchestrationRunStatus::Completed);
    let snap = manager.get_snapshot("alice", "run-b").await.unwrap();
    assert!(
        snap.steps
            .values()
            .all(|s| s.status == OrchestrationStepStatus::Succeeded)
    );

    let list = manager.list_runs_for_owner("alice").await;
    assert_eq!(
        list.iter().map(|s| s.run_id.as_str()).collect::<Vec<_>>(),
        vec!["run-a", "run-b"]
    );
    let b = &list[1];
    assert_eq!(b.owner_user_id, "alice");
    assert_eq!(b.goal, "Goal B");
    assert_eq!(b.status, OrchestrationRunStatus::Completed);
    assert_eq!(b.total_steps, 2);
    assert_eq!(b.completed_steps, 2);
    assert_eq!(b.waiting_gate_steps, 0);
    assert_eq!(b.replan_count, 0);
    assert_eq!(list[0].status, OrchestrationRunStatus::AwaitingPlanApproval);
    assert_eq!(list[0].completed_steps, 0);

    let bob = manager.list_runs_for_owner("bob").await;
    assert_eq!(bob.len(), 1);
    assert_eq!(bob[0].run_id, "run-c");
    assert!(manager.list_runs_for_owner("carol").await.is_empty());

    manager.shutdown_all().await;
}

#[tokio::test]
async fn owner_isolation_hides_other_users_runs() {
    let manager = OrchestrationRunManager::new();
    manager
        .create_run("alice", "secret", simple_plan("Alice goal"), runner())
        .await
        .unwrap();

    let not_found = Err(OrchestrationManagerError::RunNotFound("secret".to_string()));
    assert_eq!(manager.get_snapshot("bob", "secret").await.map(|_| ()), not_found);
    assert_eq!(manager.subscribe("bob", "secret").await.map(|_| ()), not_found);
    assert_eq!(manager.approve_plan("bob", "secret").await, not_found);
    assert_eq!(
        manager.approve_decision_gate("bob", "secret", "a", None).await,
        not_found
    );
    assert_eq!(
        manager.reject_decision_gate("bob", "secret", "a", None).await,
        not_found
    );
    assert_eq!(manager.cancel("bob", "secret").await, not_found);
    // Unknown run id yields the identical error, so existence is not leaked.
    assert_eq!(
        manager.get_snapshot("bob", "missing").await.map(|_| ()),
        Err(OrchestrationManagerError::RunNotFound("missing".to_string()))
    );
    // Creating with another owner's run id does not reveal the duplicate.
    assert_eq!(
        manager
            .create_run("bob", "secret", simple_plan("Bob goal"), runner())
            .await
            .map(|_| ()),
        not_found
    );

    // Alice's run is untouched.
    let snap = manager.get_snapshot("alice", "secret").await.unwrap();
    assert_eq!(snap.status, OrchestrationRunStatus::AwaitingPlanApproval);
    assert_eq!(snap.plan.goal, "Alice goal");
    manager.shutdown_all().await;
}

#[tokio::test]
async fn invalid_ids_are_rejected() {
    let manager = OrchestrationRunManager::new();
    assert_eq!(
        manager
            .create_run("alice", "   ", simple_plan("g"), runner())
            .await
            .map(|_| ()),
        Err(OrchestrationManagerError::InvalidRunId)
    );
    assert_eq!(
        manager
            .create_run("", "run", simple_plan("g"), runner())
            .await
            .map(|_| ()),
        Err(OrchestrationManagerError::InvalidOwner)
    );
    assert_eq!(
        manager.get_snapshot("alice", "").await.map(|_| ()),
        Err(OrchestrationManagerError::InvalidRunId)
    );
    assert_eq!(manager.stored_run_count().await, 0);
}

#[tokio::test]
async fn duplicate_run_id_is_rejected() {
    let manager = OrchestrationRunManager::new();
    manager
        .create_run("alice", "dup", simple_plan("first"), runner())
        .await
        .unwrap();
    assert_eq!(
        manager
            .create_run("alice", "dup", simple_plan("second"), runner())
            .await
            .map(|_| ()),
        Err(OrchestrationManagerError::DuplicateRunId("dup".to_string()))
    );
    assert_eq!(manager.get_snapshot("alice", "dup").await.unwrap().plan.goal, "first");
    assert_eq!(manager.stored_run_count().await, 1);
    manager.shutdown_all().await;
}

#[tokio::test]
async fn active_run_cap_is_enforced_until_runs_finish_or_are_pruned() {
    let manager = OrchestrationRunManager::with_max_active_runs(2);
    assert_eq!(manager.max_active_runs(), 2);
    manager
        .create_run("alice", "r1", simple_plan("1"), runner())
        .await
        .unwrap();
    manager
        .create_run("bob", "r2", simple_plan("2"), runner())
        .await
        .unwrap();
    assert_eq!(
        manager
            .create_run("alice", "r3", simple_plan("3"), runner())
            .await
            .map(|_| ()),
        Err(OrchestrationManagerError::TooManyActiveRuns { max_active: 2 })
    );

    // Finishing a run frees a slot even before it is pruned.
    manager.approve_plan("alice", "r1").await.unwrap();
    wait_for_status(&manager, "alice", "r1", |s| s == OrchestrationRunStatus::Completed).await;
    manager
        .create_run("alice", "r3", simple_plan("3"), runner())
        .await
        .expect("slot freed by finished run");

    // Canceling an active run also frees a slot.
    assert!(matches!(
        manager.create_run("alice", "r4", simple_plan("4"), runner()).await,
        Err(OrchestrationManagerError::TooManyActiveRuns { .. })
    ));
    manager.cancel("bob", "r2").await.unwrap();
    wait_for_status(&manager, "bob", "r2", |s| s == OrchestrationRunStatus::Canceled).await;
    manager
        .create_run("alice", "r4", simple_plan("4"), runner())
        .await
        .expect("slot freed by canceled run");
    manager.shutdown_all().await;
}

#[tokio::test]
async fn decision_gate_approve_and_reject_through_manager() {
    let manager = OrchestrationRunManager::new();
    manager
        .create_run("alice", "approve", gated_plan("Approve gate"), runner())
        .await
        .unwrap();
    manager
        .create_run("alice", "reject", gated_plan("Reject gate"), runner())
        .await
        .unwrap();

    let mut rx = manager.subscribe("alice", "approve").await.unwrap();
    manager.approve_plan("alice", "approve").await.unwrap();
    manager.approve_plan("alice", "reject").await.unwrap();
    wait_for_event(
        &mut rx,
        |ev| matches!(ev, OrchestrationEvent::DecisionGateOpened { step_id, .. } if step_id == "release"),
    )
    .await;
    wait_for_status(&manager, "alice", "approve", |s| {
        s == OrchestrationRunStatus::WaitingDecisionGate
    })
    .await;
    wait_for_status(&manager, "alice", "reject", |s| {
        s == OrchestrationRunStatus::WaitingDecisionGate
    })
    .await;

    let listed = manager.list_runs_for_owner("alice").await;
    assert!(
        listed
            .iter()
            .all(|s| s.waiting_gate_steps == 1 && s.completed_steps == 1)
    );

    // Other owners cannot resolve the gate.
    assert_eq!(
        manager
            .approve_decision_gate("mallory", "approve", "release", None)
            .await,
        Err(OrchestrationManagerError::RunNotFound("approve".to_string()))
    );

    manager
        .approve_decision_gate("alice", "approve", "release", Some("ok".to_string()))
        .await
        .unwrap();
    manager
        .reject_decision_gate("alice", "reject", "release", Some("no".to_string()))
        .await
        .unwrap();

    assert_eq!(
        wait_for_status(&manager, "alice", "approve", OrchestrationRunStatus::is_terminal).await,
        OrchestrationRunStatus::Completed
    );
    wait_for_status(&manager, "alice", "reject", OrchestrationRunStatus::is_terminal).await;

    let approved = manager.get_snapshot("alice", "approve").await.unwrap();
    assert_eq!(approved.steps["verify"].status, OrchestrationStepStatus::Succeeded);
    assert_eq!(approved.steps["release"].gate_decision_note.as_deref(), Some("ok"));

    let rejected = manager.get_snapshot("alice", "reject").await.unwrap();
    assert_eq!(rejected.steps["release"].status, OrchestrationStepStatus::Canceled);
    assert_eq!(rejected.steps["verify"].status, OrchestrationStepStatus::Skipped);

    // Resolving a gate that is no longer pending surfaces the runtime error.
    assert!(matches!(
        manager.approve_decision_gate("alice", "approve", "release", None).await,
        Err(OrchestrationManagerError::Runtime(_))
    ));
    manager.shutdown_all().await;
}

#[tokio::test]
async fn apply_replan_through_manager_is_owner_scoped() {
    let manager = OrchestrationRunManager::new();
    manager
        .create_run("alice", "rp", simple_plan("Original"), runner())
        .await
        .unwrap();
    let new_plan = RawOrchestrationPlan {
        goal: Some("Replanned".to_string()),
        summary: Some("New".to_string()),
        steps: vec![raw_step("x", &[], OrchestrationStepRisk::Low, false)],
        gates: Vec::new(),
        max_parallel: Some(1),
        risks: Vec::new(),
    };
    assert_eq!(
        manager
            .apply_replan("bob", "rp", new_plan.clone(), "reason".to_string())
            .await
            .map(|_| ()),
        Err(OrchestrationManagerError::RunNotFound("rp".to_string()))
    );
    assert!(matches!(
        manager
            .apply_replan("alice", "rp", new_plan.clone(), "  ".to_string())
            .await,
        Err(OrchestrationManagerError::Runtime(
            OrchestrationRuntimeError::EmptyReplanReason
        ))
    ));
    let result = manager
        .apply_replan("alice", "rp", new_plan, "adjust".to_string())
        .await
        .unwrap();
    assert_eq!(result.replan_count, 1);
    assert_eq!(manager.list_runs_for_owner("alice").await[0].replan_count, 1);
    manager.shutdown_all().await;
}

#[tokio::test]
async fn prune_removes_only_terminal_runs_of_that_owner() {
    let manager = OrchestrationRunManager::new();
    manager
        .create_run("alice", "done", simple_plan("done"), runner())
        .await
        .unwrap();
    manager
        .create_run("alice", "active", simple_plan("active"), runner())
        .await
        .unwrap();
    manager
        .create_run("bob", "bob-done", simple_plan("bob"), runner())
        .await
        .unwrap();

    manager.approve_plan("alice", "done").await.unwrap();
    manager.approve_plan("bob", "bob-done").await.unwrap();
    wait_for_status(&manager, "alice", "done", |s| s == OrchestrationRunStatus::Completed).await;
    wait_for_status(&manager, "bob", "bob-done", |s| s == OrchestrationRunStatus::Completed).await;

    assert_eq!(manager.prune_terminal_runs("alice").await, 1);
    assert_eq!(
        manager.get_snapshot("alice", "done").await.map(|_| ()),
        Err(OrchestrationManagerError::RunNotFound("done".to_string()))
    );
    assert!(manager.get_snapshot("alice", "active").await.is_ok());
    assert!(manager.get_snapshot("bob", "bob-done").await.is_ok());
    assert_eq!(manager.prune_terminal_runs("alice").await, 0);
    assert_eq!(manager.prune_terminal_runs("nobody").await, 0);
    assert_eq!(manager.stored_run_count().await, 2);

    assert_eq!(manager.prune_terminal_runs("bob").await, 1);
    assert_eq!(manager.stored_run_count().await, 1);
    manager.shutdown_all().await;
}

#[tokio::test]
async fn shutdown_all_cancels_active_runs_cleanly() {
    let manager = Arc::new(OrchestrationRunManager::new());
    for id in ["s2", "s3"] {
        manager
            .create_run("alice", id, simple_plan(id), runner())
            .await
            .unwrap();
    }
    // s1 is held mid-execution by a gated runner; s3 runs to completion.
    let gated = Arc::new(GatedRunner {
        release: tokio::sync::Notify::new(),
    });
    manager
        .create_run("alice", "s1", simple_plan("s1"), gated.clone())
        .await
        .unwrap();
    manager.approve_plan("alice", "s1").await.unwrap();
    manager.approve_plan("alice", "s3").await.unwrap();
    wait_for_status(&manager, "alice", "s1", |s| s == OrchestrationRunStatus::Running).await;
    wait_for_status(&manager, "alice", "s3", |s| s == OrchestrationRunStatus::Completed).await;

    tokio::time::timeout(Duration::from_secs(5), manager.shutdown_all())
        .await
        .expect("shutdown should finish promptly");

    assert_eq!(
        manager.get_snapshot("alice", "s1").await.unwrap().status,
        OrchestrationRunStatus::Canceled
    );
    assert_eq!(
        manager.get_snapshot("alice", "s2").await.unwrap().status,
        OrchestrationRunStatus::Canceled
    );
    assert_eq!(
        manager.get_snapshot("alice", "s3").await.unwrap().status,
        OrchestrationRunStatus::Completed
    );
    // Idempotent.
    manager.shutdown_all().await;
}

#[tokio::test]
async fn concurrent_creates_respect_cap_and_uniqueness() {
    let manager = Arc::new(OrchestrationRunManager::with_max_active_runs(3));
    let mut tasks = Vec::new();
    for i in 0..10 {
        let manager = Arc::clone(&manager);
        tasks.push(tokio::spawn(async move {
            manager
                .create_run("alice", &format!("c{i}"), simple_plan("c"), runner())
                .await
                .is_ok()
        }));
    }
    let mut ok = 0;
    for t in tasks {
        if t.await.unwrap() {
            ok += 1;
        }
    }
    assert_eq!(ok, 3);
    assert_eq!(manager.stored_run_count().await, 3);
    manager.shutdown_all().await;
}
