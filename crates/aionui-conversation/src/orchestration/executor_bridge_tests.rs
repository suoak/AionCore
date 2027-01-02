//! Async tests for the LLM text completion bridge.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use super::coordinator::{OrchestrationStepRunner, StepExecutionContext, StepExecutionOutcome};
use super::executor_bridge::{
    CompletionClientError, CompletionRequest, DEFAULT_PLAN_COMPLETION_TIMEOUT, DEFAULT_STEP_COMPLETION_TIMEOUT,
    LlmOrchestrationPlanner, OrchestrationTextCompletionClient, PromptDrivenStepRunner, ReplanProposalError,
};
use super::manager::OrchestrationRunManager;
use super::plan_schema::{OrchestrationPlan, OrchestrationStepKind, OrchestrationStepRisk};
use super::planner::OrchestrationPlanParseError;
use super::prompt::{OrchestrationPromptContext, OrchestrationReplanPromptContext};
use super::runtime::{OrchestrationRunState, OrchestrationRunStatus, OrchestrationStepStatus};
use super::validate::{RawOrchestrationPlan, RawOrchestrationStep, validate_and_schedule_plan};

enum Reply {
    Text(String),
    Error(CompletionClientError),
    Hang,
}

/// Scripted backend: replies are consumed in order; every request is recorded.
#[derive(Default)]
struct FakeClient {
    replies: Mutex<VecDeque<Reply>>,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl FakeClient {
    fn with(replies: Vec<Reply>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn text(text: &str) -> Arc<Self> {
        Self::with(vec![Reply::Text(text.to_string())])
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl OrchestrationTextCompletionClient for FakeClient {
    async fn complete(&self, request: CompletionRequest) -> Result<String, CompletionClientError> {
        self.requests.lock().unwrap().push(request);
        let reply = self.replies.lock().unwrap().pop_front();
        match reply {
            Some(Reply::Text(text)) => Ok(text),
            Some(Reply::Error(err)) => Err(err),
            Some(Reply::Hang) => {
                tokio::time::sleep(Duration::from_secs(3600)).await;
                Ok("late".to_string())
            }
            None => Err(CompletionClientError::Provider("no scripted reply".to_string())),
        }
    }
}

/// Backend that answers each step from a map keyed by step id.
struct StepMapClient {
    replies: BTreeMap<String, String>,
    requests: Mutex<Vec<CompletionRequest>>,
}

#[async_trait]
impl OrchestrationTextCompletionClient for StepMapClient {
    async fn complete(&self, request: CompletionRequest) -> Result<String, CompletionClientError> {
        let step_id = request.step_id.clone().unwrap_or_default();
        self.requests.lock().unwrap().push(request);
        self.replies
            .get(&step_id)
            .cloned()
            .ok_or_else(|| CompletionClientError::Provider(format!("unexpected step {step_id}")))
    }
}

fn raw_step(id: &str, deps: &[&str], risk: OrchestrationStepRisk, gate: bool) -> RawOrchestrationStep {
    RawOrchestrationStep {
        id: Some(id.to_string()),
        title: Some(format!("Step {id}")),
        description: Some(format!("Execute {id}")),
        depends_on: deps.iter().map(|d| (*d).to_string()).collect(),
        role: Some("researcher".to_string()),
        risk_level: Some(risk),
        requires_decision_gate: Some(gate),
        decision_gate_reason: gate.then(|| format!("Approval required for {id}")),
        estimated_kind: Some(OrchestrationStepKind::Work),
        workspace: None,
        acceptance: vec![format!("{id} is done")],
    }
}

fn build_plan(goal: &str, steps: Vec<RawOrchestrationStep>) -> OrchestrationPlan {
    validate_and_schedule_plan(RawOrchestrationPlan {
        goal: Some(goal.to_string()),
        summary: Some("Test plan".to_string()),
        steps,
        gates: Vec::new(),
        max_parallel: Some(2),
        risks: Vec::new(),
    })
    .expect("test plan should be valid")
}

fn ctx_for(plan: &OrchestrationPlan, step_id: &str, deps: &[(&str, &str)]) -> StepExecutionContext {
    StepExecutionContext {
        step: plan.steps.iter().find(|s| s.id == step_id).unwrap().clone(),
        goal: plan.goal.clone(),
        dependency_outputs: deps.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
    }
}

fn failed_error(outcome: StepExecutionOutcome) -> String {
    match outcome {
        StepExecutionOutcome::Failed { error } => error,
        other => panic!("expected failure, got {other:?}"),
    }
}

const MULTI_WAVE_PLAN_JSON: &str = r#"Here is the plan:
```json
{
  "goal": "Ship the report",
  "summary": "Research, write, review",
  "steps": [
    {"id": "research", "title": "Research", "description": "Collect sources", "depends_on": []},
    {"id": "draft", "title": "Draft", "description": "Write the draft", "depends_on": ["research"]},
    {"id": "data", "title": "Data", "description": "Collect data", "depends_on": ["research"]},
    {"id": "review", "title": "Review", "description": "Review everything", "depends_on": ["draft", "data"]}
  ],
  "max_parallel": 2
}
```
Let me know if you want changes."#;

const CYCLIC_PLAN_JSON: &str = r#"{"goal": "Cycle", "steps": [
  {"id": "a", "title": "A", "depends_on": ["b"]},
  {"id": "b", "title": "B", "depends_on": ["a"]}
]}"#;

// ---------------------------------------------------------------- step runner

#[test]
fn default_timeouts_match_documented_values() {
    let runner = PromptDrivenStepRunner::new(FakeClient::default());
    assert_eq!(runner.step_timeout(), DEFAULT_STEP_COMPLETION_TIMEOUT);
    assert_eq!(DEFAULT_STEP_COMPLETION_TIMEOUT, Duration::from_secs(120));
    let planner = LlmOrchestrationPlanner::new(FakeClient::default());
    assert_eq!(planner.plan_timeout(), DEFAULT_PLAN_COMPLETION_TIMEOUT);
    assert_eq!(DEFAULT_PLAN_COMPLETION_TIMEOUT, Duration::from_secs(60));
    let custom = PromptDrivenStepRunner::with_step_timeout(FakeClient::default(), Duration::from_secs(3));
    assert_eq!(custom.step_timeout(), Duration::from_secs(3));
}

#[tokio::test]
async fn step_runner_returns_completed_outcome_with_summary_and_sends_step_prompt() {
    let plan = build_plan(
        "Write a report",
        vec![
            raw_step("research", &[], OrchestrationStepRisk::Low, false),
            raw_step("draft", &["research"], OrchestrationStepRisk::Low, false),
        ],
    );
    let client = FakeClient::text(
        "Done.\n{\"status\": \"succeeded\", \"summary\": \"Wrote draft.md and charts/report.png\", \"error\": \"\"}",
    );
    let runner = PromptDrivenStepRunner::new(Arc::clone(&client));
    let outcome = runner
        .run_step(ctx_for(&plan, "draft", &[("research", "Found 3 sources")]))
        .await;
    assert_eq!(
        outcome,
        StepExecutionOutcome::Succeeded {
            output_summary: Some("Wrote draft.md and charts/report.png".to_string())
        }
    );

    let requests = client.requests();
    assert_eq!(requests.len(), 1);
    let req = &requests[0];
    assert_eq!(req.step_id.as_deref(), Some("draft"));
    assert_eq!(req.role_hint.as_deref(), Some("researcher"));
    assert!(req.user_prompt.contains("Write a report"));
    assert!(req.user_prompt.contains("Found 3 sources"));
    assert!(req.system_prompt.contains("orchestration step") || req.system_prompt.contains("one step"));
}

#[tokio::test]
async fn step_runner_maps_failed_envelope_to_failed_outcome() {
    let plan = build_plan(
        "Write a report",
        vec![raw_step("draft", &[], OrchestrationStepRisk::Low, false)],
    );
    let client = FakeClient::text(r#"{"status": "failed", "summary": "", "error": "source data missing"}"#);
    let runner = PromptDrivenStepRunner::new(client);
    let outcome = runner.run_step(ctx_for(&plan, "draft", &[])).await;
    assert_eq!(
        outcome,
        StepExecutionOutcome::Failed {
            error: "source data missing".to_string()
        }
    );
}

#[tokio::test]
async fn step_runner_treats_malformed_envelope_as_failure_not_success() {
    let plan = build_plan(
        "Write a report",
        vec![raw_step("draft", &[], OrchestrationStepRisk::Low, false)],
    );
    let client = FakeClient::text(r#"{"status": "failed", "error": "broken"#);
    let runner = PromptDrivenStepRunner::new(client);
    let error = failed_error(runner.run_step(ctx_for(&plan, "draft", &[])).await);
    assert_eq!(error, "invalid step execution output: malformed JSON result envelope");

    let empty = PromptDrivenStepRunner::new(FakeClient::text("   \n "));
    let error = failed_error(empty.run_step(ctx_for(&plan, "draft", &[])).await);
    assert!(error.contains("empty response"), "{error}");
}

#[tokio::test]
async fn step_runner_propagates_provider_errors_as_step_failures() {
    let plan = build_plan(
        "Write a report",
        vec![raw_step("draft", &[], OrchestrationStepRisk::Low, false)],
    );
    for (err, needle) in [
        (
            CompletionClientError::Provider("upstream 503".to_string()),
            "upstream 503",
        ),
        (CompletionClientError::Timeout, "timed out"),
        (CompletionClientError::EmptyResponse, "empty response"),
        (CompletionClientError::Canceled, "canceled"),
    ] {
        let runner = PromptDrivenStepRunner::new(FakeClient::with(vec![Reply::Error(err.clone())]));
        let error = failed_error(runner.run_step(ctx_for(&plan, "draft", &[])).await);
        assert!(error.contains("step draft"), "{error}");
        assert!(error.contains(needle), "{err:?}: {error}");
    }
}

#[tokio::test(start_paused = true)]
async fn step_runner_times_out_slow_backend() {
    let plan = build_plan(
        "Write a report",
        vec![raw_step("draft", &[], OrchestrationStepRisk::Low, false)],
    );
    let runner = PromptDrivenStepRunner::with_step_timeout(FakeClient::with(vec![Reply::Hang]), Duration::from_secs(7));
    let started = tokio::time::Instant::now();
    let error = failed_error(runner.run_step(ctx_for(&plan, "draft", &[])).await);
    assert!(error.contains("timed out after 7000 ms"), "{error}");
    assert_eq!(started.elapsed(), Duration::from_secs(7));
}

#[tokio::test]
async fn step_runner_drives_manager_run_from_approval_through_decision_gate_to_completion() {
    let planner_client = FakeClient::text(MULTI_WAVE_PLAN_JSON);
    let planner = LlmOrchestrationPlanner::new(Arc::clone(&planner_client));
    let planned = planner
        .plan_goal(&OrchestrationPromptContext {
            goal: "Ship the report".to_string(),
            ..Default::default()
        })
        .await;
    assert!(!planned.used_fallback);

    // Add a gated release step after review to exercise the decision gate.
    let mut steps: Vec<RawOrchestrationStep> = planned
        .plan
        .steps
        .iter()
        .map(|s| RawOrchestrationStep {
            id: Some(s.id.clone()),
            title: Some(s.title.clone()),
            description: Some(s.description.clone()),
            depends_on: s.depends_on.clone(),
            role: s.role.clone(),
            risk_level: Some(s.risk_level),
            requires_decision_gate: Some(s.requires_decision_gate),
            decision_gate_reason: s.decision_gate_reason.clone(),
            estimated_kind: Some(s.estimated_kind),
            workspace: Some(s.workspace),
            acceptance: s.acceptance.clone(),
        })
        .collect();
    steps.push(raw_step("release", &["review"], OrchestrationStepRisk::High, true));
    let plan = build_plan("Ship the report", steps);
    assert_eq!(plan.waves.len(), 4);

    let mut replies = BTreeMap::new();
    for id in ["research", "draft", "data", "review", "release"] {
        replies.insert(
            id.to_string(),
            format!(r#"{{"status": "succeeded", "summary": "finished {id}", "error": ""}}"#),
        );
    }
    let client = Arc::new(StepMapClient {
        replies,
        requests: Mutex::new(Vec::new()),
    });
    let runner: Arc<dyn OrchestrationStepRunner> = Arc::new(PromptDrivenStepRunner::new(Arc::clone(&client)));

    let manager = OrchestrationRunManager::new();
    let initial = manager.create_run("alice", "run-1", plan, runner).await.unwrap();
    assert_eq!(initial.status, OrchestrationRunStatus::AwaitingPlanApproval);
    assert!(
        client.requests.lock().unwrap().is_empty(),
        "nothing runs before approval"
    );

    manager.approve_plan("alice", "run-1").await.unwrap();
    wait_for_status(&manager, "run-1", |s| s == OrchestrationRunStatus::WaitingDecisionGate).await;
    let waiting = manager.get_snapshot("alice", "run-1").await.unwrap();
    for id in ["research", "draft", "data", "review"] {
        assert_eq!(waiting.steps[id].status, OrchestrationStepStatus::Succeeded, "{id}");
        assert_eq!(
            waiting.steps[id].output_summary.as_deref(),
            Some(format!("finished {id}").as_str())
        );
    }
    assert_eq!(
        waiting.steps["release"].status,
        OrchestrationStepStatus::WaitingDecisionGate
    );
    assert_eq!(
        client.requests.lock().unwrap().len(),
        4,
        "gated step must not run before approval"
    );

    manager
        .approve_decision_gate("alice", "run-1", "release", Some("approved".to_string()))
        .await
        .unwrap();
    wait_for_status(&manager, "run-1", OrchestrationRunStatus::is_terminal).await;
    let done = manager.get_snapshot("alice", "run-1").await.unwrap();
    assert_eq!(done.status, OrchestrationRunStatus::Completed);
    assert_eq!(done.steps["release"].status, OrchestrationStepStatus::Succeeded);

    let requests = client.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 5);
    let review = requests
        .iter()
        .find(|r| r.step_id.as_deref() == Some("review"))
        .unwrap();
    assert!(review.user_prompt.contains("finished draft"));
    assert!(review.user_prompt.contains("finished data"));
    manager.shutdown_all().await;
}

#[tokio::test]
async fn step_runner_failure_fails_run_through_coordinator() {
    let plan = build_plan(
        "Two steps",
        vec![
            raw_step("a", &[], OrchestrationStepRisk::Low, false),
            raw_step("b", &["a"], OrchestrationStepRisk::Low, false),
        ],
    );
    let client = Arc::new(StepMapClient {
        replies: BTreeMap::new(),
        requests: Mutex::new(Vec::new()),
    });
    let runner: Arc<dyn OrchestrationStepRunner> = Arc::new(PromptDrivenStepRunner::new(client));
    let manager = OrchestrationRunManager::new();
    manager.create_run("alice", "run-f", plan, runner).await.unwrap();
    manager.approve_plan("alice", "run-f").await.unwrap();
    wait_for_status(&manager, "run-f", OrchestrationRunStatus::is_terminal).await;
    let done = manager.get_snapshot("alice", "run-f").await.unwrap();
    assert_eq!(done.status, OrchestrationRunStatus::Failed);
    assert_eq!(done.steps["a"].status, OrchestrationStepStatus::Failed);
    assert_eq!(done.steps["b"].status, OrchestrationStepStatus::Skipped);
    manager.shutdown_all().await;
}

async fn wait_for_status(
    manager: &OrchestrationRunManager,
    run_id: &str,
    predicate: impl Fn(OrchestrationRunStatus) -> bool,
) -> OrchestrationRunStatus {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = manager.get_snapshot("alice", run_id).await.expect("snapshot").status;
            if predicate(status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("timed out waiting for run status")
}

// ---------------------------------------------------------------- planner

fn planning_ctx(goal: &str) -> OrchestrationPromptContext {
    OrchestrationPromptContext {
        goal: goal.to_string(),
        ..Default::default()
    }
}

#[tokio::test]
async fn planner_parses_multi_wave_dag_from_fenced_json() {
    let client = FakeClient::text(MULTI_WAVE_PLAN_JSON);
    let planner = LlmOrchestrationPlanner::new(Arc::clone(&client));
    let planned = planner.plan_goal(&planning_ctx("Ship the report")).await;
    assert!(!planned.used_fallback);
    assert_eq!(planned.fallback_reason, None);
    assert_eq!(planned.plan.goal, "Ship the report");
    let waves: Vec<Vec<String>> = planned.plan.waves.iter().map(|w| w.step_ids.clone()).collect();
    assert_eq!(
        waves,
        vec![
            vec!["research".to_string()],
            vec!["data".to_string(), "draft".to_string()],
            vec!["review".to_string()],
        ]
    );
    let requests = client.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].step_id, None);
    assert_eq!(requests[0].role_hint, None);
    assert!(requests[0].user_prompt.contains("Ship the report"));
    assert!(requests[0].system_prompt.contains("orchestration planner"));
}

#[tokio::test]
async fn planner_falls_back_on_invalid_json_and_cyclic_dag() {
    for (reply, needle) in [
        ("sorry, I cannot produce JSON", "no JSON object"),
        ("{\"goal\": \"x\", \"steps\": [", "no JSON object"),
        (CYCLIC_PLAN_JSON, "cycle"),
    ] {
        let planner = LlmOrchestrationPlanner::new(FakeClient::text(reply));
        let planned = planner.plan_goal(&planning_ctx("Fix the login bug")).await;
        assert!(planned.used_fallback, "{reply}");
        let reason = planned.fallback_reason.clone().unwrap();
        assert!(
            reason.to_lowercase().contains(&needle.to_lowercase()),
            "{reply}: {reason}"
        );
        assert_eq!(planned.plan.steps.len(), 1);
        assert_eq!(planned.plan.steps[0].id, "step-1");
        assert_eq!(planned.plan.goal, "Fix the login bug");
        assert_eq!(
            planned.plan,
            super::planner::build_fallback_single_step_plan("Fix the login bug").unwrap()
        );
    }
}

#[tokio::test]
async fn planner_falls_back_on_provider_error_and_empty_response() {
    let planner = LlmOrchestrationPlanner::new(FakeClient::with(vec![Reply::Error(CompletionClientError::Provider(
        "rate limited".to_string(),
    ))]));
    let planned = planner
        .plan_goal(&planning_ctx("Deploy the service to production"))
        .await;
    assert!(planned.used_fallback);
    assert!(planned.fallback_reason.unwrap().contains("rate limited"));
    // The fallback keeps risk classification, so a high-risk goal stays gated.
    assert!(planned.plan.steps[0].requires_decision_gate);

    let planner = LlmOrchestrationPlanner::new(FakeClient::text(""));
    let planned = planner.plan_goal(&planning_ctx("Fix bug")).await;
    assert!(planned.used_fallback);
    assert!(planned.fallback_reason.unwrap().contains("empty response"));
}

#[tokio::test(start_paused = true)]
async fn planner_falls_back_on_provider_timeout() {
    let planner =
        LlmOrchestrationPlanner::with_plan_timeout(FakeClient::with(vec![Reply::Hang]), Duration::from_secs(11));
    let planned = planner.plan_goal(&planning_ctx("Fix bug")).await;
    assert!(planned.used_fallback);
    assert!(planned.fallback_reason.unwrap().contains("timed out after 11000 ms"));
    assert_eq!(planned.plan.steps.len(), 1);
}

#[tokio::test]
async fn planner_fallback_handles_empty_goal_deterministically() {
    let planner = LlmOrchestrationPlanner::new(FakeClient::text("garbage"));
    let planned = planner.plan_goal(&planning_ctx("   ")).await;
    assert!(planned.used_fallback);
    assert!(!planned.plan.goal.trim().is_empty());
    assert_eq!(planned.plan.steps.len(), 1);
}

fn replan_ctx(state: &OrchestrationRunState) -> OrchestrationReplanPromptContext<'_> {
    OrchestrationReplanPromptContext {
        run_state: state,
        failure_summary: Some("draft step failed".to_string()),
        user_guidance: Some("split the draft".to_string()),
        workspace_summary: None,
    }
}

#[tokio::test]
async fn propose_replan_returns_validated_candidate_plan() {
    let state = OrchestrationRunState::new(build_plan(
        "Ship the report",
        vec![raw_step("research", &[], OrchestrationStepRisk::Low, false)],
    ));
    let client = FakeClient::text(MULTI_WAVE_PLAN_JSON);
    let planner = LlmOrchestrationPlanner::new(Arc::clone(&client));
    let plan = planner.propose_replan(&replan_ctx(&state)).await.expect("valid replan");
    assert_eq!(plan.steps.len(), 4);
    assert_eq!(plan.waves.len(), 3);
    let requests = client.requests();
    assert_eq!(requests[0].step_id, None);
    assert!(requests[0].user_prompt.contains("split the draft"));
}

#[tokio::test]
async fn propose_replan_rejects_invalid_plans_without_fallback() {
    let state = OrchestrationRunState::new(build_plan(
        "Ship the report",
        vec![raw_step("research", &[], OrchestrationStepRisk::Low, false)],
    ));
    let planner = LlmOrchestrationPlanner::new(FakeClient::text(CYCLIC_PLAN_JSON));
    match planner.propose_replan(&replan_ctx(&state)).await {
        Err(ReplanProposalError::InvalidPlan(OrchestrationPlanParseError::InvalidPlan(_))) => {}
        other => panic!("expected invalid plan, got {other:?}"),
    }

    let planner = LlmOrchestrationPlanner::new(FakeClient::text("not json at all"));
    assert_eq!(
        planner.propose_replan(&replan_ctx(&state)).await,
        Err(ReplanProposalError::InvalidPlan(
            OrchestrationPlanParseError::NoJsonObject
        ))
    );

    let planner = LlmOrchestrationPlanner::new(FakeClient::with(vec![Reply::Error(CompletionClientError::Canceled)]));
    assert_eq!(
        planner.propose_replan(&replan_ctx(&state)).await,
        Err(ReplanProposalError::Client(CompletionClientError::Canceled))
    );

    let planner = LlmOrchestrationPlanner::new(FakeClient::text("  "));
    assert_eq!(
        planner.propose_replan(&replan_ctx(&state)).await,
        Err(ReplanProposalError::Client(CompletionClientError::EmptyResponse))
    );
}

#[tokio::test(start_paused = true)]
async fn propose_replan_reports_timeout() {
    let state = OrchestrationRunState::new(build_plan(
        "Ship the report",
        vec![raw_step("research", &[], OrchestrationStepRisk::Low, false)],
    ));
    let planner =
        LlmOrchestrationPlanner::with_plan_timeout(FakeClient::with(vec![Reply::Hang]), Duration::from_secs(4));
    assert_eq!(
        planner.propose_replan(&replan_ctx(&state)).await,
        Err(ReplanProposalError::Timeout(Duration::from_secs(4)))
    );
}
