//! Built-in enterprise Squad workflow blueprints.
//!
//! Clean-room runnable presets that define concrete role rosters and ordered
//! starter task DAGs, resolving against the current user's live eligible
//! assistant catalog so they can be saved as real `SquadTemplate` rows and
//! launched end-to-end onto the Team runtime and Task Board.

#![allow(clippy::disallowed_types)]

use std::collections::{HashMap, HashSet};

use aionui_api_types::{
    NativeToolEnforcement, SquadBlueprint, SquadBlueprintCategory, SquadBlueprintRole, SquadBlueprintRoleAssignment,
    SquadBlueprintStarterTask, SquadLeaderMode, SquadMember, SquadSeedTaskInput, SquadTemplateInput, SquadToolProfile,
    SquadVisibility, squad_native_tool_enforcement,
};
use aionui_common::ApiError;
use axum::http::StatusCode;
use serde_json::json;

use crate::ports::TeamAssistantCatalogEntry;

#[derive(Debug, Clone, Copy)]
pub struct BlueprintRoleDef {
    pub role_title: &'static str,
    pub role_description: &'static str,
    pub max_parallel: u32,
}

#[derive(Debug, Clone, Copy)]
pub struct BlueprintTaskDef {
    pub subject: &'static str,
    pub description: &'static str,
    pub owner_role: &'static str,
    pub depends_on: &'static [usize],
}

#[derive(Debug, Clone, Copy)]
pub struct BlueprintDef {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    pub category: SquadBlueprintCategory,
    pub recommended_leader_mode: SquadLeaderMode,
    pub roles: &'static [BlueprintRoleDef],
    pub starter_tasks: &'static [BlueprintTaskDef],
}

const FEATURE_DELIVERY_ROLES: &[BlueprintRoleDef] = &[
    BlueprintRoleDef {
        role_title: "Architect",
        role_description: "Designs interfaces, data flow, edge cases, and acceptance criteria before implementation.",
        max_parallel: 1,
    },
    BlueprintRoleDef {
        role_title: "Implementer",
        role_description: "Implements the feature and unit/integration tests in the shared workspace according to the design.",
        max_parallel: 1,
    },
    BlueprintRoleDef {
        role_title: "Reviewer",
        role_description: "Audits diff correctness, security boundaries, regressions, and test coverage before sign-off.",
        max_parallel: 1,
    },
];

const FEATURE_DELIVERY_TASKS: &[BlueprintTaskDef] = &[
    BlueprintTaskDef {
        subject: "Scope & technical design",
        description: "Inspect the codebase, define interfaces, edge cases, and concrete acceptance criteria.",
        owner_role: "Architect",
        depends_on: &[],
    },
    BlueprintTaskDef {
        subject: "Implement feature & tests",
        description: "Build the approved design and add unit and integration tests covering happy paths and failure modes.",
        owner_role: "Implementer",
        depends_on: &[0],
    },
    BlueprintTaskDef {
        subject: "Code review & verification",
        description: "Review the diff, run verification checks, and report any defects or confirm readiness for handoff.",
        owner_role: "Reviewer",
        depends_on: &[1],
    },
];

const CODE_REVIEW_ROLES: &[BlueprintRoleDef] = &[
    BlueprintRoleDef {
        role_title: "Correctness Reviewer",
        role_description: "Checks business logic, API contracts, concurrency invariants, and edge cases.",
        max_parallel: 1,
    },
    BlueprintRoleDef {
        role_title: "Security & Reliability Auditor",
        role_description: "Reviews auth boundaries, input validation, error handling, and resource safety.",
        max_parallel: 1,
    },
    BlueprintRoleDef {
        role_title: "Test & Maintainability Reviewer",
        role_description: "Evaluates test coverage, regression risk, readability, and performance impact.",
        max_parallel: 1,
    },
];

const CODE_REVIEW_TASKS: &[BlueprintTaskDef] = &[
    BlueprintTaskDef {
        subject: "Audit logic & contract correctness",
        description: "Verify behavioral correctness, API compatibility, state transitions, and boundary conditions.",
        owner_role: "Correctness Reviewer",
        depends_on: &[],
    },
    BlueprintTaskDef {
        subject: "Audit security & failure modes",
        description: "Check permission boundaries, untrusted input handling, error propagation, and leak risks.",
        owner_role: "Security & Reliability Auditor",
        depends_on: &[],
    },
    BlueprintTaskDef {
        subject: "Verify test coverage & maintainability",
        description: "Assess automated test depth, missing negative cases, and long-term maintainability.",
        owner_role: "Test & Maintainability Reviewer",
        depends_on: &[],
    },
    BlueprintTaskDef {
        subject: "Synthesize review findings & verdict",
        description: "Consolidate specialist findings into prioritized action items and an approve/request-changes verdict.",
        owner_role: "Leader",
        depends_on: &[0, 1, 2],
    },
];

const INCIDENT_TRIAGE_ROLES: &[BlueprintRoleDef] = &[
    BlueprintRoleDef {
        role_title: "Diagnostics Investigator",
        role_description: "Collects logs, traces, reproduction steps, and isolates the root cause.",
        max_parallel: 1,
    },
    BlueprintRoleDef {
        role_title: "Mitigation Engineer",
        role_description: "Prepares a minimal-blast-radius fix or safe rollback plan with targeted regression tests.",
        max_parallel: 1,
    },
    BlueprintRoleDef {
        role_title: "Verification Analyst",
        role_description: "Validates recovery against failure modes and drafts the post-incident summary.",
        max_parallel: 1,
    },
];

const INCIDENT_TRIAGE_TASKS: &[BlueprintTaskDef] = &[
    BlueprintTaskDef {
        subject: "Reproduce & isolate root cause",
        description: "Gather evidence, reproduce the failure, and pinpoint the exact triggering condition and component.",
        owner_role: "Diagnostics Investigator",
        depends_on: &[],
    },
    BlueprintTaskDef {
        subject: "Prepare mitigation or fix",
        description: "Implement a minimal, safe fix or rollback patch and add a regression test for the root cause.",
        owner_role: "Mitigation Engineer",
        depends_on: &[0],
    },
    BlueprintTaskDef {
        subject: "Verify recovery & write incident brief",
        description: "Confirm the mitigation resolves the incident without side effects and summarize timeline and follow-ups.",
        owner_role: "Verification Analyst",
        depends_on: &[1],
    },
];

const RELEASE_READINESS_ROLES: &[BlueprintRoleDef] = &[
    BlueprintRoleDef {
        role_title: "Build & CI Verifier",
        role_description: "Verifies build health, automated test suites, dependency audits, and packaging checks.",
        max_parallel: 1,
    },
    BlueprintRoleDef {
        role_title: "Regression QA",
        role_description: "Runs critical-path smoke checks and flags any release-blocking regressions.",
        max_parallel: 1,
    },
    BlueprintRoleDef {
        role_title: "Changelog & Docs Editor",
        role_description: "Compiles user-facing release notes, breaking changes, and upgrade instructions.",
        max_parallel: 1,
    },
];

const RELEASE_READINESS_TASKS: &[BlueprintTaskDef] = &[
    BlueprintTaskDef {
        subject: "Verify CI, tests & dependency audit",
        description: "Check formatting, lints, test suites, and security audit status across the release candidate.",
        owner_role: "Build & CI Verifier",
        depends_on: &[],
    },
    BlueprintTaskDef {
        subject: "Run critical-path regression checks",
        description: "Exercise core end-to-end user flows and report any regressions or release blockers.",
        owner_role: "Regression QA",
        depends_on: &[],
    },
    BlueprintTaskDef {
        subject: "Draft release notes & go/no-go checklist",
        description: "Synthesize verification results into release notes, known caveats, and a clear go/no-go recommendation.",
        owner_role: "Changelog & Docs Editor",
        depends_on: &[0, 1],
    },
];

const BUILTIN_BLUEPRINTS: &[BlueprintDef] = &[
    BlueprintDef {
        id: "feature-delivery",
        name: "Feature Delivery Squad",
        description: "End-to-end feature delivery with dedicated Architect, Implementer, and Reviewer roles wired to a sequential design -> build -> review task graph.",
        category: SquadBlueprintCategory::Engineering,
        recommended_leader_mode: SquadLeaderMode::RouteOnly,
        roles: FEATURE_DELIVERY_ROLES,
        starter_tasks: FEATURE_DELIVERY_TASKS,
    },
    BlueprintDef {
        id: "code-review",
        name: "PR & Code Review Squad",
        description: "Parallel specialist code review across correctness, security/reliability, and test quality, followed by Leader synthesis.",
        category: SquadBlueprintCategory::Quality,
        recommended_leader_mode: SquadLeaderMode::RouteOnly,
        roles: CODE_REVIEW_ROLES,
        starter_tasks: CODE_REVIEW_TASKS,
    },
    BlueprintDef {
        id: "incident-triage",
        name: "Incident Triage & Recovery Squad",
        description: "Structured incident response: root-cause isolation, minimal-blast-radius mitigation, and recovery verification brief.",
        category: SquadBlueprintCategory::Operations,
        recommended_leader_mode: SquadLeaderMode::RouteOnly,
        roles: INCIDENT_TRIAGE_ROLES,
        starter_tasks: INCIDENT_TRIAGE_TASKS,
    },
    BlueprintDef {
        id: "release-readiness",
        name: "Release Readiness Squad",
        description: "Pre-release verification combining CI/audit checks, regression QA, and release notes / go-no-go sign-off.",
        category: SquadBlueprintCategory::Release,
        recommended_leader_mode: SquadLeaderMode::RouteOnly,
        roles: RELEASE_READINESS_ROLES,
        starter_tasks: RELEASE_READINESS_TASKS,
    },
];

pub fn builtin_blueprints() -> &'static [BlueprintDef] {
    BUILTIN_BLUEPRINTS
}

pub fn find_blueprint(id: &str) -> Option<&'static BlueprintDef> {
    let trimmed = id.trim();
    BUILTIN_BLUEPRINTS.iter().find(|bp| bp.id == trimmed)
}

fn supports_route_only_leader(entry: &TeamAssistantCatalogEntry) -> bool {
    squad_native_tool_enforcement(&entry.backend, SquadToolProfile::RouteOnlyLeader) == NativeToolEnforcement::Enforced
}

/// Deterministically picks suggested leader + distinct member assistants from
/// the user's live eligible assistant catalog.
pub fn resolve_blueprint(def: &BlueprintDef, catalog: &[TeamAssistantCatalogEntry]) -> SquadBlueprint {
    // Prefer an assistant whose backend enforces RouteOnlyLeader when the
    // blueprint recommends RouteOnly; otherwise fall back to the first
    // eligible assistant and suggest RouteAndWork so the user gets a runnable
    // suggestion without hitting SQUAD_LEADER_BACKEND_UNENFORCEABLE.
    let leader_entry = if def.recommended_leader_mode == SquadLeaderMode::RouteOnly {
        catalog
            .iter()
            .find(|e| supports_route_only_leader(e))
            .or_else(|| catalog.first())
    } else {
        catalog.first()
    };

    let suggested_leader_assistant_id = leader_entry.map(|e| e.assistant_id.clone());
    let suggested_leader_mode = match (def.recommended_leader_mode, leader_entry) {
        (SquadLeaderMode::RouteOnly, Some(entry)) if !supports_route_only_leader(entry) => {
            SquadLeaderMode::RouteAndWork
        }
        (mode, _) => mode,
    };

    let mut used: HashSet<&str> = HashSet::new();
    if let Some(ref leader_id) = suggested_leader_assistant_id {
        used.insert(leader_id.as_str());
    }

    let mut remaining = catalog.iter().filter(|e| !used.contains(e.assistant_id.as_str()));
    let mut roles = Vec::with_capacity(def.roles.len());
    let mut missing_members = 0usize;
    for role in def.roles {
        let picked = remaining.next().map(|e| e.assistant_id.clone());
        if picked.is_none() {
            missing_members += 1;
        }
        roles.push(SquadBlueprintRole {
            role_title: role.role_title.to_owned(),
            role_description: role.role_description.to_owned(),
            max_parallel: role.max_parallel,
            suggested_assistant_id: picked,
        });
    }

    let missing_assistants = usize::from(suggested_leader_assistant_id.is_none()) + missing_members;
    let starter_tasks = def
        .starter_tasks
        .iter()
        .map(|t| SquadBlueprintStarterTask {
            subject: t.subject.to_owned(),
            description: t.description.to_owned(),
            owner_role: t.owner_role.to_owned(),
            depends_on: t.depends_on.to_vec(),
        })
        .collect();

    SquadBlueprint {
        id: def.id.to_owned(),
        name: def.name.to_owned(),
        description: def.description.to_owned(),
        category: def.category,
        recommended_leader_mode: def.recommended_leader_mode,
        suggested_leader_mode,
        suggested_leader_assistant_id,
        roles,
        starter_tasks,
        ready: missing_assistants == 0,
        missing_assistants,
    }
}

pub struct BlueprintCreateOverrides {
    pub name: Option<String>,
    pub description: Option<String>,
    pub leader_assistant_id: Option<String>,
    pub leader_mode: Option<SquadLeaderMode>,
    pub member_assignments: Vec<SquadBlueprintRoleAssignment>,
    pub visibility: SquadVisibility,
}

/// Resolves a blueprint + optional caller overrides into a concrete
/// `SquadTemplateInput` ready for the standard Squad validation & creation
/// pipeline.
pub fn build_template_input(
    def: &BlueprintDef,
    catalog: &[TeamAssistantCatalogEntry],
    overrides: BlueprintCreateOverrides,
) -> Result<SquadTemplateInput, ApiError> {
    let mut role_overrides: HashMap<String, String> = HashMap::new();
    let valid_roles: HashSet<String> = def.roles.iter().map(|r| r.role_title.to_lowercase()).collect();
    for assignment in overrides.member_assignments {
        let key = assignment.role_title.trim().to_lowercase();
        if !valid_roles.contains(&key) {
            return Err(ApiError::coded(
                StatusCode::BAD_REQUEST,
                "squad_blueprint_unknown_role",
                format!(
                    "squad_blueprint_unknown_role: role '{}' is not defined by blueprint '{}'",
                    assignment.role_title.trim(),
                    def.id
                ),
                Some(json!({ "blueprint_id": def.id, "role_title": assignment.role_title })),
            ));
        }
        role_overrides.insert(key, assignment.assistant_id.trim().to_owned());
    }

    let resolved = resolve_blueprint(def, catalog);

    let explicit_leader = overrides
        .leader_assistant_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let leader_assistant_id = match explicit_leader.or(resolved.suggested_leader_assistant_id) {
        Some(id) => id,
        None => {
            return Err(ApiError::coded(
                StatusCode::BAD_REQUEST,
                "squad_blueprint_insufficient_assistants",
                format!(
                    "squad_blueprint_insufficient_assistants: blueprint '{}' needs {} distinct eligible assistants",
                    def.id,
                    def.roles.len() + 1
                ),
                Some(json!({
                    "blueprint_id": def.id,
                    "required": def.roles.len() + 1,
                    "available": catalog.len(),
                })),
            ));
        }
    };

    let leader_mode = match overrides.leader_mode {
        Some(mode) => mode,
        None => {
            let entry = catalog.iter().find(|e| e.assistant_id == leader_assistant_id);
            match (def.recommended_leader_mode, entry) {
                (SquadLeaderMode::RouteOnly, Some(e)) if !supports_route_only_leader(e) => {
                    SquadLeaderMode::RouteAndWork
                }
                (mode, _) => mode,
            }
        }
    };

    // Reserve explicitly chosen assistants first (leader + explicit role
    // overrides), then auto-fill any unassigned roles from remaining eligible
    // assistants so caller overrides never collide with auto-picked ones.
    let mut reserved: HashSet<String> = HashSet::from([leader_assistant_id.clone()]);
    for aid in role_overrides.values() {
        if !aid.is_empty() {
            reserved.insert(aid.clone());
        }
    }
    let mut pool = catalog
        .iter()
        .filter(|e| !reserved.contains(&e.assistant_id))
        .map(|e| e.assistant_id.clone());

    let mut members = Vec::with_capacity(def.roles.len());
    for role in def.roles {
        let key = role.role_title.to_lowercase();
        let assistant_id = match role_overrides.get(&key) {
            Some(id) => id.clone(),
            None => match pool.next() {
                Some(id) => id,
                None => {
                    return Err(ApiError::coded(
                        StatusCode::BAD_REQUEST,
                        "squad_blueprint_insufficient_assistants",
                        format!(
                            "squad_blueprint_insufficient_assistants: blueprint '{}' needs {} distinct eligible assistants",
                            def.id,
                            def.roles.len() + 1
                        ),
                        Some(json!({
                            "blueprint_id": def.id,
                            "required": def.roles.len() + 1,
                            "available": catalog.len(),
                            "unassigned_role": role.role_title,
                        })),
                    ));
                }
            },
        };
        members.push(SquadMember {
            assistant_id,
            role_title: role.role_title.to_owned(),
            role_description: role.role_description.to_owned(),
            max_parallel: role.max_parallel,
        });
    }

    let name = overrides
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(def.name)
        .to_owned();
    let description = overrides
        .description
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(def.description)
        .to_owned();

    Ok(SquadTemplateInput {
        name,
        description,
        leader_assistant_id,
        leader_mode,
        members,
        visibility: overrides.visibility,
    })
}

/// Converts a blueprint's starter task DAG into concrete `SquadSeedTaskInput`
/// entries carrying the user's objective so each role has full context on the
/// team task board.
pub fn build_launch_tasks(def: &BlueprintDef, objective: &str) -> Vec<SquadSeedTaskInput> {
    let trimmed_objective = objective.trim();
    def.starter_tasks
        .iter()
        .map(|t| {
            let description = if trimmed_objective.is_empty() {
                t.description.to_owned()
            } else {
                format!("{}\n\nObjective: {trimmed_objective}", t.description)
            };
            SquadSeedTaskInput {
                subject: t.subject.to_owned(),
                description: Some(description),
                owner_role: Some(t.owner_role.to_owned()),
                depends_on: t.depends_on.to_vec(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_api_types::SQUAD_MAX_PARTICIPANTS;

    fn entry(id: &str, backend: &str) -> TeamAssistantCatalogEntry {
        TeamAssistantCatalogEntry {
            assistant_id: id.to_owned(),
            name: id.to_owned(),
            backend: backend.to_owned(),
            description: String::new(),
            skills: Vec::new(),
        }
    }

    #[test]
    fn all_builtin_blueprints_are_valid_dags_and_within_participant_limit() {
        let mut seen_ids = HashSet::new();
        for bp in builtin_blueprints() {
            assert!(seen_ids.insert(bp.id), "duplicate blueprint id {}", bp.id);
            assert!(!bp.roles.is_empty(), "{} needs roles", bp.id);
            assert!(
                bp.roles.len() + 1 <= SQUAD_MAX_PARTICIPANTS,
                "{} exceeds SQUAD_MAX_PARTICIPANTS",
                bp.id
            );
            let role_names: HashSet<&str> = bp.roles.iter().map(|r| r.role_title).collect();
            assert_eq!(role_names.len(), bp.roles.len(), "duplicate role titles in {}", bp.id);
            assert!(!bp.starter_tasks.is_empty(), "{} needs starter tasks", bp.id);
            for (idx, task) in bp.starter_tasks.iter().enumerate() {
                assert!(!task.subject.trim().is_empty());
                assert!(
                    task.owner_role == "Leader" || role_names.contains(task.owner_role),
                    "{}: task {idx} owner_role '{}' not in roles",
                    bp.id,
                    task.owner_role
                );
                for &dep in task.depends_on {
                    assert!(dep < idx, "{}: task {idx} has non-DAG dep {dep}", bp.id);
                }
            }
        }
    }

    #[test]
    fn resolve_prefers_enforced_backend_for_route_only_leader() {
        let catalog = vec![
            entry("codex-1", "codex"),
            entry("claude-lead", "claude"),
            entry("codex-2", "codex"),
            entry("codex-3", "codex"),
        ];
        let bp = resolve_blueprint(find_blueprint("feature-delivery").unwrap(), &catalog);
        assert!(bp.ready);
        assert_eq!(bp.missing_assistants, 0);
        assert_eq!(bp.suggested_leader_assistant_id.as_deref(), Some("claude-lead"));
        assert_eq!(bp.suggested_leader_mode, SquadLeaderMode::RouteOnly);
        let member_ids: Vec<&str> = bp
            .roles
            .iter()
            .map(|r| r.suggested_assistant_id.as_deref().unwrap())
            .collect();
        assert_eq!(member_ids, vec!["codex-1", "codex-2", "codex-3"]);
    }

    #[test]
    fn resolve_falls_back_to_route_and_work_when_no_enforced_backend_exists() {
        let catalog = vec![
            entry("c1", "codex"),
            entry("c2", "codex"),
            entry("c3", "codex"),
            entry("c4", "codex"),
        ];
        let bp = resolve_blueprint(find_blueprint("code-review").unwrap(), &catalog);
        assert!(bp.ready);
        assert_eq!(bp.suggested_leader_assistant_id.as_deref(), Some("c1"));
        assert_eq!(bp.suggested_leader_mode, SquadLeaderMode::RouteAndWork);
    }

    #[test]
    fn resolve_reports_missing_assistants_when_catalog_is_small() {
        let catalog = vec![entry("claude-1", "claude"), entry("codex-1", "codex")];
        let bp = resolve_blueprint(find_blueprint("incident-triage").unwrap(), &catalog);
        assert!(!bp.ready);
        assert_eq!(bp.missing_assistants, 2);
        assert_eq!(bp.roles[0].suggested_assistant_id.as_deref(), Some("codex-1"));
        assert_eq!(bp.roles[1].suggested_assistant_id, None);
        assert_eq!(bp.roles[2].suggested_assistant_id, None);
    }

    #[test]
    fn build_template_input_respects_overrides_without_auto_fill_collision() {
        let catalog = vec![
            entry("a1", "claude"),
            entry("a2", "claude"),
            entry("a3", "claude"),
            entry("a4", "claude"),
        ];
        let input = build_template_input(
            find_blueprint("feature-delivery").unwrap(),
            &catalog,
            BlueprintCreateOverrides {
                name: Some("Custom Delivery".into()),
                description: None,
                leader_assistant_id: Some("a4".into()),
                leader_mode: None,
                member_assignments: vec![SquadBlueprintRoleAssignment {
                    role_title: "Reviewer".into(),
                    assistant_id: "a1".into(),
                }],
                visibility: SquadVisibility::Private,
            },
        )
        .unwrap();
        assert_eq!(input.name, "Custom Delivery");
        assert_eq!(input.leader_assistant_id, "a4");
        assert_eq!(input.leader_mode, SquadLeaderMode::RouteOnly);
        let ids: HashSet<&str> = std::iter::once(input.leader_assistant_id.as_str())
            .chain(input.members.iter().map(|m| m.assistant_id.as_str()))
            .collect();
        assert_eq!(ids.len(), 4, "all 4 participants must be distinct");
        assert_eq!(input.members[2].role_title, "Reviewer");
        assert_eq!(input.members[2].assistant_id, "a1");
    }

    #[test]
    fn build_template_input_rejects_unknown_role_override() {
        let catalog = vec![
            entry("a1", "claude"),
            entry("a2", "claude"),
            entry("a3", "claude"),
            entry("a4", "claude"),
        ];
        let err = build_template_input(
            find_blueprint("feature-delivery").unwrap(),
            &catalog,
            BlueprintCreateOverrides {
                name: None,
                description: None,
                leader_assistant_id: None,
                leader_mode: None,
                member_assignments: vec![SquadBlueprintRoleAssignment {
                    role_title: "Nonexistent".into(),
                    assistant_id: "a2".into(),
                }],
                visibility: SquadVisibility::Private,
            },
        )
        .unwrap_err();
        assert!(
            matches!(err, ApiError::Coded { code, .. } if code == "squad_blueprint_unknown_role"),
            "{err:?}"
        );
    }

    #[test]
    fn build_launch_tasks_embeds_objective_and_preserves_dag() {
        let tasks = build_launch_tasks(
            find_blueprint("code-review").unwrap(),
            "Review PR #342 for auth regressions",
        );
        assert_eq!(tasks.len(), 4);
        assert_eq!(tasks[3].owner_role.as_deref(), Some("Leader"));
        assert_eq!(tasks[3].depends_on, vec![0, 1, 2]);
        assert!(tasks[0].description.as_deref().unwrap().contains("Review PR #342"));
    }
}
