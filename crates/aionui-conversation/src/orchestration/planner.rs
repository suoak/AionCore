//! Structured planner-output parsing and the deterministic fallback plan.

use super::plan_schema::*;
use super::validate::{RawOrchestrationPlan, validate_and_schedule_plan};

/// Longest planner output accepted, in bytes.
pub const MAX_PLANNER_OUTPUT_BYTES: usize = 256 * 1024;

/// Why planner output could not become a valid plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrchestrationPlanParseError {
    /// Output was empty or whitespace.
    EmptyOutput,
    /// Output exceeded [\`MAX_PLANNER_OUTPUT_BYTES\`].
    OutputTooLarge { bytes: usize, max_bytes: usize },
    /// No balanced JSON object was found.
    NoJsonObject,
    /// A JSON object was found but did not deserialize into a plan.
    InvalidJson(String),
    /// The plan parsed but failed validation.
    InvalidPlan(Vec<OrchestrationValidationError>),
}

impl std::fmt::Display for OrchestrationPlanParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyOutput => write!(f, "planner output is empty"),
            Self::OutputTooLarge { bytes, max_bytes } => {
                write!(f, "planner output is {bytes} bytes, max is {max_bytes}")
            }
            Self::NoJsonObject => write!(f, "planner output contains no JSON object"),
            Self::InvalidJson(e) => write!(f, "planner output is not a valid plan JSON: {e}"),
            Self::InvalidPlan(errors) => {
                let list: Vec<String> = errors.iter().map(ToString::to_string).collect();
                write!(f, "plan failed validation: {}", list.join("; "))
            }
        }
    }
}

impl std::error::Error for OrchestrationPlanParseError {}

/// Extract the first balanced top-level JSON object, ignoring braces inside strings.
fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(start) {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..=i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// Strip a surrounding markdown code fence if the whole output is fenced.
fn strip_code_fence(text: &str) -> &str {
    let t = text.trim();
    let Some(rest) = t.strip_prefix("\u{60}\u{60}\u{60}") else {
        return t;
    };
    // Drop the info string on the opening fence line (e.g. json).
    let body = match rest.find('\n') {
        Some(nl) => &rest[nl + 1..],
        None => rest,
    };
    let body = body.trim_end();
    body.strip_suffix("\u{60}\u{60}\u{60}").unwrap_or(body).trim()
}

/// Find a fenced block embedded in prose and return its body.
fn inner_fence(text: &str) -> Option<&str> {
    let fence = "\u{60}\u{60}\u{60}";
    let open = text.find(fence)?;
    let after = &text[open + 3..];
    let nl = after.find('\n')?;
    let body = &after[nl + 1..];
    let close = body.find(fence)?;
    Some(body[..close].trim())
}

/// Parse planner output (optionally fenced, optionally surrounded by prose),
/// then validate and schedule it.
///
/// When the JSON omits the goal, \`fallback_goal\` (the user's original goal) is used.
pub fn parse_orchestration_plan_json(
    raw_output: &str,
    fallback_goal: &str,
) -> Result<OrchestrationPlan, OrchestrationPlanParseError> {
    if raw_output.len() > MAX_PLANNER_OUTPUT_BYTES {
        return Err(OrchestrationPlanParseError::OutputTooLarge {
            bytes: raw_output.len(),
            max_bytes: MAX_PLANNER_OUTPUT_BYTES,
        });
    }
    if raw_output.trim().is_empty() {
        return Err(OrchestrationPlanParseError::EmptyOutput);
    }
    let unfenced = strip_code_fence(raw_output);
    let candidate = if unfenced == raw_output.trim() {
        inner_fence(raw_output).unwrap_or(unfenced)
    } else {
        unfenced
    };
    let json = extract_json_object(candidate)
        .or_else(|| extract_json_object(raw_output))
        .ok_or(OrchestrationPlanParseError::NoJsonObject)?;
    let mut raw: RawOrchestrationPlan =
        serde_json::from_str(json).map_err(|e| OrchestrationPlanParseError::InvalidJson(e.to_string()))?;
    if raw.goal.as_deref().map(str::trim).unwrap_or("").is_empty() {
        raw.goal = Some(fallback_goal.to_string());
    }
    validate_and_schedule_plan(raw).map_err(OrchestrationPlanParseError::InvalidPlan)
}

/// Safe deterministic one-step plan used when no planner is available or its
/// output cannot be parsed. The single step carries the goal verbatim and is
/// still risk-classified, so a high-risk goal keeps its decision gate.
pub fn build_fallback_single_step_plan(goal: &str) -> Result<OrchestrationPlan, Vec<OrchestrationValidationError>> {
    let goal_trimmed = goal.trim();
    let title: String = goal_trimmed
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .chars()
        .take(MAX_STEP_TITLE_CHARS)
        .collect();
    let raw = RawOrchestrationPlan {
        goal: Some(goal_trimmed.to_string()),
        summary: Some("Single-step fallback plan: no validated planner output was available.".to_string()),
        steps: vec![super::validate::RawOrchestrationStep {
            id: Some("step-1".to_string()),
            title: Some(if title.is_empty() {
                "Untitled goal".to_string()
            } else {
                title
            }),
            description: Some(goal_trimmed.to_string()),
            estimated_kind: Some(OrchestrationStepKind::Work),
            workspace: Some(OrchestrationWorkspace::Shared),
            ..Default::default()
        }],
        ..Default::default()
    };
    validate_and_schedule_plan(raw)
}
