use super::*;

fn raw_step(id: &str, title: &str, depends_on: &[&str]) -> RawOrchestrationStep {
    RawOrchestrationStep {
        id: Some(id.to_string()),
        title: Some(title.to_string()),
        description: Some(format!("Execute {title}")),
        depends_on: depends_on.iter().map(|s| (*s).to_string()).collect(),
        ..Default::default()
    }
}

fn raw_high_risk_step(id: &str, title: &str, depends_on: &[&str]) -> RawOrchestrationStep {
    RawOrchestrationStep {
        id: Some(id.to_string()),
        title: Some(title.to_string()),
        description: Some(format!("Deploy and publish {title} to production")),
        depends_on: depends_on.iter().map(|s| (*s).to_string()).collect(),
        risk_level: Some(OrchestrationStepRisk::High),
        requires_decision_gate: Some(true),
        ..Default::default()
    }
}

fn validated_plan(steps: Vec<RawOrchestrationStep>, max_parallel: u32) -> OrchestrationPlan {
    validate_and_schedule_plan(RawOrchestrationPlan {
        goal: Some("Coordinate multi-step repository verification".to_string()),
        summary: Some("Test orchestration plan".to_string()),
        steps,
        max_parallel: Some(max_parallel),
        ..Default::default()
    })
    .expect("test plan must validate")
}

#[test]
fn cannot_dispatch_before_plan_approval() {
    let plan = validated_plan(vec![raw_step("step-a", "Inspect repository", &[])], 2);
    let mut state = OrchestrationRunState::new(plan);

    assert_eq!(state.status, OrchestrationRunStatus::AwaitingPlanApproval);
    assert!(!state.plan_approved);
    assert!(state.next_dispatchable_steps().is_empty());
    assert!(state.advance_gates().is_empty());
    assert_eq!(
        state.mark_step_running("step-a"),
        Err(OrchestrationRuntimeError::PlanNotApproved)
    );

    state.approve_plan().expect("first approval should succeed");
    assert_eq!(state.status, OrchestrationRunStatus::Running);
    assert!(state.plan_approved);
    assert_eq!(state.next_dispatchable_steps(), vec!["step-a".to_string()]);
    assert_eq!(
        state.approve_plan(),
        Err(OrchestrationRuntimeError::PlanAlreadyApproved)
    );
}

#[test]
fn max_parallel_cap_and_diamond_wave_progression() {
    let plan = validated_plan(
        vec![
            raw_step("w0-c", "Lint workspace", &[]),
            raw_step("w0-a", "Audit crate graph", &[]),
            raw_step("w0-b", "Check formatting", &[]),
            raw_step("w1-merge", "Synthesize wave 0", &["w0-a", "w0-b", "w0-c"]),
        ],
        2,
    );
    let mut state = OrchestrationRunState::new(plan);
    state.approve_plan().unwrap();

    // Lexicographical deterministic ordering within wave 0, capped at max_parallel = 2.
    assert_eq!(
        state.next_dispatchable_steps(),
        vec!["w0-a".to_string(), "w0-b".to_string()]
    );

    state.mark_step_running("w0-a").unwrap();
    state.mark_step_running("w0-b").unwrap();

    // Capacity is full: nothing else dispatchable and manual dispatch is rejected.
    assert!(state.next_dispatchable_steps().is_empty());
    assert_eq!(
        state.mark_step_running("w0-c"),
        Err(OrchestrationRuntimeError::ConcurrencyLimitReached {
            running: 2,
            max_parallel: 2
        })
    );

    // Dependency on unfinished steps is rejected.
    state.mark_step_succeeded("w0-a", Some("graph ok".to_string())).unwrap();
    assert_eq!(state.next_dispatchable_steps(), vec!["w0-c".to_string()]);
    assert_eq!(
        state.mark_step_running("w1-merge"),
        Err(OrchestrationRuntimeError::DependenciesNotSatisfied {
            step_id: "w1-merge".to_string(),
            unsatisfied: vec!["w0-b".to_string(), "w0-c".to_string()],
        })
    );

    state.mark_step_running("w0-c").unwrap();
    state.mark_step_succeeded("w0-b", Some("fmt ok".to_string())).unwrap();
    state.mark_step_succeeded("w0-c", Some("lint ok".to_string())).unwrap();

    assert_eq!(state.next_dispatchable_steps(), vec!["w1-merge".to_string()]);
    state.mark_step_running("w1-merge").unwrap();
    assert_eq!(state.steps["w1-merge"].attempt, 1);
    state
        .mark_step_succeeded("w1-merge", Some("all checks green".to_string()))
        .unwrap();

    assert_eq!(state.status, OrchestrationRunStatus::Completed);
    assert_eq!(
        state.steps["w1-merge"].output_summary.as_deref(),
        Some("all checks green")
    );
}

#[test]
fn high_risk_step_pauses_at_decision_gate_and_resumes_after_approval() {
    let plan = validated_plan(
        vec![
            raw_step("prep", "Build changelog summary", &[]),
            raw_high_risk_step("deploy", "Deploy release", &["prep"]),
        ],
        2,
    );
    let mut state = OrchestrationRunState::new(plan);
    state.approve_plan().unwrap();

    state.mark_step_running("prep").unwrap();
    state
        .mark_step_succeeded("prep", Some("notes ready".to_string()))
        .unwrap();

    // High-risk step cannot auto-dispatch before gate approval.
    assert!(state.next_dispatchable_steps().is_empty());
    assert_eq!(
        state.mark_step_running("deploy"),
        Err(OrchestrationRuntimeError::DecisionGateNotApproved {
            step_id: "deploy".to_string()
        })
    );

    // advance_gates moves ready gated step into WaitingDecisionGate and pauses run.
    assert_eq!(state.advance_gates(), vec!["deploy".to_string()]);
    assert_eq!(
        state.steps["deploy"].status,
        OrchestrationStepStatus::WaitingDecisionGate
    );
    assert_eq!(state.status, OrchestrationRunStatus::WaitingDecisionGate);

    // Approving gate unblocks dispatch and resumes run to Running.
    state
        .approve_decision_gate("deploy", Some("approved by release owner".to_string()))
        .unwrap();
    assert_eq!(state.status, OrchestrationRunStatus::Running);
    assert!(state.steps["deploy"].gate_approved);
    assert_eq!(
        state.steps["deploy"].gate_decision_note.as_deref(),
        Some("approved by release owner")
    );
    assert_eq!(state.next_dispatchable_steps(), vec!["deploy".to_string()]);

    state.mark_step_running("deploy").unwrap();
    state
        .mark_step_succeeded("deploy", Some("deployed".to_string()))
        .unwrap();
    assert_eq!(state.status, OrchestrationRunStatus::Completed);
}

#[test]
fn reject_decision_gate_cascades_skipped_without_killing_independent_branches() {
    let plan = validated_plan(
        vec![
            raw_high_risk_step("risky-a", "Publish artifact", &[]),
            raw_step("after-a", "Announce artifact", &["risky-a"]),
            raw_step("safe-b", "Generate local summary", &[]),
            raw_step("after-b", "Archive local summary", &["safe-b"]),
        ],
        4,
    );
    let mut state = OrchestrationRunState::new(plan);
    state.approve_plan().unwrap();

    // Move risky-a into WaitingDecisionGate while safe-b stays dispatchable.
    assert_eq!(state.advance_gates(), vec!["risky-a".to_string()]);
    assert_eq!(state.status, OrchestrationRunStatus::Running);
    assert_eq!(state.next_dispatchable_steps(), vec!["safe-b".to_string()]);

    // Start independent branch safe-b, then reject risky-a's gate.
    state.mark_step_running("safe-b").unwrap();
    let skipped = state
        .reject_decision_gate("risky-a", Some("hold publish for tomorrow".to_string()))
        .unwrap();

    assert_eq!(skipped, vec!["after-a".to_string()]);
    assert_eq!(state.steps["risky-a"].status, OrchestrationStepStatus::Canceled);
    assert_eq!(state.steps["after-a"].status, OrchestrationStepStatus::Skipped);
    // Independent branch is unaffected and continues running.
    assert_eq!(state.steps["safe-b"].status, OrchestrationStepStatus::Running);
    assert_eq!(state.steps["after-b"].status, OrchestrationStepStatus::Pending);
    assert_eq!(state.status, OrchestrationRunStatus::Running);

    state
        .mark_step_succeeded("safe-b", Some("summary ok".to_string()))
        .unwrap();
    assert_eq!(state.next_dispatchable_steps(), vec!["after-b".to_string()]);
    state.mark_step_running("after-b").unwrap();
    state
        .mark_step_succeeded("after-b", Some("archived".to_string()))
        .unwrap();

    // Terminal status reflects the rejected gate branch.
    assert_eq!(state.status, OrchestrationRunStatus::Canceled);
}

#[test]
fn step_failure_cascades_skipped_while_independent_running_branch_finishes_cleanly() {
    let plan = validated_plan(
        vec![
            raw_step("branch-a", "Run backend tests", &[]),
            raw_step("a-mid", "Build backend bundle", &["branch-a"]),
            raw_step("a-leaf", "Verify backend bundle", &["a-mid"]),
            raw_step("branch-b", "Run frontend typecheck", &[]),
        ],
        2,
    );
    let mut state = OrchestrationRunState::new(plan);
    state.approve_plan().unwrap();

    state.mark_step_running("branch-a").unwrap();
    state.mark_step_running("branch-b").unwrap();

    let skipped = state
        .mark_step_failed("branch-a", "unit test assertion failed".to_string())
        .unwrap();

    assert_eq!(skipped, vec!["a-leaf".to_string(), "a-mid".to_string()]);
    assert_eq!(state.steps["branch-a"].status, OrchestrationStepStatus::Failed);
    assert_eq!(state.steps["a-mid"].status, OrchestrationStepStatus::Skipped);
    assert_eq!(state.steps["a-leaf"].status, OrchestrationStepStatus::Skipped);
    // branch-b is still running so run remains Running until it finishes.
    assert_eq!(state.steps["branch-b"].status, OrchestrationStepStatus::Running);
    assert_eq!(state.status, OrchestrationRunStatus::Running);

    state
        .mark_step_succeeded("branch-b", Some("typecheck passed".to_string()))
        .unwrap();
    assert_eq!(state.steps["branch-b"].status, OrchestrationStepStatus::Succeeded);
    assert_eq!(state.status, OrchestrationRunStatus::Failed);
}

#[test]
fn cancel_run_marks_non_terminal_steps_canceled() {
    let plan = validated_plan(
        vec![
            raw_step("s1", "First step", &[]),
            raw_step("s2", "Second step", &["s1"]),
            raw_step("s3", "Third step", &["s2"]),
        ],
        2,
    );
    let mut state = OrchestrationRunState::new(plan);
    state.approve_plan().unwrap();

    state.mark_step_running("s1").unwrap();
    state.mark_step_succeeded("s1", Some("done".to_string())).unwrap();
    state.mark_step_running("s2").unwrap();

    state.cancel_run().unwrap();
    assert_eq!(state.status, OrchestrationRunStatus::Canceled);
    assert_eq!(state.steps["s1"].status, OrchestrationStepStatus::Succeeded);
    assert_eq!(state.steps["s2"].status, OrchestrationStepStatus::Canceled);
    assert_eq!(state.steps["s3"].status, OrchestrationStepStatus::Canceled);

    assert_eq!(
        state.cancel_run(),
        Err(OrchestrationRuntimeError::RunAlreadyTerminal {
            status: OrchestrationRunStatus::Canceled
        })
    );
}

#[test]
fn bounded_replan_preserves_succeeded_steps_and_enforces_limits() {
    let initial_plan = validated_plan(
        vec![
            raw_step("gather", "Gather context", &[]),
            raw_step("build", "Build crate", &["gather"]),
            raw_step("verify", "Verify output", &["build"]),
        ],
        2,
    );
    let mut state = OrchestrationRunState::new(initial_plan).with_max_replans(2);
    state.approve_plan().unwrap();

    // Complete gather, start build.
    state.mark_step_running("gather").unwrap();
    state
        .mark_step_succeeded("gather", Some("found 3 modules".to_string()))
        .unwrap();
    state.mark_step_running("build").unwrap();

    // Cannot replan while a step is Running.
    let replacement = RawOrchestrationPlan {
        goal: Some("Coordinate multi-step repository verification".to_string()),
        steps: vec![
            raw_step("gather", "Gather context", &[]),
            raw_step("build-alt", "Build crate with fallback features", &["gather"]),
            raw_step("verify", "Verify output", &["build-alt"]),
        ],
        max_parallel: Some(2),
        ..Default::default()
    };
    assert_eq!(
        state.apply_bounded_replan(replacement.clone(), "switch build strategy".to_string()),
        Err(OrchestrationRuntimeError::CannotReplanWhileStepsRunning {
            running_step_ids: vec!["build".to_string()]
        })
    );

    // Fail build -> run enters Failed with 0 running steps -> replan is allowed.
    state.mark_step_failed("build", "feature conflict".to_string()).unwrap();
    assert_eq!(state.status, OrchestrationRunStatus::Failed);

    // Empty reason is rejected.
    assert_eq!(
        state.apply_bounded_replan(replacement.clone(), "   ".to_string()),
        Err(OrchestrationRuntimeError::EmptyReplanReason)
    );

    // Replan #1 (no new high-risk steps): preserves gather, resets others, resumes Running.
    let res1 = state
        .apply_bounded_replan(replacement, "switch build strategy".to_string())
        .unwrap();
    assert_eq!(res1.replan_count, 1);
    assert_eq!(res1.preserved_step_ids, vec!["gather".to_string()]);
    assert_eq!(
        res1.reset_or_added_step_ids,
        vec!["build-alt".to_string(), "verify".to_string()]
    );
    assert!(!res1.requires_plan_approval);
    assert!(res1.newly_gated_step_ids.is_empty());
    assert_eq!(state.status, OrchestrationRunStatus::Running);
    assert_eq!(state.last_replan_reason.as_deref(), Some("switch build strategy"));
    assert_eq!(state.steps["gather"].status, OrchestrationStepStatus::Succeeded);
    assert_eq!(state.steps["gather"].output_summary.as_deref(), Some("found 3 modules"));
    assert_eq!(state.next_dispatchable_steps(), vec!["build-alt".to_string()]);

    // Replan #2 introduces a new high-risk step -> must re-trigger AwaitingPlanApproval!
    let high_risk_replan = RawOrchestrationPlan {
        goal: Some("Coordinate multi-step repository verification".to_string()),
        steps: vec![
            raw_step("gather", "Gather context", &[]),
            raw_step("build-alt", "Build crate with fallback features", &["gather"]),
            raw_high_risk_step("publish-fix", "Publish hotfix release", &["build-alt"]),
        ],
        max_parallel: Some(2),
        ..Default::default()
    };
    let res2 = state
        .apply_bounded_replan(high_risk_replan.clone(), "add release step".to_string())
        .unwrap();
    assert_eq!(res2.replan_count, 2);
    assert!(res2.requires_plan_approval);
    assert_eq!(res2.newly_gated_step_ids, vec!["publish-fix".to_string()]);
    assert!(!state.plan_approved);
    assert_eq!(state.status, OrchestrationRunStatus::AwaitingPlanApproval);
    assert!(state.next_dispatchable_steps().is_empty());

    // Replan #3 exceeds max_replans = 2.
    assert_eq!(
        state.apply_bounded_replan(high_risk_replan, "one too many".to_string()),
        Err(OrchestrationRuntimeError::ReplanLimitExceeded {
            replan_count: 2,
            max_replans: 2
        })
    );

    // Approving the replanned DAG resumes execution.
    state.approve_plan().unwrap();
    assert_eq!(state.status, OrchestrationRunStatus::Running);
    assert_eq!(state.next_dispatchable_steps(), vec!["build-alt".to_string()]);
}

#[test]
fn cannot_replan_completed_or_canceled_run() {
    let plan = validated_plan(vec![raw_step("only", "Single step", &[])], 1);
    let mut completed = OrchestrationRunState::new(plan.clone());
    completed.approve_plan().unwrap();
    completed.mark_step_running("only").unwrap();
    completed.mark_step_succeeded("only", None).unwrap();
    assert_eq!(completed.status, OrchestrationRunStatus::Completed);

    let raw = RawOrchestrationPlan {
        goal: Some("Retry".to_string()),
        steps: vec![raw_step("only", "Single step", &[])],
        ..Default::default()
    };
    assert_eq!(
        completed.apply_bounded_replan(raw.clone(), "replan after done".to_string()),
        Err(OrchestrationRuntimeError::RunAlreadyTerminal {
            status: OrchestrationRunStatus::Completed
        })
    );

    let mut canceled = OrchestrationRunState::new(plan);
    canceled.cancel_run().unwrap();
    assert_eq!(
        canceled.apply_bounded_replan(raw, "replan after cancel".to_string()),
        Err(OrchestrationRuntimeError::RunAlreadyTerminal {
            status: OrchestrationRunStatus::Canceled
        })
    );
}

#[test]
fn serde_round_trip_preserves_full_run_state() {
    let plan = validated_plan(
        vec![
            raw_step("scan", "Scan workspace", &[]),
            raw_high_risk_step("publish", "Publish package", &["scan"]),
        ],
        2,
    );
    let mut state = OrchestrationRunState::new(plan);
    state.approve_plan().unwrap();
    state.mark_step_running("scan").unwrap();
    state
        .mark_step_succeeded("scan", Some("workspace clean".to_string()))
        .unwrap();
    state.advance_gates();

    let json = serde_json::to_string_pretty(&state).expect("serialize run state");
    let decoded: OrchestrationRunState = serde_json::from_str(&json).expect("deserialize run state");
    assert_eq!(decoded, state);
    assert_eq!(decoded.status, OrchestrationRunStatus::WaitingDecisionGate);
    assert_eq!(decoded.steps["scan"].output_summary.as_deref(), Some("workspace clean"));
    assert_eq!(
        decoded.steps["publish"].status,
        OrchestrationStepStatus::WaitingDecisionGate
    );
}
