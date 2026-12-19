//! Squad template CRUD (M8 E7-1). Contract: m8-s5.md "E7 Squad".
//!
//! Decisions (defaults from E7-squad.md §5, recorded in m8-s5.md):
//! - D7-1 Leader defaults to `route_only` (dispatches, never works).
//! - D7-4 members can never spawn sub-agents (hard rule, no template field).
//! - D7-5 at most 6 participants, Leader included.
//! - "Eligible Assistant" = what the Team catalog offers
//!   ([`TeamAssistantCatalogPort::list_team_selectable_assistants`]):
//!   enabled, `team_selectable`, with an agent binding.
//! - Every refusal carries a stable `code` (`ApiError::Coded`).

#![allow(clippy::disallowed_types)]

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use aionui_api_types::{
    ApiResponse, AssistantBrief, DeleteSquadResponse, ListSquadsQuery, NativeToolEnforcement,
    SQUAD_LEADER_BACKEND_UNENFORCEABLE, SQUAD_MAX_PARTICIPANTS, SQUAD_SUBAGENT_SPAWN_FORBIDDEN, SquadBlueprint,
    SquadBlueprintCreateInput, SquadBlueprintLaunchInput, SquadBlueprintLaunchResponse, SquadInstantiateInput,
    SquadInstantiateResponse, SquadLeaderMode, SquadMember, SquadPreview, SquadPreviewBlocker, SquadPreviewParticipant,
    SquadSeedTaskInput, SquadTemplate, SquadTemplateInput, SquadTemplatePatch, SquadToolProfile, SquadVisibility,
    TeamAgentInput, squad_native_tool_enforcement,
};
use aionui_auth::CurrentUser;
use aionui_common::{ApiError, generate_id, now_ms};
use aionui_db::models::SquadTemplateRow;
use aionui_db::{
    CreateSquadTemplateParams, DbError, ISquadTemplateRepository, SQUAD_NAME_CONFLICT_PREFIX,
    SQUAD_STALE_CONFLICT_PREFIX, UpdateSquadTemplateParams,
};
use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Json, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use serde_json::json;

use crate::ports::{TeamAssistantCatalogEntry, TeamAssistantCatalogPort};

pub const SQUAD_NAME_MAX_CHARS: usize = 100;
pub const SQUAD_DESCRIPTION_MAX_CHARS: usize = 2000;
pub const SQUAD_ROLE_TITLE_MAX_CHARS: usize = 60;
pub const SQUAD_ROLE_DESCRIPTION_MAX_CHARS: usize = 2000;
pub const SQUAD_MAX_PARALLEL_LIMIT: u32 = 4;
pub const SQUAD_SEED_TASKS_MAX: usize = 20;
pub const SQUAD_SEED_TASK_SUBJECT_MAX_CHARS: usize = 200;
pub const SQUAD_SEED_TASK_DESCRIPTION_MAX_CHARS: usize = 4000;
pub const SQUAD_BLUEPRINT_OBJECTIVE_MAX_CHARS: usize = 4000;

#[derive(Clone)]
pub struct SquadRouterState {
    pub repo: Arc<dyn ISquadTemplateRepository>,
    pub catalog: Arc<dyn TeamAssistantCatalogPort>,
    /// Team service used by `POST /api/squads/{id}/instantiate`. `None` (unit
    /// tests) answers 503 `squad_instantiate_unavailable`.
    pub teams: Option<Arc<crate::service::TeamSessionService>>,
    /// M8 Q12: shared worktree per work item. `None` keeps the plain shared
    /// workspace (pre-Q12 behaviour).
    pub work_item_worktrees: Option<Arc<dyn crate::ports::SquadWorkItemWorktreePort>>,
    /// Optional work-item provisioner used by
    /// `POST /api/squads/blueprints/{id}/launch` to create an E6 task-board
    /// card in `todo` assigned to the Squad.
    pub work_item_provisioner: Option<Arc<dyn crate::ports::SquadWorkItemProvisionPort>>,
}

/// D7-1 `route_only`: the Team MCP tools a Squad Leader keeps (E7-3 enforces
/// this at MCP dispatch; the preview reports it).
pub const SQUAD_ROUTE_ONLY_LEADER_TOOLS: &[&str] = aionui_api_types::SQUAD_ROUTE_ONLY_LEADER_TOOLS;

pub fn squad_routes(state: SquadRouterState) -> Router {
    Router::new()
        .route("/api/squads", get(list_squads).post(create_squad))
        .route("/api/squads/blueprints", get(list_blueprints))
        .route("/api/squads/blueprints/{id}", get(get_blueprint))
        .route("/api/squads/blueprints/{id}/create", post(create_squad_from_blueprint))
        .route("/api/squads/blueprints/{id}/launch", post(launch_blueprint))
        .route(
            "/api/squads/{id}",
            get(get_squad).patch(update_squad).delete(delete_squad),
        )
        .route("/api/squads/{id}/preview", get(preview_squad))
        .route("/api/squads/{id}/instantiate", post(instantiate_squad))
        .with_state(state)
}

fn coded(
    status: StatusCode,
    code: &'static str,
    message: impl Into<String>,
    details: Option<serde_json::Value>,
) -> ApiError {
    let message = message.into();
    ApiError::coded(status, code, format!("{code}: {message}"), details)
}

fn bad(code: &'static str, message: impl Into<String>, details: Option<serde_json::Value>) -> ApiError {
    coded(StatusCode::BAD_REQUEST, code, message, details)
}

fn not_found(id: &str) -> ApiError {
    coded(
        StatusCode::NOT_FOUND,
        "squad_not_found",
        format!("squad template {id} not found"),
        Some(json!({ "id": id })),
    )
}

fn db_err(err: DbError) -> ApiError {
    match err {
        DbError::Conflict(msg) if msg.starts_with(SQUAD_STALE_CONFLICT_PREFIX) => {
            coded(StatusCode::CONFLICT, "squad_stale", msg, None)
        }
        DbError::Conflict(msg) if msg.starts_with(SQUAD_NAME_CONFLICT_PREFIX) => {
            coded(StatusCode::CONFLICT, "squad_name_conflict", msg, None)
        }
        DbError::NotFound(msg) => coded(StatusCode::NOT_FOUND, "squad_not_found", msg, None),
        other => coded(
            StatusCode::INTERNAL_SERVER_ERROR,
            "squad_store_failed",
            other.to_string(),
            None,
        ),
    }
}

fn catalog_err(err: crate::error::TeamError) -> ApiError {
    coded(
        StatusCode::SERVICE_UNAVAILABLE,
        "squad_assistant_catalog_unavailable",
        err.to_string(),
        None,
    )
}

/// Validated, normalized template content.
struct Validated {
    name: String,
    description: String,
    leader_assistant_id: String,
    leader_mode: SquadLeaderMode,
    members: Vec<SquadMember>,
    visibility: SquadVisibility,
}

fn validate_shape(input: SquadTemplateInput) -> Result<Validated, ApiError> {
    let name = input.name.trim().to_string();
    if name.is_empty() || name.chars().count() > SQUAD_NAME_MAX_CHARS {
        return Err(bad(
            "squad_invalid_name",
            "name must be 1..=100 characters",
            Some(json!({ "max": SQUAD_NAME_MAX_CHARS })),
        ));
    }
    if input.description.chars().count() > SQUAD_DESCRIPTION_MAX_CHARS {
        return Err(bad(
            "squad_invalid_description",
            "description too long",
            Some(json!({ "max": SQUAD_DESCRIPTION_MAX_CHARS })),
        ));
    }
    if input.visibility == SquadVisibility::Team {
        return Err(coded(
            StatusCode::FORBIDDEN,
            "squad_team_visibility_unavailable",
            "team visibility needs E12 team roles",
            None,
        ));
    }
    let leader_assistant_id = input.leader_assistant_id.trim().to_string();
    if leader_assistant_id.is_empty() {
        return Err(bad("squad_leader_required", "leader_assistant_id is required", None));
    }
    if input.members.is_empty() {
        return Err(bad("squad_no_members", "a squad needs at least one member", None));
    }
    if input.members.len() + 1 > SQUAD_MAX_PARTICIPANTS {
        return Err(bad(
            "squad_too_many_members",
            format!("at most {SQUAD_MAX_PARTICIPANTS} participants including the leader"),
            Some(json!({ "limit": SQUAD_MAX_PARTICIPANTS, "members_limit": SQUAD_MAX_PARTICIPANTS - 1 })),
        ));
    }
    let mut seen: HashSet<String> = HashSet::from([leader_assistant_id.clone()]);
    let mut members = Vec::with_capacity(input.members.len());
    for (index, m) in input.members.into_iter().enumerate() {
        let assistant_id = m.assistant_id.trim().to_string();
        if !seen.insert(assistant_id.clone()) {
            return Err(bad(
                "squad_member_duplicate",
                format!("assistant {assistant_id} appears more than once (the leader cannot also be a member)"),
                Some(json!({ "assistant_id": assistant_id, "index": index })),
            ));
        }
        let role_title = m.role_title.trim().to_string();
        let invalid = |field: &str| {
            bad(
                "squad_invalid_member",
                format!("member {index}: invalid {field}"),
                Some(json!({ "index": index, "field": field })),
            )
        };
        if assistant_id.is_empty() {
            return Err(invalid("assistant_id"));
        }
        if role_title.is_empty() || role_title.chars().count() > SQUAD_ROLE_TITLE_MAX_CHARS {
            return Err(invalid("role_title"));
        }
        if m.role_description.chars().count() > SQUAD_ROLE_DESCRIPTION_MAX_CHARS {
            return Err(invalid("role_description"));
        }
        if m.max_parallel == 0 || m.max_parallel > SQUAD_MAX_PARALLEL_LIMIT {
            return Err(invalid("max_parallel"));
        }
        members.push(SquadMember {
            assistant_id,
            role_title,
            role_description: m.role_description,
            max_parallel: m.max_parallel,
        });
    }
    Ok(Validated {
        name,
        description: input.description,
        leader_assistant_id,
        leader_mode: input.leader_mode,
        members,
        visibility: input.visibility,
    })
}

async fn catalog_map(
    catalog: &dyn TeamAssistantCatalogPort,
    user_id: &str,
) -> Result<HashMap<String, TeamAssistantCatalogEntry>, ApiError> {
    Ok(catalog
        .list_team_selectable_assistants(user_id)
        .await
        .map_err(catalog_err)?
        .into_iter()
        .map(|entry| (entry.assistant_id.clone(), entry))
        .collect())
}

fn ensure_eligible(v: &Validated, catalog: &HashMap<String, TeamAssistantCatalogEntry>) -> Result<(), ApiError> {
    let ids = std::iter::once(v.leader_assistant_id.as_str()).chain(v.members.iter().map(|m| m.assistant_id.as_str()));
    for id in ids {
        if !catalog.contains_key(id) {
            return Err(bad(
                "squad_assistant_not_eligible",
                format!("assistant {id} is missing, disabled or not team-selectable"),
                Some(json!({ "assistant_id": id })),
            ));
        }
    }
    Ok(())
}

fn brief(id: &str, catalog: &HashMap<String, TeamAssistantCatalogEntry>) -> AssistantBrief {
    match catalog.get(id) {
        Some(entry) => AssistantBrief {
            id: id.to_string(),
            name: entry.name.clone(),
            enabled: true,
            missing: false,
        },
        None => AssistantBrief {
            id: id.to_string(),
            name: id.to_string(),
            enabled: false,
            missing: true,
        },
    }
}

fn to_api(row: SquadTemplateRow, catalog: &HashMap<String, TeamAssistantCatalogEntry>) -> SquadTemplate {
    let members: Vec<SquadMember> = serde_json::from_str(&row.members).unwrap_or_default();
    let member_assistants = members.iter().map(|m| brief(&m.assistant_id, catalog)).collect();
    SquadTemplate {
        leader: Some(brief(&row.leader_assistant_id, catalog)),
        member_assistants,
        id: row.id,
        name: row.name,
        description: row.description,
        leader_mode: SquadLeaderMode::parse(&row.leader_mode).unwrap_or_default(),
        leader_assistant_id: row.leader_assistant_id,
        members,
        visibility: if row.visibility == "team" {
            SquadVisibility::Team
        } else {
            SquadVisibility::Private
        },
        team_id: row.team_id,
        created_at: row.created_at,
        updated_at: row.updated_at,
        deleted_at: row.deleted_at,
    }
}

fn row_to_input(row: &SquadTemplateRow) -> SquadTemplateInput {
    SquadTemplateInput {
        name: row.name.clone(),
        description: row.description.clone(),
        leader_assistant_id: row.leader_assistant_id.clone(),
        leader_mode: SquadLeaderMode::parse(&row.leader_mode).unwrap_or_default(),
        members: serde_json::from_str(&row.members).unwrap_or_default(),
        visibility: if row.visibility == "team" {
            SquadVisibility::Team
        } else {
            SquadVisibility::Private
        },
    }
}

fn json_body<T>(body: Result<Json<T>, JsonRejection>) -> Result<T, ApiError> {
    body.map(|Json(v)| v)
        .map_err(|e| bad("squad_invalid_body", e.body_text(), None))
}

async fn list_squads(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<ListSquadsQuery>,
) -> Result<Json<ApiResponse<Vec<SquadTemplate>>>, ApiError> {
    let include_deleted = matches!(query.include_deleted.as_deref(), Some("1" | "true"));
    let rows = state.repo.list(&user.id, include_deleted).await.map_err(db_err)?;
    let catalog = catalog_map(state.catalog.as_ref(), &user.id).await?;
    Ok(Json(ApiResponse::ok(
        rows.into_iter().map(|r| to_api(r, &catalog)).collect(),
    )))
}

async fn get_squad(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<SquadTemplate>>, ApiError> {
    let row = state
        .repo
        .get(&user.id, &id, false)
        .await
        .map_err(db_err)?
        .ok_or_else(|| not_found(&id))?;
    let catalog = catalog_map(state.catalog.as_ref(), &user.id).await?;
    Ok(Json(ApiResponse::ok(to_api(row, &catalog))))
}

async fn create_squad_row(
    state: &SquadRouterState,
    user_id: &str,
    input: SquadTemplateInput,
    catalog: &HashMap<String, TeamAssistantCatalogEntry>,
) -> Result<SquadTemplateRow, ApiError> {
    let v = validate_shape(input)?;
    ensure_eligible(&v, catalog)?;
    let members = serde_json::to_string(&v.members).map_err(|e| bad("squad_invalid_member", e.to_string(), None))?;
    let id = generate_id();
    state
        .repo
        .create(CreateSquadTemplateParams {
            id: &id,
            user_id,
            name: &v.name,
            description: &v.description,
            leader_assistant_id: &v.leader_assistant_id,
            leader_mode: v.leader_mode.as_str(),
            members: &members,
            visibility: v.visibility.as_str(),
            now: now_ms(),
        })
        .await
        .map_err(db_err)
}

async fn create_squad(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    body: Result<Json<SquadTemplateInput>, JsonRejection>,
) -> Result<Json<ApiResponse<SquadTemplate>>, ApiError> {
    let input = json_body(body)?;
    let catalog = catalog_map(state.catalog.as_ref(), &user.id).await?;
    let row = create_squad_row(&state, &user.id, input, &catalog).await?;
    Ok(Json(ApiResponse::ok(to_api(row, &catalog))))
}

async fn update_squad(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<Json<SquadTemplatePatch>, JsonRejection>,
) -> Result<Json<ApiResponse<SquadTemplate>>, ApiError> {
    let patch = json_body(body)?;
    let current = state
        .repo
        .get(&user.id, &id, false)
        .await
        .map_err(db_err)?
        .ok_or_else(|| not_found(&id))?;
    if current.updated_at != patch.expected_updated_at {
        return Err(coded(
            StatusCode::CONFLICT,
            "squad_stale",
            "template changed since it was read",
            Some(json!({ "current_updated_at": current.updated_at })),
        ));
    }
    let mut input = row_to_input(&current);
    if let Some(name) = patch.name {
        input.name = name;
    }
    if let Some(description) = patch.description {
        input.description = description;
    }
    if let Some(leader) = patch.leader_assistant_id {
        input.leader_assistant_id = leader;
    }
    if let Some(mode) = patch.leader_mode {
        input.leader_mode = mode;
    }
    if let Some(members) = patch.members {
        input.members = members;
    }
    if let Some(visibility) = patch.visibility {
        input.visibility = visibility;
    }
    let v = validate_shape(input)?;
    let catalog = catalog_map(state.catalog.as_ref(), &user.id).await?;
    ensure_eligible(&v, &catalog)?;
    let members = serde_json::to_string(&v.members).map_err(|e| bad("squad_invalid_member", e.to_string(), None))?;
    let row = state
        .repo
        .update(UpdateSquadTemplateParams {
            user_id: &user.id,
            id: &id,
            expected_updated_at: patch.expected_updated_at,
            name: &v.name,
            description: &v.description,
            leader_assistant_id: &v.leader_assistant_id,
            leader_mode: v.leader_mode.as_str(),
            members: &members,
            visibility: v.visibility.as_str(),
            now: now_ms(),
        })
        .await
        .map_err(db_err)?;
    Ok(Json(ApiResponse::ok(to_api(row, &catalog))))
}

async fn delete_squad(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<DeleteSquadResponse>>, ApiError> {
    if state.repo.get(&user.id, &id, false).await.map_err(db_err)?.is_none() {
        return Err(not_found(&id));
    }
    let team_ids = state.repo.instance_team_ids(&id).await.map_err(db_err)?;
    if !team_ids.is_empty() {
        return Err(coded(
            StatusCode::CONFLICT,
            "squad_in_use",
            "remove the teams instantiated from this squad first",
            Some(json!({ "team_ids": team_ids })),
        ));
    }
    let deleted_at = state
        .repo
        .soft_delete(&user.id, &id, now_ms())
        .await
        .map_err(db_err)?
        .ok_or_else(|| not_found(&id))?;
    Ok(Json(ApiResponse::ok(DeleteSquadResponse { id, deleted_at })))
}

// ---------------------------------------------------------------------------
// M8 E7-2: preview + instantiate
// ---------------------------------------------------------------------------

fn leader_tool_profile(mode: SquadLeaderMode) -> SquadToolProfile {
    if mode == SquadLeaderMode::RouteOnly {
        SquadToolProfile::RouteOnlyLeader
    } else {
        SquadToolProfile::Member
    }
}

fn enforcement_for(backend: Option<&str>, profile: SquadToolProfile) -> NativeToolEnforcement {
    backend
        .map(|b| squad_native_tool_enforcement(b, profile))
        .unwrap_or(NativeToolEnforcement::Unenforceable)
}

fn build_preview(row: &SquadTemplateRow, catalog: &HashMap<String, TeamAssistantCatalogEntry>) -> SquadPreview {
    let leader_mode = SquadLeaderMode::parse(&row.leader_mode).unwrap_or_default();
    let members: Vec<SquadMember> = serde_json::from_str(&row.members).unwrap_or_default();
    let mut used = HashSet::new();
    let mut unique = |base: &str| {
        let base = if base.trim().is_empty() { "Agent" } else { base.trim() };
        let mut name = base.to_owned();
        let mut n = 2;
        while !used.insert(name.to_lowercase()) {
            name = format!("{base} {n}");
            n += 1;
        }
        name
    };
    let mut participants = Vec::with_capacity(members.len() + 1);
    let mut blocking = Vec::new();
    let leader_brief = brief(&row.leader_assistant_id, catalog);
    let leader_entry = catalog.get(&row.leader_assistant_id);
    participants.push(SquadPreviewParticipant {
        assistant_id: row.leader_assistant_id.clone(),
        agent_name: unique(&leader_brief.name),
        role: "lead".into(),
        role_title: "Leader".into(),
        role_description: String::new(),
        max_parallel: 1,
        backend: leader_entry.map(|e| e.backend.clone()),
        eligible: leader_entry.is_some(),
        subagent_spawn: SQUAD_SUBAGENT_SPAWN_FORBIDDEN.into(),
        team_tools: (leader_mode == SquadLeaderMode::RouteOnly)
            .then(|| SQUAD_ROUTE_ONLY_LEADER_TOOLS.iter().map(|t| (*t).to_owned()).collect()),
        tool_profile: leader_tool_profile(leader_mode),
        native_tool_enforcement: enforcement_for(
            leader_entry.map(|e| e.backend.as_str()),
            leader_tool_profile(leader_mode),
        ),
        assistant: leader_brief,
    });
    for m in &members {
        let entry = catalog.get(&m.assistant_id);
        participants.push(SquadPreviewParticipant {
            assistant_id: m.assistant_id.clone(),
            agent_name: unique(&m.role_title),
            role: "teammate".into(),
            role_title: m.role_title.clone(),
            role_description: m.role_description.clone(),
            max_parallel: m.max_parallel,
            backend: entry.map(|e| e.backend.clone()),
            eligible: entry.is_some(),
            subagent_spawn: SQUAD_SUBAGENT_SPAWN_FORBIDDEN.into(),
            team_tools: None,
            tool_profile: SquadToolProfile::Member,
            native_tool_enforcement: enforcement_for(entry.map(|e| e.backend.as_str()), SquadToolProfile::Member),
            assistant: brief(&m.assistant_id, catalog),
        });
    }
    for p in &participants {
        if !p.eligible {
            blocking.push(SquadPreviewBlocker {
                code: "squad_assistant_not_eligible".into(),
                assistant_id: Some(p.assistant_id.clone()),
            });
        }
    }
    // M8 E7-4: a route_only Leader must sit on a backend whose native
    // sub-agent / write / exec tools WorkMate can actually remove.
    if leader_mode == SquadLeaderMode::RouteOnly
        && let Some(leader) = participants.first()
        && leader.eligible
        && leader.native_tool_enforcement == NativeToolEnforcement::Unenforceable
    {
        blocking.push(SquadPreviewBlocker {
            code: SQUAD_LEADER_BACKEND_UNENFORCEABLE.into(),
            assistant_id: Some(leader.assistant_id.clone()),
        });
    }
    if row.visibility == "team" {
        blocking.push(SquadPreviewBlocker {
            code: "squad_team_visibility_unavailable".into(),
            assistant_id: None,
        });
    }
    SquadPreview {
        squad_template_id: row.id.clone(),
        name: row.name.clone(),
        leader_mode,
        can_instantiate: blocking.is_empty(),
        participants,
        blocking,
    }
}

async fn load_live(state: &SquadRouterState, user_id: &str, id: &str) -> Result<SquadTemplateRow, ApiError> {
    state
        .repo
        .get(user_id, id, false)
        .await
        .map_err(db_err)?
        .ok_or_else(|| not_found(id))
}

async fn preview_squad(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<SquadPreview>>, ApiError> {
    let row = load_live(&state, &user.id, &id).await?;
    let catalog = catalog_map(state.catalog.as_ref(), &user.id).await?;
    Ok(Json(ApiResponse::ok(build_preview(&row, &catalog))))
}

fn validate_seed_tasks(tasks: &[SquadSeedTaskInput]) -> Result<(), ApiError> {
    if tasks.len() > SQUAD_SEED_TASKS_MAX {
        return Err(bad(
            "squad_invalid_seed_task",
            format!("at most {SQUAD_SEED_TASKS_MAX} initial tasks are allowed"),
            Some(json!({ "limit": SQUAD_SEED_TASKS_MAX })),
        ));
    }
    for (idx, task) in tasks.iter().enumerate() {
        let subject = task.subject.trim();
        if subject.is_empty() || subject.chars().count() > SQUAD_SEED_TASK_SUBJECT_MAX_CHARS {
            return Err(bad(
                "squad_invalid_seed_task",
                format!("initial_tasks[{idx}]: subject must be 1..={SQUAD_SEED_TASK_SUBJECT_MAX_CHARS} characters"),
                Some(json!({ "index": idx, "field": "subject" })),
            ));
        }
        if let Some(desc) = &task.description
            && desc.chars().count() > SQUAD_SEED_TASK_DESCRIPTION_MAX_CHARS
        {
            return Err(bad(
                "squad_invalid_seed_task",
                format!("initial_tasks[{idx}]: description exceeds {SQUAD_SEED_TASK_DESCRIPTION_MAX_CHARS} characters"),
                Some(json!({ "index": idx, "field": "description" })),
            ));
        }
        for &dep in &task.depends_on {
            if dep >= idx {
                return Err(bad(
                    "squad_invalid_seed_task",
                    format!("initial_tasks[{idx}]: depends_on index {dep} must reference an earlier task"),
                    Some(json!({ "index": idx, "field": "depends_on", "depends_on": dep })),
                ));
            }
        }
    }
    Ok(())
}

fn check_preview_blockers(preview: &SquadPreview) -> Result<(), ApiError> {
    if let Some(first) = preview.blocking.first() {
        let status = if first.code == "squad_team_visibility_unavailable" {
            StatusCode::FORBIDDEN
        } else {
            StatusCode::BAD_REQUEST
        };
        return Err(coded(
            status,
            match first.code.as_str() {
                "squad_team_visibility_unavailable" => "squad_team_visibility_unavailable",
                SQUAD_LEADER_BACKEND_UNENFORCEABLE => SQUAD_LEADER_BACKEND_UNENFORCEABLE,
                _ => "squad_assistant_not_eligible",
            },
            "squad cannot be instantiated",
            Some(json!({ "assistant_id": first.assistant_id, "blocking": preview.blocking })),
        ));
    }
    Ok(())
}

async fn instantiate_squad_row(
    state: &SquadRouterState,
    user_id: &str,
    row: SquadTemplateRow,
    input: SquadInstantiateInput,
    catalog: &HashMap<String, TeamAssistantCatalogEntry>,
) -> Result<SquadInstantiateResponse, ApiError> {
    let preview = build_preview(&row, catalog);
    check_preview_blockers(&preview)?;
    validate_seed_tasks(&input.initial_tasks)?;
    let work_item_id = input
        .work_item_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    if let Some(work_item_id) = &work_item_id {
        check_work_item(state, user_id, &row.id, work_item_id).await?;
    }
    let Some(teams) = state.teams.clone() else {
        return Err(coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "squad_instantiate_unavailable",
            "team service is not available",
            None,
        ));
    };
    let name = input
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .unwrap_or(&row.name)
        .to_owned();
    // Same backend/model resolution as Leader `team_spawn_agent`: assistant's
    // fixed model, else the backend default.
    let mut agents = Vec::with_capacity(preview.participants.len());
    for p in &preview.participants {
        let fallback_backend = p.backend.clone().unwrap_or_default();
        let (backend, model) = teams
            .resolve_spawn_backend_and_model(user_id, Some(&p.assistant_id), None, &fallback_backend, "")
            .await
            .map_err(ApiError::from)?;
        if p.role == "lead"
            && p.tool_profile == SquadToolProfile::RouteOnlyLeader
            && squad_native_tool_enforcement(&backend, p.tool_profile) == NativeToolEnforcement::Unenforceable
        {
            return Err(coded(
                StatusCode::BAD_REQUEST,
                SQUAD_LEADER_BACKEND_UNENFORCEABLE,
                "route_only Leader backend cannot remove native sub-agent/write/exec tools",
                Some(json!({ "assistant_id": p.assistant_id, "backend": backend })),
            ));
        }
        agents.push(TeamAgentInput {
            name: p.agent_name.clone(),
            role: p.role.clone(),
            backend: Some(backend),
            model,
            assistant_id: Some(p.assistant_id.clone()),
            conversation_id: None,
        });
    }
    // M8 Q12: every instance of one work item shares one managed worktree
    // (created on the first start, reused afterwards, never removed here).
    // It is resolved after all validation so a refused start creates nothing.
    let worktree = match (&work_item_id, &state.work_item_worktrees) {
        (Some(work_item_id), Some(port)) => {
            ensure_work_item_worktree(port.as_ref(), user_id, work_item_id, &input).await?
        }
        _ => None,
    };
    let workspace = match &worktree {
        Some(wt) => Some(wt.path.clone()),
        None => input.workspace,
    };
    let req = aionui_api_types::CreateTeamRequest {
        name,
        agents,
        workspace,
    };
    let team = teams.create_team(user_id, req).await.map_err(|e| {
        let api: ApiError = e.into();
        api
    })?;
    // Stamp provenance immediately: from here on the runtime roster guard
    // (`TeamSessionService::ensure_not_squad`) refuses spawn/add for this team.
    if let Err(err) = state.repo.bind_team_instance(user_id, &team.id, &row.id).await {
        tracing::error!(team_id = %team.id, squad = %row.id, error = %err, "failed to bind squad instance");
        return Err(coded(
            StatusCode::INTERNAL_SERVER_ERROR,
            "squad_store_failed",
            "team created but squad binding failed",
            Some(json!({ "team_id": team.id })),
        ));
    }
    if let Some(work_item_id) = &work_item_id
        && let Err(err) = state.repo.bind_team_work_item(user_id, &team.id, work_item_id).await
    {
        tracing::error!(team_id = %team.id, work_item_id = %work_item_id, error = %err, "failed to link squad instance to work item");
        return Err(coded(
            StatusCode::INTERNAL_SERVER_ERROR,
            "squad_store_failed",
            "team created but work item link failed",
            Some(json!({ "team_id": team.id })),
        ));
    }
    // M8 E7-4: persist each participant's native tool profile before any
    // session launches (sessions start lazily on first message).
    teams
        .stamp_squad_tool_profiles(&team, leader_tool_profile(preview.leader_mode))
        .await;
    let seeded_tasks = if input.initial_tasks.is_empty() {
        Vec::new()
    } else {
        teams
            .seed_workflow_tasks(user_id, &team, &input.initial_tasks)
            .await
            .map_err(ApiError::from)?
    };
    Ok(SquadInstantiateResponse {
        squad_template_id: row.id,
        work_item_id,
        team,
        worktree,
        seeded_tasks,
    })
}

async fn instantiate_squad(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Option<Json<SquadInstantiateInput>>,
) -> Result<(StatusCode, Json<ApiResponse<SquadInstantiateResponse>>), ApiError> {
    let input = body.map(|Json(v)| v).unwrap_or_default();
    let row = load_live(&state, &user.id, &id).await?;
    let catalog = catalog_map(state.catalog.as_ref(), &user.id).await?;
    let response = instantiate_squad_row(&state, &user.id, row, input, &catalog).await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(response))))
}

// ---------------------------------------------------------------------------
// Enterprise Squad workflow blueprints
// ---------------------------------------------------------------------------

fn blueprint_not_found(id: &str) -> ApiError {
    coded(
        StatusCode::NOT_FOUND,
        "squad_blueprint_not_found",
        format!("squad workflow blueprint {id} not found"),
        Some(json!({ "id": id })),
    )
}

async fn catalog_entries(
    catalog: &dyn TeamAssistantCatalogPort,
    user_id: &str,
) -> Result<Vec<TeamAssistantCatalogEntry>, ApiError> {
    catalog
        .list_team_selectable_assistants(user_id)
        .await
        .map_err(catalog_err)
}

fn entries_to_map(entries: &[TeamAssistantCatalogEntry]) -> HashMap<String, TeamAssistantCatalogEntry> {
    entries
        .iter()
        .cloned()
        .map(|entry| (entry.assistant_id.clone(), entry))
        .collect()
}

fn default_launch_title(blueprint_name: &str, objective: &str) -> String {
    let first_line = objective.lines().next().unwrap_or(objective).trim();
    if first_line.is_empty() {
        return blueprint_name.to_owned();
    }
    let combined = format!("{blueprint_name}: {first_line}");
    if combined.chars().count() <= 120 {
        combined
    } else {
        let truncated: String = combined.chars().take(117).collect();
        format!("{truncated}...")
    }
}

async fn list_blueprints(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<Vec<SquadBlueprint>>>, ApiError> {
    let entries = catalog_entries(state.catalog.as_ref(), &user.id).await?;
    let blueprints = crate::squad_blueprints::builtin_blueprints()
        .iter()
        .map(|def| crate::squad_blueprints::resolve_blueprint(def, &entries))
        .collect();
    Ok(Json(ApiResponse::ok(blueprints)))
}

async fn get_blueprint(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<SquadBlueprint>>, ApiError> {
    let def = crate::squad_blueprints::find_blueprint(&id).ok_or_else(|| blueprint_not_found(&id))?;
    let entries = catalog_entries(state.catalog.as_ref(), &user.id).await?;
    Ok(Json(ApiResponse::ok(crate::squad_blueprints::resolve_blueprint(
        def, &entries,
    ))))
}

async fn create_squad_from_blueprint(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Option<Json<SquadBlueprintCreateInput>>,
) -> Result<(StatusCode, Json<ApiResponse<SquadTemplate>>), ApiError> {
    let def = crate::squad_blueprints::find_blueprint(&id).ok_or_else(|| blueprint_not_found(&id))?;
    let input = body.map(|Json(v)| v).unwrap_or_default();
    let entries = catalog_entries(state.catalog.as_ref(), &user.id).await?;
    let template_input = crate::squad_blueprints::build_template_input(
        def,
        &entries,
        crate::squad_blueprints::BlueprintCreateOverrides {
            name: input.name,
            description: input.description,
            leader_assistant_id: input.leader_assistant_id,
            leader_mode: input.leader_mode,
            member_assignments: input.member_assignments,
            visibility: input.visibility,
        },
    )?;
    let catalog = entries_to_map(&entries);
    let row = create_squad_row(&state, &user.id, template_input, &catalog).await?;
    Ok((StatusCode::CREATED, Json(ApiResponse::ok(to_api(row, &catalog)))))
}

async fn launch_blueprint(
    State(state): State<SquadRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: Result<Json<SquadBlueprintLaunchInput>, JsonRejection>,
) -> Result<(StatusCode, Json<ApiResponse<SquadBlueprintLaunchResponse>>), ApiError> {
    let def = crate::squad_blueprints::find_blueprint(&id).ok_or_else(|| blueprint_not_found(&id))?;
    let input = json_body(body)?;
    let objective = input.objective.trim().to_owned();
    if objective.is_empty() || objective.chars().count() > SQUAD_BLUEPRINT_OBJECTIVE_MAX_CHARS {
        return Err(bad(
            "squad_blueprint_invalid_objective",
            format!("objective must be 1..={SQUAD_BLUEPRINT_OBJECTIVE_MAX_CHARS} characters"),
            Some(json!({ "max": SQUAD_BLUEPRINT_OBJECTIVE_MAX_CHARS })),
        ));
    }

    let entries = catalog_entries(state.catalog.as_ref(), &user.id).await?;
    let catalog = entries_to_map(&entries);

    let initial_tasks = if input.seed_starter_tasks.unwrap_or(true) {
        crate::squad_blueprints::build_launch_tasks(def, &objective)
    } else {
        Vec::new()
    };
    validate_seed_tasks(&initial_tasks)?;

    if state.teams.is_none() {
        return Err(coded(
            StatusCode::SERVICE_UNAVAILABLE,
            "squad_instantiate_unavailable",
            "team service is not available",
            None,
        ));
    }

    let existing_id = input
        .squad_template_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let row = if let Some(template_id) = existing_id {
        load_live(&state, &user.id, &template_id).await?
    } else {
        let has_explicit_name = input.squad_name.as_deref().is_some_and(|n| !n.trim().is_empty());
        let has_roster_overrides =
            input.leader_assistant_id.is_some() || input.leader_mode.is_some() || !input.member_assignments.is_empty();
        // When launching with default settings, reuse an existing live template
        // of the blueprint's default name so repeated launches don't fail with
        // squad_name_conflict.
        let reusable = if !has_explicit_name && !has_roster_overrides {
            state
                .repo
                .list(&user.id, false)
                .await
                .map_err(db_err)?
                .into_iter()
                .find(|r| r.name.eq_ignore_ascii_case(def.name))
        } else {
            None
        };
        if let Some(existing) = reusable {
            existing
        } else {
            let template_input = crate::squad_blueprints::build_template_input(
                def,
                &entries,
                crate::squad_blueprints::BlueprintCreateOverrides {
                    name: input.squad_name.clone(),
                    description: None,
                    leader_assistant_id: input.leader_assistant_id.clone(),
                    leader_mode: input.leader_mode,
                    member_assignments: input.member_assignments.clone(),
                    visibility: SquadVisibility::Private,
                },
            )?;
            create_squad_row(&state, &user.id, template_input, &catalog).await?
        }
    };

    // Pre-validate preview blockers before provisioning any board work item.
    let preview = build_preview(&row, &catalog);
    check_preview_blockers(&preview)?;

    let launch_title = input
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default_launch_title(def.name, &objective));

    let work_item_id = match (input.create_work_item, &state.work_item_provisioner) {
        (Some(false), _) => None,
        (_, Some(provisioner)) => {
            let leader_backend = preview
                .participants
                .first()
                .and_then(|p| p.backend.clone())
                .filter(|b| !b.trim().is_empty())
                .unwrap_or_else(|| "claude".to_owned());
            let created_id = provisioner
                .create_and_assign_to_squad(
                    &user.id,
                    crate::ports::SquadWorkItemProvisionRequest {
                        title: launch_title.clone(),
                        objective: objective.clone(),
                        squad_template_id: row.id.clone(),
                        leader_backend,
                        project_id: input.project_id.clone(),
                        repo_path: input.repo_path.clone(),
                    },
                )
                .await
                .map_err(|err| {
                    coded(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "squad_work_item_provision_failed",
                        format!("failed to create task-board work item: {err}"),
                        None,
                    )
                })?;
            Some(created_id)
        }
        (Some(true), None) => {
            return Err(coded(
                StatusCode::SERVICE_UNAVAILABLE,
                "squad_work_item_provision_unavailable",
                "task-board work item provisioner is not available",
                None,
            ));
        }
        (None, None) => None,
    };

    let squad_template = to_api(row.clone(), &catalog);
    let instantiated = instantiate_squad_row(
        &state,
        &user.id,
        row,
        SquadInstantiateInput {
            name: Some(launch_title),
            workspace: input.workspace,
            work_item_id,
            repo_path: input.repo_path,
            initial_tasks,
        },
        &catalog,
    )
    .await?;

    Ok((
        StatusCode::CREATED,
        Json(ApiResponse::ok(SquadBlueprintLaunchResponse {
            blueprint_id: def.id.to_owned(),
            squad_template,
            work_item_id: instantiated.work_item_id,
            team: instantiated.team,
            worktree: instantiated.worktree,
            seeded_tasks: instantiated.seeded_tasks,
        })),
    ))
}

async fn ensure_work_item_worktree(
    port: &dyn crate::ports::SquadWorkItemWorktreePort,
    user_id: &str,
    work_item_id: &str,
    input: &SquadInstantiateInput,
) -> Result<Option<aionui_api_types::SquadWorkItemWorktree>, ApiError> {
    let trimmed = |v: &Option<String>| v.as_deref().map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
    let repo_path = trimmed(&input.repo_path);
    let workspace = trimmed(&input.workspace);
    match port
        .ensure(user_id, work_item_id, repo_path.as_deref(), workspace.as_deref())
        .await
    {
        Ok(found) => Ok(found),
        Err(crate::ports::SquadWorktreeError::InvalidSource(message)) => Err(coded(
            StatusCode::BAD_REQUEST,
            "squad_worktree_source_invalid",
            "work item worktree source is not usable",
            Some(json!({ "work_item_id": work_item_id, "reason": message })),
        )),
        Err(crate::ports::SquadWorktreeError::Failed(message)) => {
            tracing::error!(work_item_id, error = %message, "work item shared worktree failed");
            Err(coded(
                StatusCode::INTERNAL_SERVER_ERROR,
                "squad_worktree_failed",
                "work item shared worktree could not be prepared",
                Some(json!({ "work_item_id": work_item_id, "reason": message })),
            ))
        }
    }
}

/// M8 E7-6: a Squad starts for a work item only when the item is assigned to
/// this template and has left `backlog` (E7 §2.4 "Backlog 不触发").
async fn check_work_item(
    state: &SquadRouterState,
    user_id: &str,
    template_id: &str,
    work_item_id: &str,
) -> Result<(), ApiError> {
    let item = state
        .repo
        .work_item_assignment(user_id, work_item_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            coded(
                StatusCode::NOT_FOUND,
                "squad_work_item_not_found",
                "work item not found",
                Some(json!({ "work_item_id": work_item_id })),
            )
        })?;
    if item.assignee_kind.as_deref() != Some("squad") || item.assignee_id.as_deref() != Some(template_id) {
        return Err(coded(
            StatusCode::CONFLICT,
            "squad_work_item_not_assigned",
            "work item is not assigned to this squad",
            Some(json!({
                "work_item_id": work_item_id,
                "assignee_kind": item.assignee_kind,
                "assignee_id": item.assignee_id,
            })),
        ));
    }
    if item.board_status == "backlog" {
        return Err(coded(
            StatusCode::CONFLICT,
            "squad_backlog_not_started",
            "work item is still in backlog; the squad does not start",
            Some(json!({ "work_item_id": work_item_id, "board_status": item.board_status })),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::TeamError;

    struct Catalog(Vec<&'static str>);

    #[async_trait::async_trait]
    impl TeamAssistantCatalogPort for Catalog {
        async fn list_team_selectable_assistants(
            &self,
            _user_id: &str,
        ) -> Result<Vec<TeamAssistantCatalogEntry>, TeamError> {
            Ok(self
                .0
                .iter()
                .map(|id| TeamAssistantCatalogEntry {
                    assistant_id: (*id).to_string(),
                    name: format!("name-{id}"),
                    // E7-4: id prefix picks the backend so tests can mix
                    // enforceable and unenforceable participants.
                    backend: if id.starts_with("gem") {
                        "gemini".into()
                    } else if id.starts_with("aion") {
                        "aionrs".into()
                    } else {
                        "claude".into()
                    },
                    description: String::new(),
                    skills: vec![],
                })
                .collect())
        }
    }

    async fn app(ids: Vec<&'static str>) -> (Router, aionui_db::Database) {
        let db = aionui_db::init_database_memory().await.unwrap();
        let state = SquadRouterState {
            repo: Arc::new(aionui_db::SqliteSquadTemplateRepository::new(db.pool().clone())),
            catalog: Arc::new(Catalog(ids)),
            teams: None,
            work_item_worktrees: None,
            work_item_provisioner: None,
        };
        (squad_routes(state).layer(Extension(CurrentUser::local_default())), db)
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<serde_json::Value>,
    ) -> (StatusCode, serde_json::Value) {
        // Real loopback server + reqwest: avoids a tower dev-dependency (and a
        // Cargo.lock change) just for `oneshot`.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = {
            let app = app.clone();
            tokio::spawn(async move { axum::serve(listener, app).await })
        };
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut req = reqwest::Client::new().request(method, format!("http://{addr}{uri}"));
        if let Some(b) = body {
            req = req.header("content-type", "application/json").body(b.to_string());
        }
        let resp = req.send().await.unwrap();
        let status = StatusCode::from_u16(resp.status().as_u16()).unwrap();
        let text = resp.text().await.unwrap();
        server.abort();
        (status, serde_json::from_str(&text).unwrap_or(serde_json::Value::Null))
    }

    fn member(id: &str) -> serde_json::Value {
        json!({ "assistant_id": id, "role_title": format!("role-{id}") })
    }

    fn code(v: &serde_json::Value) -> String {
        v["code"].as_str().unwrap_or_default().to_string()
    }

    #[tokio::test]
    async fn crud_round_trip_with_defaults_and_briefs() {
        let (app, _db) = app(vec!["lead", "fe", "be", "qa"]).await;
        let (s, v) = call(
            &app,
            "POST",
            "/api/squads",
            Some(json!({ "name": " web ", "leader_assistant_id": "lead", "members": [member("fe"), member("be"), member("qa")] })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let t = &v["data"];
        assert_eq!(t["name"], "web");
        assert_eq!(t["leader_mode"], "route_only", "D7-1 default");
        assert_eq!(t["visibility"], "private");
        assert_eq!(t["members"][0]["max_parallel"], 1);
        assert_eq!(t["leader"]["name"], "name-lead");
        assert_eq!(t["member_assistants"][2]["id"], "qa");
        let id = t["id"].as_str().unwrap().to_string();
        let updated_at = t["updated_at"].as_i64().unwrap();

        let (s, v) = call(&app, "GET", &format!("/api/squads/{id}"), None).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(v["data"]["id"], id.as_str());

        // Stale token → 409 squad_stale.
        let (s, v) = call(
            &app,
            "PATCH",
            &format!("/api/squads/{id}"),
            Some(json!({ "expected_updated_at": updated_at - 1, "leader_mode": "route_and_work" })),
        )
        .await;
        assert_eq!((s, code(&v).as_str()), (StatusCode::CONFLICT, "squad_stale"));
        let (s, v) = call(
            &app,
            "PATCH",
            &format!("/api/squads/{id}"),
            Some(json!({ "expected_updated_at": updated_at, "leader_mode": "route_and_work" })),
        )
        .await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert_eq!(v["data"]["leader_mode"], "route_and_work");
        assert_eq!(
            v["data"]["members"].as_array().unwrap().len(),
            3,
            "untouched fields kept"
        );

        let (s, v) = call(&app, "DELETE", &format!("/api/squads/{id}"), None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(v["data"]["deleted_at"].as_i64().is_some());
        let (s, v) = call(&app, "GET", &format!("/api/squads/{id}"), None).await;
        assert_eq!((s, code(&v).as_str()), (StatusCode::NOT_FOUND, "squad_not_found"));
        let (_, v) = call(&app, "GET", "/api/squads", None).await;
        assert!(v["data"].as_array().unwrap().is_empty());
        let (_, v) = call(&app, "GET", "/api/squads?include_deleted=1", None).await;
        assert_eq!(v["data"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn validation_codes() {
        let (app, _db) = app(vec!["lead", "a", "b", "c", "d", "e", "f"]).await;
        let post = |body: serde_json::Value| {
            let app = app.clone();
            async move { call(&app, "POST", "/api/squads", Some(body)).await }
        };
        let (s, v) = post(json!({ "name": "x", "leader_assistant_id": "lead",
            "members": [member("a"), member("b"), member("c"), member("d"), member("e"), member("f")] }))
        .await;
        assert_eq!(
            (s, code(&v).as_str()),
            (StatusCode::BAD_REQUEST, "squad_too_many_members")
        );
        assert_eq!(v["details"]["limit"], 6);

        let (_, v) = post(json!({ "name": "x", "leader_assistant_id": "lead", "members": [member("lead")] })).await;
        assert_eq!(code(&v), "squad_member_duplicate", "leader cannot also be a member");
        let (_, v) =
            post(json!({ "name": "x", "leader_assistant_id": "lead", "members": [member("a"), member("a")] })).await;
        assert_eq!(code(&v), "squad_member_duplicate");
        let (_, v) = post(json!({ "name": "x", "leader_assistant_id": "lead", "members": [member("ghost")] })).await;
        assert_eq!(code(&v), "squad_assistant_not_eligible");
        assert_eq!(v["details"]["assistant_id"], "ghost");
        let (_, v) = post(json!({ "name": "x", "leader_assistant_id": "lead", "members": [] })).await;
        assert_eq!(code(&v), "squad_no_members");
        let (_, v) = post(json!({ "name": "  ", "leader_assistant_id": "lead", "members": [member("a")] })).await;
        assert_eq!(code(&v), "squad_invalid_name");
        let (_, v) = post(json!({ "name": "x", "leader_assistant_id": "lead",
            "members": [{ "assistant_id": "a", "role_title": "r", "max_parallel": 9 }] }))
        .await;
        assert_eq!(code(&v), "squad_invalid_member");
        let (s, v) =
            post(json!({ "name": "x", "leader_assistant_id": "lead", "visibility": "team", "members": [member("a")] }))
                .await;
        assert_eq!(
            (s, code(&v).as_str()),
            (StatusCode::FORBIDDEN, "squad_team_visibility_unavailable")
        );

        let ok = json!({ "name": "dup", "leader_assistant_id": "lead", "members": [member("a")] });
        assert_eq!(post(ok.clone()).await.0, StatusCode::OK);
        let (s, v) = post(ok).await;
        assert_eq!((s, code(&v).as_str()), (StatusCode::CONFLICT, "squad_name_conflict"));
        // Every refusal's message also starts with its code.
        assert!(
            v["error"]
                .as_str()
                .unwrap_or_default()
                .starts_with("squad_name_conflict:")
                || v["message"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("squad_name_conflict:"),
            "{v}"
        );
    }

    #[tokio::test]
    async fn preview_lists_participants_with_enforced_restrictions() {
        let (app, _db) = app(vec!["lead", "a", "b"]).await;
        let (_, v) = call(
            &app,
            "POST",
            "/api/squads",
            Some(json!({
                "name": "p",
                "leader_assistant_id": "lead",
                "members": [member("a"), { "assistant_id": "b", "role_title": "role-a", "max_parallel": 2 }]
            })),
        )
        .await;
        let id = v["data"]["id"].as_str().unwrap().to_string();
        let (status, v) = call(&app, "GET", &format!("/api/squads/{id}/preview"), None).await;
        assert_eq!(status, StatusCode::OK, "{v}");
        let d = &v["data"];
        assert_eq!(d["can_instantiate"], true);
        let ps = d["participants"].as_array().unwrap();
        assert_eq!(ps.len(), 3);
        assert_eq!(ps[0]["role"], "lead");
        assert_eq!(ps[0]["agent_name"], "name-lead");
        assert_eq!(
            ps[0]["team_tools"].as_array().unwrap().len(),
            SQUAD_ROUTE_ONLY_LEADER_TOOLS.len()
        );
        assert_eq!(ps[1]["agent_name"], "role-a");
        assert_eq!(
            ps[2]["agent_name"], "role-a 2",
            "duplicate role titles get unique slot names"
        );
        assert_eq!(ps[2]["max_parallel"], 2);
        assert!(ps.iter().all(|p| p["subagent_spawn"] == "forbidden"));
        assert!(ps[1].get("team_tools").is_none());

        // Unit-test state has no Team service: instantiate answers a coded 503.
        let (status, v) = call(&app, "POST", &format!("/api/squads/{id}/instantiate"), Some(json!({}))).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{v}");
        assert_eq!(v["code"], "squad_instantiate_unavailable");
        let (status, v) = call(&app, "GET", "/api/squads/nope/preview", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(v["code"], "squad_not_found");
    }

    #[tokio::test]
    async fn route_only_leader_on_unenforceable_backend_is_blocked() {
        let (app, _db) = app(vec!["gem-lead", "aion-lead", "lead", "gem-a", "aion-a"]).await;
        let mk = |leader: &str| json!({ "name": format!("sq-{leader}"), "leader_assistant_id": leader, "members": [member("gem-a"), member("aion-a")] });
        // gemini leader: preview reports + blocks, instantiate answers 400.
        let (_, v) = call(&app, "POST", "/api/squads", Some(mk("gem-lead"))).await;
        let id = v["data"]["id"].as_str().unwrap().to_string();
        let (_, v) = call(&app, "GET", &format!("/api/squads/{id}/preview"), None).await;
        let d = &v["data"];
        assert_eq!(d["can_instantiate"], false, "{v}");
        assert_eq!(d["blocking"][0]["code"], SQUAD_LEADER_BACKEND_UNENFORCEABLE);
        assert_eq!(d["blocking"][0]["assistant_id"], "gem-lead");
        let ps = d["participants"].as_array().unwrap();
        assert_eq!(ps[0]["tool_profile"], "route_only_leader");
        assert_eq!(ps[0]["native_tool_enforcement"], "unenforceable");
        // Members on unenforceable backends are labelled, not blocked.
        assert_eq!(ps[1]["tool_profile"], "member");
        assert_eq!(ps[1]["native_tool_enforcement"], "unenforceable");
        assert_eq!(ps[2]["native_tool_enforcement"], "unenforceable", "aionrs member");
        let (status, v) = call(&app, "POST", &format!("/api/squads/{id}/instantiate"), Some(json!({}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["code"], SQUAD_LEADER_BACKEND_UNENFORCEABLE);

        // aionrs / claude leaders are enforceable.
        for leader in ["aion-lead", "lead"] {
            let (_, v) = call(&app, "POST", "/api/squads", Some(mk(leader))).await;
            let id = v["data"]["id"].as_str().unwrap().to_string();
            let (_, v) = call(&app, "GET", &format!("/api/squads/{id}/preview"), None).await;
            assert_eq!(v["data"]["can_instantiate"], true, "{leader}: {v}");
            assert_eq!(v["data"]["participants"][0]["native_tool_enforcement"], "enforced");
        }
    }

    /// M8 E7-6: work-item checks run before any Team is created.
    #[tokio::test]
    async fn instantiate_checks_work_item_assignment_and_backlog() {
        let (app, db) = app(vec!["lead", "a"]).await;
        let (_, v) = call(
            &app,
            "POST",
            "/api/squads",
            Some(json!({ "name": "w", "leader_assistant_id": "lead", "members": [member("a")] })),
        )
        .await;
        let id = v["data"]["id"].as_str().unwrap().to_string();
        let user = CurrentUser::local_default().id;
        sqlx::query(
            "INSERT OR IGNORE INTO users (id, username, password_hash, created_at, updated_at) VALUES (?, ?, 'x', 0, 0)",
        )
        .bind(&user)
        .bind(&user)
        .execute(db.pool())
        .await
        .unwrap();
        for (item, status, kind, assignee) in [
            ("w-backlog", "backlog", "squad", id.as_str()),
            ("w-other", "todo", "squad", "other-squad"),
            ("w-agent", "todo", "agent", id.as_str()),
            ("w-ok", "todo", "squad", id.as_str()),
        ] {
            sqlx::query(
                "INSERT INTO task_sessions (id, user_id, title, mode, status, agent_type, created_at, updated_at, \
                 board_status, assignee_kind, assignee_id) VALUES (?, ?, 't', 'agent', 'draft', 'claude', 1, 1, ?, ?, ?)",
            )
            .bind(item)
            .bind(&user)
            .bind(status)
            .bind(kind)
            .bind(assignee)
            .execute(db.pool())
            .await
            .unwrap();
        }
        let uri = format!("/api/squads/{id}/instantiate");
        let (status, v) = call(&app, "POST", &uri, Some(json!({ "work_item_id": "nope" }))).await;
        assert_eq!(
            (status, code(&v)),
            (StatusCode::NOT_FOUND, "squad_work_item_not_found".into())
        );
        for item in ["w-other", "w-agent"] {
            let (status, v) = call(&app, "POST", &uri, Some(json!({ "work_item_id": item }))).await;
            assert_eq!(
                (status, code(&v)),
                (StatusCode::CONFLICT, "squad_work_item_not_assigned".into()),
                "{item}: {v}"
            );
        }
        let (status, v) = call(&app, "POST", &uri, Some(json!({ "work_item_id": "w-backlog" }))).await;
        assert_eq!(
            (status, code(&v)),
            (StatusCode::CONFLICT, "squad_backlog_not_started".into())
        );
        // A valid item passes the checks; unit state then has no Team service.
        let (status, v) = call(&app, "POST", &uri, Some(json!({ "work_item_id": "w-ok" }))).await;
        assert_eq!(
            (status, code(&v)),
            (StatusCode::SERVICE_UNAVAILABLE, "squad_instantiate_unavailable".into())
        );
    }

    /// `(work_item_id, repo_path, workspace)` of one `ensure` call.
    type EnsureCall = (String, Option<String>, Option<String>);

    /// M8 Q12: records `ensure` calls and answers a canned result.
    struct FakeWorktrees {
        calls: std::sync::Mutex<Vec<EnsureCall>>,
        answer: Result<Option<aionui_api_types::SquadWorkItemWorktree>, crate::ports::SquadWorktreeError>,
    }

    #[async_trait::async_trait]
    impl crate::ports::SquadWorkItemWorktreePort for FakeWorktrees {
        async fn ensure(
            &self,
            _user_id: &str,
            work_item_id: &str,
            repo_path: Option<&str>,
            workspace: Option<&str>,
        ) -> Result<Option<aionui_api_types::SquadWorkItemWorktree>, crate::ports::SquadWorktreeError> {
            self.calls.lock().unwrap().push((
                work_item_id.to_owned(),
                repo_path.map(str::to_owned),
                workspace.map(str::to_owned),
            ));
            self.answer.clone()
        }
    }

    fn fake_worktrees(
        answer: Result<Option<aionui_api_types::SquadWorkItemWorktree>, crate::ports::SquadWorktreeError>,
    ) -> Arc<FakeWorktrees> {
        Arc::new(FakeWorktrees {
            calls: std::sync::Mutex::new(Vec::new()),
            answer,
        })
    }

    async fn error_parts(err: ApiError) -> (StatusCode, serde_json::Value) {
        let resp = axum::response::IntoResponse::into_response(err);
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn work_item_worktree_port_is_called_with_trimmed_inputs_and_errors_are_coded() {
        let shared = aionui_api_types::SquadWorkItemWorktree {
            id: "wt1".into(),
            path: "/wt/one".into(),
            branch: "wm/one".into(),
            source_repo_path: "/repo".into(),
            reused: true,
        };
        let port = fake_worktrees(Ok(Some(shared.clone())));
        let input = SquadInstantiateInput {
            workspace: Some("  /ws  ".into()),
            repo_path: Some("   ".into()),
            ..Default::default()
        };
        let got = ensure_work_item_worktree(port.as_ref(), "u", "w1", &input)
            .await
            .unwrap();
        assert_eq!(got, Some(shared));
        assert_eq!(
            port.calls.lock().unwrap().as_slice(),
            [("w1".to_owned(), None, Some("/ws".to_owned()))]
        );

        for (answer, want_status, want_code) in [
            (
                crate::ports::SquadWorktreeError::InvalidSource("not a git repository".into()),
                StatusCode::BAD_REQUEST,
                "squad_worktree_source_invalid",
            ),
            (
                crate::ports::SquadWorktreeError::Failed("git exploded".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                "squad_worktree_failed",
            ),
        ] {
            let port = fake_worktrees(Err(answer));
            let err = ensure_work_item_worktree(port.as_ref(), "u", "w1", &SquadInstantiateInput::default())
                .await
                .unwrap_err();
            let (status, body) = error_parts(err).await;
            assert_eq!((status, code(&body)), (want_status, want_code.to_owned()), "{body}");
        }
    }

    #[tokio::test]
    async fn refused_instantiate_never_touches_the_work_item_worktree() {
        let db = aionui_db::init_database_memory().await.unwrap();
        let port = fake_worktrees(Ok(None));
        let state = SquadRouterState {
            repo: Arc::new(aionui_db::SqliteSquadTemplateRepository::new(db.pool().clone())),
            catalog: Arc::new(Catalog(vec!["lead", "a"])),
            teams: None,
            work_item_worktrees: Some(port.clone()),
            work_item_provisioner: None,
        };
        let app = squad_routes(state).layer(Extension(CurrentUser::local_default()));
        let (_, v) = call(
            &app,
            "POST",
            "/api/squads",
            Some(json!({ "name": "w", "leader_assistant_id": "lead", "members": [member("a")] })),
        )
        .await;
        let id = v["data"]["id"].as_str().unwrap().to_string();
        let user = CurrentUser::local_default().id;
        sqlx::query(
            "INSERT OR IGNORE INTO users (id, username, password_hash, created_at, updated_at) VALUES (?, ?, 'x', 0, 0)",
        )
        .bind(&user)
        .bind(&user)
        .execute(db.pool())
        .await
        .unwrap();
        for (item, status) in [("q-backlog", "backlog"), ("q-ok", "todo")] {
            sqlx::query(
                "INSERT INTO task_sessions (id, user_id, title, mode, status, agent_type, created_at, updated_at, \
                 board_status, assignee_kind, assignee_id) VALUES (?, ?, 't', 'agent', 'draft', 'claude', 1, 1, ?, 'squad', ?)",
            )
            .bind(item)
            .bind(&user)
            .bind(status)
            .bind(&id)
            .execute(db.pool())
            .await
            .unwrap();
        }
        let uri = format!("/api/squads/{id}/instantiate");
        for (item, want) in [
            ("nope", "squad_work_item_not_found"),
            ("q-backlog", "squad_backlog_not_started"),
            // Valid item, but no Team service: refused before any worktree.
            ("q-ok", "squad_instantiate_unavailable"),
        ] {
            let (_, v) = call(
                &app,
                "POST",
                &uri,
                Some(json!({ "work_item_id": item, "repo_path": "/repo" })),
            )
            .await;
            assert_eq!(code(&v), want, "{item}: {v}");
        }
        assert!(port.calls.lock().unwrap().is_empty(), "no worktree for a refused start");
    }

    #[tokio::test]
    async fn preview_and_instantiate_block_on_ineligible_assistant() {
        let (app, db) = app(vec!["lead", "a"]).await;
        let (_, v) = call(
            &app,
            "POST",
            "/api/squads",
            Some(json!({ "name": "q", "leader_assistant_id": "lead", "members": [member("a")] })),
        )
        .await;
        let id = v["data"]["id"].as_str().unwrap().to_string();
        // Same DB, catalog without "a" (assistant unpublished after save).
        let state = SquadRouterState {
            repo: Arc::new(aionui_db::SqliteSquadTemplateRepository::new(db.pool().clone())),
            catalog: Arc::new(Catalog(vec!["lead"])),
            teams: None,
            work_item_worktrees: None,
            work_item_provisioner: None,
        };
        let app2 = squad_routes(state).layer(Extension(CurrentUser::local_default()));
        let (_, v) = call(&app2, "GET", &format!("/api/squads/{id}/preview"), None).await;
        assert_eq!(v["data"]["can_instantiate"], false);
        assert_eq!(v["data"]["blocking"][0]["code"], "squad_assistant_not_eligible");
        assert_eq!(v["data"]["blocking"][0]["assistant_id"], "a");
        let (status, v) = call(&app2, "POST", &format!("/api/squads/{id}/instantiate"), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["code"], "squad_assistant_not_eligible");
    }

    #[tokio::test]
    async fn delete_refuses_while_instances_exist_and_briefs_flag_missing() {
        let (app, db) = app(vec!["lead", "a"]).await;
        let (_, v) = call(
            &app,
            "POST",
            "/api/squads",
            Some(json!({ "name": "x", "leader_assistant_id": "lead", "members": [member("a")] })),
        )
        .await;
        let id = v["data"]["id"].as_str().unwrap().to_string();
        sqlx::query(
            "INSERT INTO teams (id, user_id, name, agents, created_at, updated_at, squad_template_id) \
             VALUES ('t1', 'system_default_user', 'n', '[]', 1, 1, ?)",
        )
        .bind(&id)
        .execute(db.pool())
        .await
        .unwrap();
        let (s, v) = call(&app, "DELETE", &format!("/api/squads/{id}"), None).await;
        assert_eq!((s, code(&v).as_str()), (StatusCode::CONFLICT, "squad_in_use"), "{v}");
        assert_eq!(v["details"]["team_ids"][0], "t1");
    }

    #[tokio::test]
    async fn blueprints_list_get_and_create_respect_live_catalog() {
        let (app, _db) = app(vec!["gem-1", "lead", "m1", "m2"]).await;

        let (s, v) = call(&app, "GET", "/api/squads/blueprints", None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        let list = v["data"].as_array().unwrap();
        assert_eq!(list.len(), 4);
        let fd = list.iter().find(|b| b["id"] == "feature-delivery").unwrap();
        assert_eq!(fd["ready"], true);
        assert_eq!(fd["missing_assistants"], 0);
        // Should prefer enforceable claude assistant "lead" over "gem-1".
        assert_eq!(fd["suggested_leader_assistant_id"], "lead");
        assert_eq!(fd["suggested_leader_mode"], "route_only");

        let (s, v) = call(&app, "GET", "/api/squads/blueprints/nope", None).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
        assert_eq!(v["code"], "squad_blueprint_not_found");

        let (s, v) = call(
            &app,
            "POST",
            "/api/squads/blueprints/feature-delivery/create",
            Some(json!({})),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{v}");
        let created_id = v["data"]["id"].as_str().unwrap().to_owned();
        assert_eq!(v["data"]["name"], "Feature Delivery Squad");
        assert_eq!(v["data"]["leader_assistant_id"], "lead");
        assert_eq!(v["data"]["members"].as_array().unwrap().len(), 3);

        // Persisted template appears in standard GET /api/squads.
        let (s, v) = call(&app, "GET", "/api/squads", None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        assert!(v["data"].as_array().unwrap().iter().any(|t| t["id"] == created_id));
    }

    #[tokio::test]
    async fn blueprint_create_and_launch_validate_before_side_effects() {
        let (app, _db) = app(vec!["lead", "m1"]).await;

        let (s, v) = call(
            &app,
            "POST",
            "/api/squads/blueprints/code-review/create",
            Some(json!({})),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["code"], "squad_blueprint_insufficient_assistants");

        // Empty objective rejected before checking teams.
        let (s, v) = call(
            &app,
            "POST",
            "/api/squads/blueprints/code-review/launch",
            Some(json!({ "objective": "   " })),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["code"], "squad_blueprint_invalid_objective");
    }

    #[tokio::test]
    async fn instantiate_rejects_invalid_initial_tasks_dag_before_team_spawn() {
        let (app, _db) = app(vec!["lead", "m1"]).await;
        let (_, v) = call(
            &app,
            "POST",
            "/api/squads",
            Some(json!({
                "name": "Seeded Squad",
                "leader_assistant_id": "lead",
                "members": [{ "assistant_id": "m1", "role_title": "Dev" }]
            })),
        )
        .await;
        let id = v["data"]["id"].as_str().unwrap();

        // Forward dependency (0 -> 1) is rejected with 400 before hitting 503 teams unavailable.
        let (s, v) = call(
            &app,
            "POST",
            &format!("/api/squads/{id}/instantiate"),
            Some(json!({
                "initial_tasks": [
                    { "subject": "Step 1", "depends_on": [1] },
                    { "subject": "Step 2" }
                ]
            })),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
        assert_eq!(v["code"], "squad_invalid_seed_task");
    }
}
