//! Validation, risk / decision-gate classification and wave scheduling.

use std::collections::{BTreeMap, BTreeSet};

use super::plan_schema::*;

/// Raw (untrusted) step as produced by a planner. Missing fields are tolerated
/// and normalized; validation decides whether the result is acceptable.
#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct RawOrchestrationStep {
    #[serde(default, alias = "key")]
    pub id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, alias = "spec")]
    pub description: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default, alias = "assistant_hint", alias = "assistant")]
    pub role: Option<String>,
    #[serde(default)]
    pub risk_level: Option<OrchestrationStepRisk>,
    #[serde(default)]
    pub requires_decision_gate: Option<bool>,
    #[serde(default)]
    pub decision_gate_reason: Option<String>,
    #[serde(default, alias = "kind")]
    pub estimated_kind: Option<OrchestrationStepKind>,
    #[serde(default)]
    pub workspace: Option<OrchestrationWorkspace>,
    #[serde(default)]
    pub acceptance: Vec<String>,
}

/// Raw gate placed after a step.
#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct RawOrchestrationGate {
    #[serde(default)]
    pub after_step: Option<String>,
    #[serde(default)]
    pub question: Option<String>,
    #[serde(default)]
    pub options: Vec<String>,
}

/// Raw plan as produced by a planner, before normalization and validation.
#[derive(Debug, Clone, Default, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub struct RawOrchestrationPlan {
    #[serde(default, alias = "objective")]
    pub goal: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub steps: Vec<RawOrchestrationStep>,
    #[serde(default)]
    pub gates: Vec<RawOrchestrationGate>,
    #[serde(default)]
    pub max_parallel: Option<u32>,
    #[serde(default)]
    pub risks: Vec<String>,
}

fn trimmed(value: Option<&str>) -> String {
    value.unwrap_or("").trim().to_string()
}

fn trimmed_opt(value: Option<&str>) -> Option<String> {
    let v = trimmed(value);
    (!v.is_empty()).then_some(v)
}

fn valid_step_id(id: &str) -> bool {
    !id.is_empty()
        && id.chars().count() <= MAX_STEP_ID_CHARS
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// High-risk action phrases (English). Matched on word boundaries, case-insensitively.
const HIGH_RISK_EN: &[(&str, &str)] = &[
    ("deploy", "deploy"),
    ("deploys", "deploy"),
    ("deploying", "deploy"),
    ("deployment", "deploy"),
    ("release", "release"),
    ("releases", "release"),
    ("releasing", "release"),
    ("publish", "publish"),
    ("publishes", "publish"),
    ("publishing", "publish"),
    ("production", "production"),
    ("prod", "production"),
    ("delete", "delete"),
    ("deletes", "delete"),
    ("deleting", "delete"),
    ("deletion", "delete"),
    ("drop", "drop"),
    ("drops", "drop"),
    ("dropping", "drop"),
    ("truncate", "drop"),
    ("git push", "push"),
    ("push", "push"),
    ("pushes", "push"),
    ("pushing", "push"),
    ("force push", "force-push"),
    ("force-push", "force-push"),
    ("force_push", "force-push"),
    ("push --force", "force-push"),
    ("push -f", "force-push"),
    ("merge", "merge"),
    ("merges", "merge"),
    ("merging", "merge"),
    ("send email", "external-send"),
    ("send message", "external-send"),
    ("external send", "external-send"),
    ("external-send", "external-send"),
    ("outbound", "external-send"),
    ("billing", "billing"),
    ("payment", "billing"),
    ("charge", "billing"),
    ("credential", "credentials"),
    ("credentials", "credentials"),
    ("secret", "credentials"),
    ("secrets", "credentials"),
    ("api key", "credentials"),
    ("api keys", "credentials"),
    ("token", "credentials"),
    ("tokens", "credentials"),
    ("password", "credentials"),
    ("passwords", "credentials"),
];

/// High-risk action phrases (Chinese). Matched as substrings.
const HIGH_RISK_ZH: &[(&str, &str)] = &[
    ("部署", "deploy"),
    ("上线", "deploy"),
    ("发布", "release"),
    ("生产环境", "production"),
    ("生产库", "production"),
    ("删除", "delete"),
    ("清空", "delete"),
    ("推送", "push"),
    ("强推", "force-push"),
    ("强制推送", "force-push"),
    ("合并", "merge"),
    ("外发", "external-send"),
    ("发送邮件", "external-send"),
    ("群发", "external-send"),
    ("计费", "billing"),
    ("付款", "billing"),
    ("支付", "billing"),
    ("凭据", "credentials"),
    ("密钥", "credentials"),
    ("密码", "credentials"),
    ("令牌", "credentials"),
];

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Case-insensitive ASCII word-boundary search for `phrase` in `haystack_lower`.
fn contains_phrase(haystack_lower: &str, phrase: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack_lower[start..].find(phrase) {
        let at = start + pos;
        let end = at + phrase.len();
        let before_ok = haystack_lower[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_ok = haystack_lower[end..].chars().next().is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            return true;
        }
        start = at + phrase.len().max(1);
        while !haystack_lower.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

/// High-risk action labels found in a step's text, sorted and de-duplicated.
pub fn detect_high_risk_actions(text: &str) -> Vec<&'static str> {
    let lower = text.to_lowercase();
    let mut found = BTreeSet::new();
    for (phrase, label) in HIGH_RISK_EN {
        if contains_phrase(&lower, phrase) {
            found.insert(*label);
        }
    }
    for (phrase, label) in HIGH_RISK_ZH {
        if text.contains(phrase) {
            found.insert(*label);
        }
    }
    found.into_iter().collect()
}

fn classify_step(step: &mut OrchestrationStep, gate_questions: &[String]) {
    let text = format!("{}\n{}", step.title, step.description);
    let actions = detect_high_risk_actions(&text);
    let explicit_gate = step.requires_decision_gate;
    let is_gate_kind = step.estimated_kind == OrchestrationStepKind::Gate;
    let mut reasons: Vec<String> = Vec::new();

    if !actions.is_empty() {
        step.risk_level = OrchestrationStepRisk::High;
        reasons.push(format!(
            "mentions high-risk action(s): {}; must be confirmed by the user at a decision gate and cannot run automatically",
            actions.join(", ")
        ));
    }
    if !gate_questions.is_empty() {
        reasons.push(format!(
            "planner placed a decision gate after this step: {}",
            gate_questions.join(" / ")
        ));
    }
    if is_gate_kind {
        reasons.push("step is a decision gate".to_string());
    }
    if explicit_gate {
        let given = step.decision_gate_reason.clone().unwrap_or_default();
        reasons.push(if given.is_empty() {
            "planner marked this step as requiring a decision gate".to_string()
        } else {
            given
        });
    }
    if step.risk_level == OrchestrationStepRisk::High && reasons.is_empty() {
        reasons.push("planner rated this step high risk".to_string());
    }

    let needs_gate = !reasons.is_empty();
    step.requires_decision_gate = needs_gate;
    step.decision_gate_reason = needs_gate.then(|| reasons.join("; "));
}

/// Normalize, validate, classify risk and schedule a raw plan into waves.
///
/// Returns every validation error found (deterministic order) when the plan is
/// rejected. On success the returned plan is normalized: fields trimmed, ids
/// unique, dependencies de-duplicated and sorted, steps ordered by
/// `(wave, id)`, waves produced by Kahn's algorithm with lexicographic order.
pub fn validate_and_schedule_plan(
    raw: RawOrchestrationPlan,
) -> Result<OrchestrationPlan, Vec<OrchestrationValidationError>> {
    let mut errors: Vec<OrchestrationValidationError> = Vec::new();

    let goal = trimmed(raw.goal.as_deref());
    if goal.is_empty() {
        errors.push(OrchestrationValidationError::EmptyGoal);
    } else if goal.chars().count() > MAX_GOAL_CHARS {
        errors.push(OrchestrationValidationError::GoalTooLong {
            max_chars: MAX_GOAL_CHARS,
        });
    }
    if raw.steps.is_empty() {
        errors.push(OrchestrationValidationError::EmptySteps);
    } else if raw.steps.len() > MAX_ORCHESTRATION_STEPS {
        errors.push(OrchestrationValidationError::TooManySteps {
            count: raw.steps.len(),
            max: MAX_ORCHESTRATION_STEPS,
        });
    }

    let max_parallel = match raw.max_parallel {
        None => DEFAULT_ORCHESTRATION_PARALLEL,
        Some(v) if (1..=MAX_ORCHESTRATION_PARALLEL).contains(&v) => v,
        Some(v) => {
            errors.push(OrchestrationValidationError::InvalidMaxParallel {
                value: v,
                max: MAX_ORCHESTRATION_PARALLEL,
            });
            DEFAULT_ORCHESTRATION_PARALLEL
        }
    };

    // Normalize steps and check ids / titles.
    let mut steps: Vec<OrchestrationStep> = Vec::with_capacity(raw.steps.len());
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut duplicated: BTreeSet<String> = BTreeSet::new();
    for (index, r) in raw.steps.iter().enumerate() {
        let id = trimmed(r.id.as_deref());
        if id.is_empty() {
            errors.push(OrchestrationValidationError::EmptyStepId { index });
        } else if !valid_step_id(&id) {
            errors.push(OrchestrationValidationError::InvalidStepId { step_id: id.clone() });
        }
        if !id.is_empty() && !seen.insert(id.clone()) && duplicated.insert(id.clone()) {
            errors.push(OrchestrationValidationError::DuplicateStepId { step_id: id.clone() });
        }
        let title = trimmed(r.title.as_deref());
        if title.is_empty() {
            errors.push(OrchestrationValidationError::EmptyStepTitle { step_id: id.clone() });
        } else if title.chars().count() > MAX_STEP_TITLE_CHARS {
            errors.push(OrchestrationValidationError::StepTitleTooLong {
                step_id: id.clone(),
                max_chars: MAX_STEP_TITLE_CHARS,
            });
        }
        let description = trimmed(r.description.as_deref());
        if description.chars().count() > MAX_STEP_DESCRIPTION_CHARS {
            errors.push(OrchestrationValidationError::StepDescriptionTooLong {
                step_id: id.clone(),
                max_chars: MAX_STEP_DESCRIPTION_CHARS,
            });
        }
        let mut depends_on: Vec<String> = r
            .depends_on
            .iter()
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .collect();
        depends_on.sort();
        depends_on.dedup();
        steps.push(OrchestrationStep {
            id,
            title,
            description,
            depends_on,
            role: trimmed_opt(r.role.as_deref()),
            risk_level: r.risk_level.unwrap_or_default(),
            requires_decision_gate: r.requires_decision_gate.unwrap_or(false),
            decision_gate_reason: trimmed_opt(r.decision_gate_reason.as_deref()),
            estimated_kind: r.estimated_kind.unwrap_or_default(),
            workspace: r.workspace.unwrap_or_default(),
            acceptance: r
                .acceptance
                .iter()
                .map(|a| a.trim().to_string())
                .filter(|a| !a.is_empty())
                .collect(),
        });
    }
    // Dependency checks.
    let ids: BTreeSet<&str> = steps
        .iter()
        .map(|s| s.id.as_str())
        .filter(|id| !id.is_empty())
        .collect();
    for step in &steps {
        for dep in &step.depends_on {
            if *dep == step.id {
                errors.push(OrchestrationValidationError::SelfDependency {
                    step_id: step.id.clone(),
                });
            } else if !ids.contains(dep.as_str()) {
                errors.push(OrchestrationValidationError::UnknownDependency {
                    step_id: step.id.clone(),
                    dependency_id: dep.clone(),
                });
            }
        }
    }

    // Gates: attach to the step they follow.
    let mut gates: Vec<OrchestrationGate> = Vec::new();
    let mut gate_questions: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for g in &raw.gates {
        let after = trimmed(g.after_step.as_deref());
        if after.is_empty() || !ids.contains(after.as_str()) {
            errors.push(OrchestrationValidationError::UnknownGateStep { after_step: after });
            continue;
        }
        let question = trimmed(g.question.as_deref());
        gate_questions
            .entry(after.clone())
            .or_default()
            .push(if question.is_empty() {
                "(no question given)".to_string()
            } else {
                question.clone()
            });
        gates.push(OrchestrationGate {
            after_step: after,
            question,
            options: g
                .options
                .iter()
                .map(|o| o.trim().to_string())
                .filter(|o| !o.is_empty())
                .collect(),
        });
    }

    // Graph scheduling only makes sense on a structurally sound id/dependency set.
    let graph_ok = !steps.is_empty()
        && steps.len() <= MAX_ORCHESTRATION_STEPS
        && duplicated.is_empty()
        && !errors.iter().any(|e| {
            matches!(
                e,
                OrchestrationValidationError::EmptyStepId { .. }
                    | OrchestrationValidationError::InvalidStepId { .. }
                    | OrchestrationValidationError::SelfDependency { .. }
                    | OrchestrationValidationError::UnknownDependency { .. }
            )
        });

    let mut waves = Vec::new();
    if graph_ok {
        match schedule_waves(&steps) {
            Ok(w) => {
                if w.len() > MAX_ORCHESTRATION_WAVES {
                    errors.push(OrchestrationValidationError::MaxWaveDepthExceeded {
                        depth: w.len(),
                        max: MAX_ORCHESTRATION_WAVES,
                    });
                }
                waves = w;
            }
            Err(cycle) => errors.push(OrchestrationValidationError::CycleDetected { step_ids: cycle }),
        }
    }

    if !errors.is_empty() {
        errors.sort();
        errors.dedup();
        return Err(errors);
    }

    for step in &mut steps {
        let questions = gate_questions.get(&step.id).cloned().unwrap_or_default();
        classify_step(step, &questions);
    }

    // Deterministic order: by wave, then id.
    let wave_of: BTreeMap<&str, usize> = waves
        .iter()
        .flat_map(|w| w.step_ids.iter().map(move |id| (id.as_str(), w.wave_index)))
        .collect();
    steps.sort_by(|a, b| {
        let wa = wave_of.get(a.id.as_str()).copied().unwrap_or(usize::MAX);
        let wb = wave_of.get(b.id.as_str()).copied().unwrap_or(usize::MAX);
        wa.cmp(&wb).then_with(|| a.id.cmp(&b.id))
    });

    let high_risk_step_ids: Vec<String> = steps
        .iter()
        .filter(|s| s.risk_level == OrchestrationStepRisk::High)
        .map(|s| s.id.clone())
        .collect();

    Ok(OrchestrationPlan {
        goal,
        summary: trimmed(raw.summary.as_deref()),
        steps,
        waves,
        gates,
        max_parallel,
        risks: raw
            .risks
            .iter()
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .collect(),
        // Planning never starts workers: every plan waits for user confirmation.
        requires_plan_review: true,
        high_risk_step_ids,
    })
}

/// Kahn's algorithm in waves. `Err` carries exactly the ids of steps that lie
/// on a dependency cycle (sorted), excluding steps merely downstream of one.
pub fn schedule_waves(steps: &[OrchestrationStep]) -> Result<Vec<OrchestrationWave>, Vec<String>> {
    let ids: BTreeSet<&str> = steps.iter().map(|s| s.id.as_str()).collect();
    let mut deps: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut dependents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for s in steps {
        let entry = deps.entry(s.id.as_str()).or_default();
        for d in &s.depends_on {
            if ids.contains(d.as_str()) && d != &s.id {
                entry.insert(d.as_str());
                dependents.entry(d.as_str()).or_default().insert(s.id.as_str());
            }
        }
    }

    let mut remaining: BTreeMap<&str, usize> = deps.iter().map(|(id, d)| (*id, d.len())).collect();
    let mut waves = Vec::new();
    let mut scheduled = 0usize;
    loop {
        let ready: Vec<&str> = remaining.iter().filter(|(_, n)| **n == 0).map(|(id, _)| *id).collect();
        if ready.is_empty() {
            break;
        }
        for id in &ready {
            remaining.remove(id);
            scheduled += 1;
            if let Some(next) = dependents.get(id) {
                for n in next {
                    if let Some(count) = remaining.get_mut(n) {
                        *count -= 1;
                    }
                }
            }
        }
        waves.push(OrchestrationWave {
            wave_index: waves.len(),
            step_ids: ready.iter().map(|s| s.to_string()).collect(),
        });
    }

    if scheduled == steps.len() && remaining.is_empty() {
        return Ok(waves);
    }

    // Leftovers are cycle members or downstream of a cycle. A leftover is a
    // cycle member iff it can reach itself through leftover dependencies.
    let left: BTreeSet<&str> = remaining.keys().copied().collect();
    let mut members = Vec::new();
    for &start in &left {
        let mut stack: Vec<&str> = deps
            .get(start)
            .map(|d| d.iter().copied().filter(|x| left.contains(x)).collect())
            .unwrap_or_default();
        let mut visited: BTreeSet<&str> = BTreeSet::new();
        let mut on_cycle = false;
        while let Some(node) = stack.pop() {
            if node == start {
                on_cycle = true;
                break;
            }
            if !visited.insert(node) {
                continue;
            }
            if let Some(d) = deps.get(node) {
                stack.extend(d.iter().copied().filter(|x| left.contains(x)));
            }
        }
        if on_cycle {
            members.push(start.to_string());
        }
    }
    members.sort();
    Err(members)
}
