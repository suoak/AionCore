use super::plan_schema::*;
use super::planner::*;
use super::validate::*;

fn step(id: &str, deps: &[&str]) -> RawOrchestrationStep {
    RawOrchestrationStep {
        id: Some(id.to_string()),
        title: Some(format!("Step {id}")),
        description: Some(format!("Do {id}")),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        ..Default::default()
    }
}

fn plan(steps: Vec<RawOrchestrationStep>) -> RawOrchestrationPlan {
    RawOrchestrationPlan {
        goal: Some("Ship the feature".to_string()),
        steps,
        ..Default::default()
    }
}

fn waves(p: &OrchestrationPlan) -> Vec<Vec<String>> {
    p.waves.iter().map(|w| w.step_ids.clone()).collect()
}

fn s(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|i| i.to_string()).collect()
}

#[test]
fn linear_chain_produces_one_step_per_wave() {
    let p = validate_and_schedule_plan(plan(vec![step("c", &["b"]), step("a", &[]), step("b", &["a"])])).unwrap();
    assert_eq!(waves(&p), vec![s(&["a"]), s(&["b"]), s(&["c"])]);
    assert_eq!(p.waves.iter().map(|w| w.wave_index).collect::<Vec<_>>(), vec![0, 1, 2]);
    assert_eq!(
        p.steps.iter().map(|x| x.id.as_str()).collect::<Vec<_>>(),
        vec!["a", "b", "c"]
    );
    assert!(p.requires_plan_review);
    assert!(p.high_risk_step_ids.is_empty());
}

#[test]
fn diamond_dag_schedules_middle_steps_in_parallel() {
    let p = validate_and_schedule_plan(plan(vec![
        step("d", &["b", "c"]),
        step("c", &["a"]),
        step("b", &["a"]),
        step("a", &[]),
    ]))
    .unwrap();
    assert_eq!(waves(&p), vec![s(&["a"]), s(&["b", "c"]), s(&["d"])]);
}

#[test]
fn parallel_independent_steps_share_first_wave_lexicographically() {
    let p = validate_and_schedule_plan(plan(vec![step("zeta", &[]), step("alpha", &[]), step("mid", &[])])).unwrap();
    assert_eq!(waves(&p), vec![s(&["alpha", "mid", "zeta"])]);
}

#[test]
fn scheduling_is_deterministic_regardless_of_input_order() {
    let a = validate_and_schedule_plan(plan(vec![step("a", &[]), step("b", &["a"]), step("c", &["a"])])).unwrap();
    let b = validate_and_schedule_plan(plan(vec![step("c", &["a"]), step("b", &["a"]), step("a", &[])])).unwrap();
    assert_eq!(a, b);
}

#[test]
fn two_node_cycle_reports_exact_members() {
    let err = validate_and_schedule_plan(plan(vec![step("a", &["b"]), step("b", &["a"])])).unwrap_err();
    assert_eq!(
        err,
        vec![OrchestrationValidationError::CycleDetected {
            step_ids: s(&["a", "b"])
        }]
    );
}

#[test]
fn three_node_cycle_excludes_downstream_steps() {
    let err = validate_and_schedule_plan(plan(vec![
        step("a", &["c"]),
        step("b", &["a"]),
        step("c", &["b"]),
        step("down", &["c"]),
        step("down2", &["down"]),
        step("free", &[]),
    ]))
    .unwrap_err();
    assert_eq!(
        err,
        vec![OrchestrationValidationError::CycleDetected {
            step_ids: s(&["a", "b", "c"])
        }]
    );
}

#[test]
fn self_dependency_is_rejected() {
    let err = validate_and_schedule_plan(plan(vec![step("a", &["a"])])).unwrap_err();
    assert_eq!(
        err,
        vec![OrchestrationValidationError::SelfDependency { step_id: "a".into() }]
    );
}

#[test]
fn unknown_dependency_is_rejected() {
    let err = validate_and_schedule_plan(plan(vec![step("a", &["ghost"])])).unwrap_err();
    assert_eq!(
        err,
        vec![OrchestrationValidationError::UnknownDependency {
            step_id: "a".into(),
            dependency_id: "ghost".into()
        }]
    );
}

#[test]
fn duplicate_ids_are_rejected_once() {
    let err = validate_and_schedule_plan(plan(vec![step("a", &[]), step(" a ", &[]), step("a", &[])])).unwrap_err();
    assert_eq!(
        err,
        vec![OrchestrationValidationError::DuplicateStepId { step_id: "a".into() }]
    );
}

#[test]
fn empty_goal_steps_and_titles_are_rejected() {
    let mut raw = plan(vec![]);
    raw.goal = Some("   ".into());
    let err = validate_and_schedule_plan(raw).unwrap_err();
    assert!(err.contains(&OrchestrationValidationError::EmptyGoal));
    assert!(err.contains(&OrchestrationValidationError::EmptySteps));

    let mut untitled = step("x", &[]);
    untitled.title = Some("  ".into());
    let err = validate_and_schedule_plan(plan(vec![untitled])).unwrap_err();
    assert_eq!(
        err,
        vec![OrchestrationValidationError::EmptyStepTitle { step_id: "x".into() }]
    );
}

#[test]
fn too_many_steps_is_rejected() {
    let steps: Vec<_> = (0..=MAX_ORCHESTRATION_STEPS)
        .map(|i| step(&format!("s{i:02}"), &[]))
        .collect();
    let err = validate_and_schedule_plan(plan(steps)).unwrap_err();
    assert_eq!(
        err,
        vec![OrchestrationValidationError::TooManySteps {
            count: MAX_ORCHESTRATION_STEPS + 1,
            max: MAX_ORCHESTRATION_STEPS
        }]
    );
}

#[test]
fn chain_deeper_than_max_waves_is_rejected() {
    let mut steps = vec![step("s0", &[])];
    for i in 1..=MAX_ORCHESTRATION_WAVES {
        steps.push(step(&format!("s{i}"), &[&format!("s{}", i - 1)]));
    }
    let err = validate_and_schedule_plan(plan(steps)).unwrap_err();
    assert_eq!(
        err,
        vec![OrchestrationValidationError::MaxWaveDepthExceeded {
            depth: MAX_ORCHESTRATION_WAVES + 1,
            max: MAX_ORCHESTRATION_WAVES
        }]
    );
    // Exactly the maximum depth is accepted.
    let mut ok = vec![step("s0", &[])];
    for i in 1..MAX_ORCHESTRATION_WAVES {
        ok.push(step(&format!("s{i}"), &[&format!("s{}", i - 1)]));
    }
    assert_eq!(
        validate_and_schedule_plan(plan(ok)).unwrap().waves.len(),
        MAX_ORCHESTRATION_WAVES
    );
}

#[test]
fn invalid_step_ids_and_parallel_bounds_are_rejected() {
    let err = validate_and_schedule_plan(plan(vec![step("bad id", &[])])).unwrap_err();
    assert_eq!(
        err,
        vec![OrchestrationValidationError::InvalidStepId {
            step_id: "bad id".into()
        }]
    );
    let mut raw = plan(vec![step("a", &[])]);
    raw.max_parallel = Some(0);
    assert_eq!(
        validate_and_schedule_plan(raw).unwrap_err(),
        vec![OrchestrationValidationError::InvalidMaxParallel {
            value: 0,
            max: MAX_ORCHESTRATION_PARALLEL
        }]
    );
}

#[test]
fn fields_are_trimmed_and_dependencies_deduplicated() {
    let mut a = step(" a ", &[]);
    a.title = Some("  Research  ".into());
    a.role = Some("  reviewer ".into());
    let b = step("b", &[" a", "a ", "a"]);
    let mut raw = plan(vec![a, b]);
    raw.goal = Some("  Goal  ".into());
    let p = validate_and_schedule_plan(raw).unwrap();
    assert_eq!(p.goal, "Goal");
    assert_eq!(p.steps[0].id, "a");
    assert_eq!(p.steps[0].title, "Research");
    assert_eq!(p.steps[0].role.as_deref(), Some("reviewer"));
    assert_eq!(p.steps[1].depends_on, s(&["a"]));
}

#[test]
fn high_risk_actions_escalate_to_decision_gate() {
    let mut deploy = step("deploy", &[]);
    deploy.title = Some("Deploy to production".into());
    let mut drop = step("cleanup", &[]);
    drop.description = Some("DROP TABLE old_sessions".into());
    let mut force = step("rewrite", &[]);
    force.description = Some("git push --force to origin".into());
    let mut zh = step("notify", &[]);
    zh.title = Some("删除旧分支并外发通知".into());
    let safe = step("research", &[]);
    let p = validate_and_schedule_plan(plan(vec![deploy, drop, force, zh, safe])).unwrap();
    assert_eq!(p.high_risk_step_ids, s(&["cleanup", "deploy", "notify", "rewrite"]));
    for st in &p.steps {
        if st.id == "research" {
            assert_eq!(st.risk_level, OrchestrationStepRisk::Low);
            assert!(!st.requires_decision_gate);
            assert!(st.decision_gate_reason.is_none());
        } else {
            assert_eq!(st.risk_level, OrchestrationStepRisk::High, "{}", st.id);
            assert!(st.requires_decision_gate, "{}", st.id);
            assert!(st.decision_gate_reason.as_deref().unwrap().contains("high-risk"));
        }
    }
}

#[test]
fn keyword_matching_respects_word_boundaries() {
    assert!(detect_high_risk_actions("Use a dropdown menu").is_empty());
    assert!(detect_high_risk_actions("Reproduce the bug").is_empty());
    assert!(detect_high_risk_actions("Tokenize the input").is_empty());
    assert_eq!(detect_high_risk_actions("drop the table"), vec!["drop"]);
    assert_eq!(detect_high_risk_actions("Rotate credentials"), vec!["credentials"]);
}

#[test]
fn explicit_decision_gate_is_respected_and_cannot_be_downgraded() {
    let mut gated = step("choose", &[]);
    gated.requires_decision_gate = Some(true);
    gated.decision_gate_reason = Some("Pick a database".into());
    let mut risky = step("release", &[]);
    risky.title = Some("Release v1".into());
    risky.requires_decision_gate = Some(false);
    let p = validate_and_schedule_plan(plan(vec![gated, risky])).unwrap();
    let choose = p.steps.iter().find(|x| x.id == "choose").unwrap();
    assert!(choose.requires_decision_gate);
    assert_eq!(choose.decision_gate_reason.as_deref(), Some("Pick a database"));
    assert_eq!(choose.risk_level, OrchestrationStepRisk::Low);
    let release = p.steps.iter().find(|x| x.id == "release").unwrap();
    assert!(release.requires_decision_gate);
    assert_eq!(release.risk_level, OrchestrationStepRisk::High);
}

#[test]
fn planner_gates_and_gate_kind_mark_decision_gates() {
    let mut raw = plan(vec![step("a", &[]), step("g", &["a"])]);
    raw.steps[1].estimated_kind = Some(OrchestrationStepKind::Gate);
    raw.gates.push(RawOrchestrationGate {
        after_step: Some("a".into()),
        question: Some("Continue?".into()),
        options: vec!["yes".into(), "no".into()],
    });
    let p = validate_and_schedule_plan(raw).unwrap();
    assert!(p.steps.iter().all(|x| x.requires_decision_gate));
    assert!(
        p.steps[0]
            .decision_gate_reason
            .as_deref()
            .unwrap()
            .contains("Continue?")
    );
    assert_eq!(p.gates.len(), 1);

    let mut bad = plan(vec![step("a", &[])]);
    bad.gates.push(RawOrchestrationGate {
        after_step: Some("zz".into()),
        ..Default::default()
    });
    assert_eq!(
        validate_and_schedule_plan(bad).unwrap_err(),
        vec![OrchestrationValidationError::UnknownGateStep {
            after_step: "zz".into()
        }]
    );
}

#[test]
fn parses_fenced_json_with_design_field_names() {
    let fence = "\u{60}\u{60}\u{60}";
    let output = format!(
        "Here is the plan:\n{fence}json\n{}\n{fence}\nDone.",
        r#"{"objective":"Add search","steps":[
            {"key":"research","title":"Research","spec":"Look at options","kind":"research"},
            {"key":"impl","title":"Implement","spec":"Build it","depends_on":["research"],"assistant_hint":"coder","workspace":"worktree"},
            {"key":"verify","title":"Verify","depends_on":["impl"],"kind":"verify"}
        ],"gates":[{"after_step":"verify","question":"Ship?","options":["yes","no"]}],"max_parallel":3,"risks":["index size"]}"#
    );
    let p = parse_orchestration_plan_json(&output, "fallback").unwrap();
    assert_eq!(p.goal, "Add search");
    assert_eq!(waves(&p), vec![s(&["research"]), s(&["impl"]), s(&["verify"])]);
    assert_eq!(p.steps[1].role.as_deref(), Some("coder"));
    assert_eq!(p.steps[1].workspace, OrchestrationWorkspace::Worktree);
    assert_eq!(p.steps[0].estimated_kind, OrchestrationStepKind::Research);
    assert_eq!(p.max_parallel, 3);
    assert_eq!(p.risks, vec!["index size".to_string()]);
    assert!(p.steps[2].requires_decision_gate);
}

#[test]
fn parses_plain_json_surrounded_by_prose_and_uses_fallback_goal() {
    let p = parse_orchestration_plan_json(
        r#"Plan: {"steps":[{"id":"a","title":"A","description":"uses {braces} in text"}]} thanks"#,
        "Original goal",
    )
    .unwrap();
    assert_eq!(p.goal, "Original goal");
    assert_eq!(p.steps[0].description, "uses {braces} in text");
}

#[test]
fn malformed_json_and_missing_json_are_errors() {
    assert_eq!(
        parse_orchestration_plan_json("   ", "g").unwrap_err(),
        OrchestrationPlanParseError::EmptyOutput
    );
    assert_eq!(
        parse_orchestration_plan_json("I cannot plan this.", "g").unwrap_err(),
        OrchestrationPlanParseError::NoJsonObject
    );
    assert!(matches!(
        parse_orchestration_plan_json("{\"steps\": [}", "g").unwrap_err(),
        OrchestrationPlanParseError::InvalidJson(_)
    ));
    assert!(matches!(
        parse_orchestration_plan_json("{\"goal\": \"g\", \"steps\": \"nope\"}", "g").unwrap_err(),
        OrchestrationPlanParseError::InvalidJson(_)
    ));
    assert!(matches!(
        parse_orchestration_plan_json("{\"goal\": \"g\", \"steps\": []}", "g").unwrap_err(),
        OrchestrationPlanParseError::InvalidPlan(_)
    ));
}

#[test]
fn fallback_single_step_plan_is_deterministic_and_classified() {
    let p = build_fallback_single_step_plan("  Fix the login bug\nmore detail ").unwrap();
    assert_eq!(p.goal, "Fix the login bug\nmore detail");
    assert_eq!(p.steps.len(), 1);
    assert_eq!(p.steps[0].id, "step-1");
    assert_eq!(p.steps[0].title, "Fix the login bug");
    assert_eq!(waves(&p), vec![s(&["step-1"])]);
    assert!(p.requires_plan_review);
    assert_eq!(
        p,
        build_fallback_single_step_plan("Fix the login bug\nmore detail").unwrap()
    );

    let risky = build_fallback_single_step_plan("Deploy the service to production").unwrap();
    assert_eq!(risky.high_risk_step_ids, s(&["step-1"]));
    assert!(risky.steps[0].requires_decision_gate);

    assert_eq!(
        build_fallback_single_step_plan("  ").unwrap_err(),
        vec![OrchestrationValidationError::EmptyGoal]
    );
}

#[test]
fn json_serde_round_trip_uses_snake_case() {
    let p = validate_and_schedule_plan(plan(vec![step("a", &[]), step("b", &["a"])])).unwrap();
    let json = serde_json::to_value(&p).unwrap();
    assert!(json.get("requires_plan_review").is_some());
    assert!(json.get("high_risk_step_ids").is_some());
    assert!(json["steps"][0].get("depends_on").is_some());
    assert!(json["steps"][0].get("risk_level").is_some());
    assert_eq!(json["steps"][0]["risk_level"], "low");
    assert_eq!(json["waves"][1]["wave_index"], 1);
    let back: OrchestrationPlan = serde_json::from_value(json).unwrap();
    assert_eq!(back, p);

    let err = OrchestrationValidationError::CycleDetected {
        step_ids: s(&["a", "b"]),
    };
    let v = serde_json::to_value(&err).unwrap();
    assert_eq!(v["code"], "cycle_detected");
    let back: OrchestrationValidationError = serde_json::from_value(v).unwrap();
    assert_eq!(back, err);
}
