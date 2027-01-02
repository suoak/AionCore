//! M7 E3-2 glue between managed worktrees and the conversation / SCM crates,
//! which must not depend on `aionui-worktree` directly.

use std::path::Path;
use std::sync::Arc;

use aionui_common::OnConversationDelete;
use aionui_conversation::{IWorktreeBinding, WorktreeBindingError, WorktreeBindingTarget};
use aionui_project::scm::IManagedWorktreeLookup;
use aionui_worktree::{WorktreeError, WorktreeService};
use async_trait::async_trait;

/// Statuses a conversation may bind from.
const BINDABLE: [&str; 2] = ["ready", "unbound"];

pub(crate) struct WorktreeConversationBinding {
    pub(crate) service: WorktreeService,
}

fn internal(error: WorktreeError) -> WorktreeBindingError {
    match error {
        WorktreeError::NotFound(_) => WorktreeBindingError::NotFound,
        other => WorktreeBindingError::Internal(other.to_string()),
    }
}

#[async_trait]
impl IWorktreeBinding for WorktreeConversationBinding {
    async fn resolve(&self, user_id: &str, worktree_id: &str) -> Result<WorktreeBindingTarget, WorktreeBindingError> {
        let row = self
            .service
            .binding_candidate(user_id, worktree_id)
            .await
            .map_err(internal)?;
        if !BINDABLE.contains(&row.status.as_str()) {
            return Err(WorktreeBindingError::NotReady { status: row.status });
        }
        if row.conversation_id.is_some() {
            return Err(WorktreeBindingError::AlreadyBound);
        }
        if !Path::new(&row.path).is_dir() {
            return Err(WorktreeBindingError::NotReady {
                status: "orphaned".into(),
            });
        }
        Ok(WorktreeBindingTarget {
            worktree_id: row.id,
            path: row.path,
            fanout_group_id: row.fanout_group_id,
            fanout_slot: row.slot,
        })
    }

    async fn bind(&self, user_id: &str, worktree_id: &str, conversation_id: &str) -> Result<(), WorktreeBindingError> {
        if self
            .service
            .bind_conversation(user_id, worktree_id, conversation_id)
            .await
            .map_err(internal)?
        {
            Ok(())
        } else {
            Err(WorktreeBindingError::AlreadyBound)
        }
    }

    async fn on_work_item_closed(
        &self,
        user_id: &str,
        work_item_id: &str,
        board_status: &str,
    ) -> Vec<aionui_conversation::KeptWorkItemWorktree> {
        self.service
            .mark_work_item_closed(user_id, work_item_id, board_status)
            .await
            .into_iter()
            .map(|row| aionui_conversation::KeptWorkItemWorktree {
                worktree_id: row.id,
                path: row.path,
                branch: row.branch,
            })
            .collect()
    }
}

/// Conversation delete → bound worktrees become `unbound`; directories stay.
pub(crate) struct WorktreeUnbindOnDelete {
    pub(crate) service: WorktreeService,
}

#[async_trait]
impl OnConversationDelete for WorktreeUnbindOnDelete {
    async fn on_conversation_deleted(&self, user_id: &str, conversation_id: &str) {
        self.service.on_conversation_deleted(user_id, conversation_id).await;
    }
}

/// SCM discover → `ScmRepository.managed_worktree_id`.
pub(crate) struct ScmManagedWorktreeLookup {
    pub(crate) service: WorktreeService,
}

#[async_trait]
impl IManagedWorktreeLookup for ScmManagedWorktreeLookup {
    async fn managed_worktree_id(&self, workdir: &Path) -> Option<String> {
        self.service.managed_id_for_path(workdir).await
    }
}

/// Wire the worktree service into the shared conversation service and the
/// TaskSession trace. Called once from `build_module_states`.
pub(crate) fn wire_worktree_bindings(services: &crate::services::AppServices, service: &WorktreeService) {
    service.set_task_sessions(Arc::new(aionui_db::SqliteTaskSessionRepository::new(
        services.database.pool().clone(),
    )));
    services
        .conversation_service
        .with_worktree_binding(Arc::new(WorktreeConversationBinding {
            service: service.clone(),
        }));
    services
        .conversation_service
        .with_delete_hook(Arc::new(WorktreeUnbindOnDelete {
            service: service.clone(),
        }));
}

/// E3-4 fan-out → conversation service. Slot conversations are ordinary
/// assistant conversations bound to the slot worktree: the assistant's own
/// backend, permission mode, MCP and skills apply (no override, never YOLO).
pub(crate) struct FanoutConversationsAdapter {
    pub(crate) conversations: aionui_conversation::ConversationService,
    pub(crate) task_manager: Arc<dyn aionui_ai_agent::IWorkerTaskManager>,
    pub(crate) assistants: Arc<aionui_assistant::AssistantService>,
}

fn reply_text(content: &serde_json::Value) -> Option<String> {
    match content {
        serde_json::Value::String(s) => Some(s.clone()),
        other => other.get("content").and_then(|v| v.as_str()).map(str::to_owned),
    }
}

#[async_trait]
impl aionui_worktree::IFanoutConversations for FanoutConversationsAdapter {
    async fn check_assistant(&self, user_id: &str, assistant_id: &str) -> Result<(), String> {
        let assistant = self
            .assistants
            .get_for_user(user_id, assistant_id)
            .await
            .map_err(|e| e.to_string())?;
        if !assistant.enabled {
            return Err("assistant is disabled".into());
        }
        Ok(())
    }

    async fn create_slot_conversation(
        &self,
        user_id: &str,
        spec: aionui_worktree::SlotConversationSpec,
    ) -> Result<String, String> {
        let model = match spec.model {
            Some(value) if !value.is_null() => Some(serde_json::from_value(value).map_err(|e| format!("model: {e}"))?),
            _ => None,
        };
        let req = aionui_api_types::CreateConversationRequest {
            r#type: None,
            name: Some(spec.title),
            model,
            assistant: Some(aionui_api_types::AssistantConversationRequest {
                id: spec.assistant_id,
                locale: None,
                conversation_overrides: None,
            }),
            source: None,
            channel_chat_id: None,
            extra: serde_json::json!({}),
            worktree_id: Some(spec.worktree_id),
        };
        self.conversations
            .create(user_id, req)
            .await
            .map(|c| c.id)
            .map_err(|e| e.to_string())
    }

    async fn send_prompt(
        &self,
        user_id: &str,
        conversation_id: &str,
        prompt: &aionui_worktree::FanoutPrompt,
    ) -> Result<(), String> {
        let files = prompt
            .files
            .iter()
            .map(|v| serde_json::from_value(v.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("files: {e}"))?;
        let sessions = prompt
            .sessions
            .iter()
            .map(|v| serde_json::from_value(v.clone()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("sessions: {e}"))?;
        let req = aionui_api_types::SendMessageRequest {
            content: prompt.content.clone(),
            files,
            sessions,
            inject_skills: Vec::new(),
            hidden: false,
        };
        self.conversations
            .send_message(user_id, conversation_id, req, &self.task_manager)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn runtime(&self, _user_id: &str, conversation_id: &str) -> aionui_worktree::SlotRuntime {
        let summary = self.conversations.runtime_summary_for(conversation_id).await;
        aionui_worktree::SlotRuntime {
            busy: summary.is_processing || summary.state != aionui_api_types::ConversationRuntimeStateKind::Idle,
        }
    }

    async fn cancel_turn(&self, user_id: &str, conversation_id: &str) -> Result<(), String> {
        let summary = self.conversations.runtime_summary_for(conversation_id).await;
        let Some(turn_id) = summary.turn_id else {
            return Ok(());
        };
        self.conversations
            .cancel(user_id, conversation_id, &turn_id, &self.task_manager)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn last_reply(&self, user_id: &str, conversation_id: &str) -> Option<String> {
        let message = self
            .conversations
            .latest_message_of_type(user_id, conversation_id, "text")
            .await
            .ok()
            .flatten()?;
        if message.position == Some(aionui_common::MessagePosition::Right) {
            return None;
        }
        reply_text(&message.content)
    }
}

/// Build the fan-out state on the worktree service and wire its conversation
/// port. Called once from `build_module_states`.
pub(crate) fn build_fanout_state(
    services: &crate::services::AppServices,
    worktree: &WorktreeService,
    assistants: Arc<aionui_assistant::AssistantService>,
) -> aionui_worktree::FanoutRouterState {
    let service = aionui_worktree::FanoutService::new(
        worktree.clone(),
        aionui_worktree::FanoutStore::new(services.database.pool().clone()),
    );
    service.set_conversations(Arc::new(FanoutConversationsAdapter {
        conversations: services.conversation_service.clone(),
        task_manager: services.worker_task_manager.clone(),
        assistants: assistants.clone(),
    }));
    service.set_task_hooks(Arc::new(TaskAdoptHooks {
        conversations: services.conversation_service.clone(),
    }));
    services
        .conversation_service
        .with_task_worktree_port(Arc::new(TaskWorktreeAdapter {
            worktrees: worktree.clone(),
        }));
    services
        .conversation_service
        .with_task_launch_port(Arc::new(TaskLaunchAdapter {
            fanout: service.clone(),
            worktrees: worktree.clone(),
            slots: FanoutConversationsAdapter {
                conversations: services.conversation_service.clone(),
                task_manager: services.worker_task_manager.clone(),
                assistants: assistants.clone(),
            },
        }));
    services
        .conversation_service
        .with_adopt_approval_port(Arc::new(AdoptApprovalAdapter {
            fanout: service.clone(),
        }));
    services
        .conversation_service
        .with_delegation_launch_port(Arc::new(DelegationLaunchAdapter {
            slots: FanoutConversationsAdapter {
                conversations: services.conversation_service.clone(),
                task_manager: services.worker_task_manager.clone(),
                assistants: assistants.clone(),
            },
        }));
    aionui_worktree::FanoutRouterState { service }
}

/// 3.0 C7: a delegated child is a plain conversation from the assistant, in
/// the parent's workspace, that receives only the task text (cold start). It
/// uses the assistant's own permission mode, and creating it goes through the
/// usual `ConversationCreate` checks.
pub(crate) struct DelegationLaunchAdapter {
    slots: FanoutConversationsAdapter,
}

fn delegation_child_name(assistant_id: &str, task_text: &str) -> String {
    let first_line = task_text.lines().next().unwrap_or("").trim();
    let mut short: String = first_line.chars().take(48).collect();
    if first_line.chars().count() > 48 {
        short.push('…');
    }
    format!("@{assistant_id} · {short}")
}

#[async_trait]
impl aionui_conversation::delegation::DelegationLaunchPort for DelegationLaunchAdapter {
    async fn launch(
        &self,
        user_id: &str,
        spec: &aionui_conversation::delegation::DelegationLaunchSpec,
    ) -> Result<String, aionui_conversation::ConversationError> {
        use aionui_worktree::IFanoutConversations;
        self.slots
            .check_assistant(user_id, &spec.assistant_id)
            .await
            .map_err(|error| launch_error(format!("assistant {}: {error}", spec.assistant_id)))?;
        let mut extra = serde_json::json!({ "delegation_id": spec.delegation_id });
        if let Some(workspace) = spec.workspace.as_deref() {
            extra["workspace"] = serde_json::Value::String(workspace.to_owned());
        }
        let req = aionui_api_types::CreateConversationRequest {
            r#type: None,
            name: Some(delegation_child_name(&spec.assistant_id, &spec.task_text)),
            model: None,
            assistant: Some(aionui_api_types::AssistantConversationRequest {
                id: spec.assistant_id.clone(),
                locale: None,
                conversation_overrides: None,
            }),
            source: None,
            channel_chat_id: None,
            extra,
            worktree_id: None,
        };
        let conversation_id = self.slots.conversations.create(user_id, req).await?.id;
        self.slots
            .send_prompt(
                user_id,
                &conversation_id,
                &aionui_worktree::FanoutPrompt {
                    content: spec.task_text.clone(),
                    ..Default::default()
                },
            )
            .await
            .map_err(launch_error)?;
        Ok(conversation_id)
    }
}

/// 3.0 C2: a task with a repository runs in a one-slot fan-out (own
/// worktree, branch, pinned base, compare/adopt reused); without one it runs
/// in a plain conversation from the assistant. Both use the assistant's own
/// permission mode.
pub(crate) struct TaskLaunchAdapter {
    fanout: aionui_worktree::FanoutService,
    slots: FanoutConversationsAdapter,
    worktrees: WorktreeService,
}

fn launch_error(message: String) -> aionui_conversation::ConversationError {
    aionui_conversation::ConversationError::BadRequest { reason: message }
}

#[async_trait]
impl aionui_conversation::board::start::TaskLaunchPort for TaskLaunchAdapter {
    async fn launch(
        &self,
        user_id: &str,
        spec: &aionui_conversation::board::start::TaskLaunchSpec,
    ) -> Result<aionui_conversation::board::start::TaskLaunched, aionui_conversation::ConversationError> {
        use aionui_worktree::IFanoutConversations;
        if let Some(repo_path) = spec.repo_path.clone() {
            // A worktree provisioned on demand before start is used by the run.
            let shared = self
                .worktrees
                .work_item_worktree(user_id, &spec.task_session_id)
                .await
                .map_err(|error| launch_error(format!("{}: {error}", error.code())))?;
            let eager = spec.worktree_mode == aionui_api_types::TaskWorktreeMode::Eager;
            // Non-git folders run lightweight (plain conversation in that
            // folder) instead of failing in the fan-out.
            let git = if shared.is_none() && eager {
                self.worktrees
                    .is_git_repository(&repo_path)
                    .await
                    .map_err(|error| launch_error(format!("{}: {error}", error.code())))?
            } else {
                false
            };
            if shared.is_none() && eager && git {
                let group = self
                    .fanout
                    .create(
                        user_id,
                        aionui_worktree::fanout_types::CreateFanoutGroupRequest {
                            repo_path,
                            base_ref: spec.base_ref.clone(),
                            prompt: spec.prompt.clone(),
                            files: Vec::new(),
                            sessions: Vec::new(),
                            task_session_id: Some(spec.task_session_id.clone()),
                            max_parallel: None,
                            title: Some(spec.title.clone()),
                            slots: vec![aionui_worktree::fanout_types::FanoutSlotRequest {
                                assistant_id: spec.assistant_id.clone(),
                                model: None,
                                permission: None,
                            }],
                            hold_prompt: spec.plan_first,
                        },
                    )
                    .await
                    .map_err(|error| launch_error(format!("{}: {error}", error.code())))?;
                return Ok(aionui_conversation::board::start::TaskLaunched {
                    conversation_id: group.slots.first().and_then(|slot| slot.conversation_id.clone()),
                    fanout_group_id: Some(group.id),
                });
            }
        }
        self.slots
            .check_assistant(user_id, &spec.assistant_id)
            .await
            .map_err(|error| launch_error(format!("assistant {}: {error}", spec.assistant_id)))?;
        let shared = match spec.repo_path.as_deref() {
            Some(_) => self
                .worktrees
                .work_item_worktree(user_id, &spec.task_session_id)
                .await
                .map_err(|error| launch_error(format!("{}: {error}", error.code())))?,
            None => None,
        };
        let extra = match (shared.as_ref(), spec.repo_path.as_deref()) {
            (Some(_), _) | (None, None) => serde_json::json!({}),
            (None, Some(workspace)) => serde_json::json!({ "workspace": workspace }),
        };
        let req = aionui_api_types::CreateConversationRequest {
            r#type: None,
            name: Some(spec.title.clone()),
            model: None,
            assistant: Some(aionui_api_types::AssistantConversationRequest {
                id: spec.assistant_id.clone(),
                locale: None,
                conversation_overrides: None,
            }),
            source: None,
            channel_chat_id: None,
            extra,
            worktree_id: shared.map(|row| row.id),
        };
        let conversation_id = self.slots.conversations.create(user_id, req).await?.id;
        // 3.0 C4: a plan-first task gets its strict planning turn from Core.
        if !spec.plan_first {
            self.slots
                .send_prompt(
                    user_id,
                    &conversation_id,
                    &aionui_worktree::FanoutPrompt {
                        content: spec.prompt.clone(),
                        ..Default::default()
                    },
                )
                .await
                .map_err(launch_error)?;
        }
        Ok(aionui_conversation::board::start::TaskLaunched {
            conversation_id: Some(conversation_id),
            fanout_group_id: None,
        })
    }

    async fn follow_up(
        &self,
        user_id: &str,
        conversation_id: &str,
        text: &str,
    ) -> Result<(), aionui_conversation::ConversationError> {
        use aionui_worktree::IFanoutConversations;
        self.slots
            .send_prompt(
                user_id,
                conversation_id,
                &aionui_worktree::FanoutPrompt {
                    content: text.to_owned(),
                    ..Default::default()
                },
            )
            .await
            .map_err(launch_error)
    }
}

/// 3.0 C9: remote adopt approvals compute and re-check the adopt digest.
pub(crate) struct AdoptApprovalAdapter {
    fanout: aionui_worktree::FanoutService,
}

fn adopt_strategy(
    raw: &str,
) -> Result<aionui_worktree::fanout_types::AdoptStrategy, aionui_conversation::ConversationError> {
    use aionui_worktree::fanout_types::AdoptStrategy;
    Ok(match raw {
        "squash" => AdoptStrategy::Squash,
        "no_ff" => AdoptStrategy::NoFf,
        "cherry_pick" => AdoptStrategy::CherryPick,
        "branch_only" => AdoptStrategy::BranchOnly,
        other => return Err(launch_error(format!("unknown adopt strategy '{other}'"))),
    })
}

fn adopt_error(error: aionui_worktree::WorktreeError) -> aionui_conversation::ConversationError {
    match error {
        aionui_worktree::WorktreeError::DigestMismatch(detail) => aionui_conversation::ConversationError::Busy {
            reason: format!("approval_digest_mismatch: the diff changed ({detail})"),
        },
        other => aionui_conversation::ConversationError::Busy {
            reason: format!("{}: {other}", other.code()),
        },
    }
}

#[async_trait]
impl aionui_conversation::remote_approval::AdoptApprovalPort for AdoptApprovalAdapter {
    async fn digest(
        &self,
        user_id: &str,
        group_id: &str,
        slot: &str,
        strategy: &str,
        target_branch: Option<&str>,
    ) -> Result<aionui_conversation::remote_approval::AdoptDigestInfo, aionui_conversation::ConversationError> {
        let info = self
            .fanout
            .adopt_digest(user_id, group_id, slot, adopt_strategy(strategy)?, target_branch)
            .await
            .map_err(adopt_error)?;
        Ok(aionui_conversation::remote_approval::AdoptDigestInfo {
            digest: info.digest,
            target_branch: info.target_branch,
        })
    }

    async fn adopt(
        &self,
        user_id: &str,
        group_id: &str,
        slot: &str,
        strategy: &str,
        target_branch: Option<&str>,
        expected_digest: &str,
    ) -> Result<Option<String>, aionui_conversation::ConversationError> {
        let group = self
            .fanout
            .adopt(
                user_id,
                group_id,
                aionui_worktree::fanout_types::AdoptFanoutRequest {
                    slot: slot.to_owned(),
                    strategy: adopt_strategy(strategy)?,
                    target_branch: target_branch.map(str::to_owned),
                    snapshot_message: None,
                    cleanup: Default::default(),
                    expected_digest: Some(expected_digest.to_owned()),
                },
            )
            .await
            .map_err(adopt_error)?;
        Ok(group.adopt_result.and_then(|result| result.result_commit))
    }
}

/// 3.0 C3: adopts of task groups drive the board (done / merge conflict).
pub(crate) struct TaskAdoptHooks {
    conversations: aionui_conversation::ConversationService,
}

#[async_trait]
impl aionui_worktree::IFanoutTaskHooks for TaskAdoptHooks {
    async fn adopted(&self, user_id: &str, task_session_id: &str, outcome: &aionui_worktree::TaskAdoptOutcome) {
        let adopted = aionui_conversation::board::delivery::TaskAdopted {
            group_id: outcome.group_id.clone(),
            strategy: outcome.strategy.clone(),
            branch: outcome.branch.clone(),
            target_branch: outcome.target_branch.clone(),
            result_commit: outcome.result_commit.clone(),
        };
        if let Err(error) = self
            .conversations
            .on_task_adopted(user_id, task_session_id, &adopted)
            .await
        {
            tracing::warn!(%error, task_session_id, "task adopt → board failed");
        }
    }

    async fn adopt_conflicted(&self, user_id: &str, task_session_id: &str, group_id: &str, message: &str) {
        if let Err(error) = self
            .conversations
            .on_task_adopt_conflicted(user_id, task_session_id, group_id, message)
            .await
        {
            tracing::warn!(%error, task_session_id, "task adopt conflict → board failed");
        }
    }
    async fn adopt_allowed(&self, user_id: &str, task_session_id: &str) -> Result<(), String> {
        self.conversations
            .ensure_task_deliverable(user_id, task_session_id)
            .await
            .map_err(|error| error.to_string())
    }

    async fn slot_started(&self, user_id: &str, task_session_id: &str, _group_id: &str, conversation_id: &str) {
        if let Err(error) = self
            .conversations
            .on_task_slot_started(user_id, task_session_id, conversation_id)
            .await
        {
            tracing::warn!(%error, task_session_id, "plan-first slot → planning failed");
        }
    }
}

/// M8 Q12 / D7-3: one shared managed worktree per work item for Squad
/// instances. Source repository, used only for the first instance:
/// explicit `repo_path` (must be git) → instantiate `workspace` (if git) →
/// the work item's project workspace folder (if git); otherwise `None` and
/// the Team keeps its plain shared workspace.
pub(crate) struct SquadWorkItemWorktreeAdapter {
    pub(crate) service: WorktreeService,
    pub(crate) task_sessions: Arc<dyn aionui_db::ITaskSessionRepository>,
    pub(crate) projects: aionui_project::ProjectService,
}

impl SquadWorkItemWorktreeAdapter {
    async fn project_workspace(&self, user_id: &str, project_id: &str) -> Option<String> {
        let detail = self.projects.get_project(user_id, project_id).await.ok()?;
        let entry = detail
            .explorer
            .entries
            .iter()
            .find(|e| e.pe_id == detail.explorer.workspace_pe_id)
            .or_else(|| detail.explorer.entries.iter().find(|e| e.role == "workspace"))?;
        let path = aionui_project::canonical::uri_to_path(&entry.folder.resource_uri).ok()?;
        Some(path.to_string_lossy().into_owned())
    }
}

fn squad_worktree_error(error: WorktreeError) -> aionui_team::SquadWorktreeError {
    match error {
        WorktreeError::NotARepository(_) | WorktreeError::BadRequest(_) | WorktreeError::InvalidRef(_) => {
            aionui_team::SquadWorktreeError::InvalidSource(error.to_string())
        }
        other => aionui_team::SquadWorktreeError::Failed(other.to_string()),
    }
}

#[async_trait]
impl aionui_team::SquadWorkItemWorktreePort for SquadWorkItemWorktreeAdapter {
    async fn ensure(
        &self,
        user_id: &str,
        work_item_id: &str,
        repo_path: Option<&str>,
        workspace: Option<&str>,
    ) -> Result<Option<aionui_api_types::SquadWorkItemWorktree>, aionui_team::SquadWorktreeError> {
        let item = self
            .task_sessions
            .get(user_id, work_item_id)
            .await
            .map_err(|e| aionui_team::SquadWorktreeError::Failed(e.to_string()))?;
        let mut sources = Vec::new();
        if let Some(repo) = repo_path {
            sources.push(aionui_worktree::WorkItemWorktreeSource {
                repo_path: repo.to_owned(),
                explicit: true,
            });
        } else if let Some(workspace) = workspace {
            // A caller-chosen non-git workspace keeps the plain shared
            // workspace rather than silently switching to the project.
            sources.push(aionui_worktree::WorkItemWorktreeSource {
                repo_path: workspace.to_owned(),
                explicit: false,
            });
        } else if let Some(project_id) = item.as_ref().and_then(|i| i.project_id.as_deref())
            && let Some(path) = self.project_workspace(user_id, project_id).await
        {
            sources.push(aionui_worktree::WorkItemWorktreeSource {
                repo_path: path,
                explicit: false,
            });
        }
        let title = item.as_ref().map(|i| i.title.as_str());
        let found = self
            .service
            .ensure_for_work_item(user_id, work_item_id, title, &sources)
            .await
            .map_err(squad_worktree_error)?;
        Ok(found.map(|wt| aionui_api_types::SquadWorkItemWorktree {
            id: wt.row.id,
            path: wt.row.path,
            branch: wt.row.branch,
            source_repo_path: wt.row.source_repo_path,
            reused: wt.reused,
        }))
    }
}

/// On-demand task worktrees: git detection, lookup and creation through the
/// managed worktree service.
pub(crate) struct TaskWorktreeAdapter {
    pub(crate) worktrees: WorktreeService,
}

fn row_info(row: &aionui_worktree::store::WorktreeRow) -> aionui_api_types::TaskWorktreeInfo {
    aionui_api_types::TaskWorktreeInfo {
        id: row.id.clone(),
        path: row.path.clone(),
        branch: row.branch.clone(),
        base_ref: row.base_ref.clone(),
        base_commit: row.base_commit.clone(),
        status: row.status.clone(),
        source_repo_path: row.source_repo_path.clone(),
        fanout_group_id: row.fanout_group_id.clone(),
        conversation_id: row.conversation_id.clone(),
    }
}

fn response_info(row: &aionui_worktree::types::WorktreeResponse) -> aionui_api_types::TaskWorktreeInfo {
    aionui_api_types::TaskWorktreeInfo {
        id: row.id.clone(),
        path: row.path.clone(),
        branch: row.branch.clone(),
        base_ref: row.base_ref.clone(),
        base_commit: row.base_commit.clone(),
        status: row.status.clone(),
        source_repo_path: row.source_repo_path.clone(),
        fanout_group_id: row.fanout_group_id.clone(),
        conversation_id: row.conversation_id.clone(),
    }
}

const LIVE_WORKTREE_STATUSES: [&str; 3] = ["creating", "ready", "unbound"];

async fn live_task_worktrees(
    worktrees: &WorktreeService,
    user_id: &str,
    task_session_id: &str,
) -> Result<Vec<aionui_worktree::types::WorktreeResponse>, WorktreeError> {
    let rows = worktrees
        .list(
            user_id,
            aionui_worktree::types::ListWorktreesQuery {
                task_session_id: Some(task_session_id.to_owned()),
                ..Default::default()
            },
        )
        .await?;
    Ok(rows
        .into_iter()
        .filter(|row| LIVE_WORKTREE_STATUSES.contains(&row.status.as_str()))
        .collect())
}

#[async_trait]
impl aionui_conversation::board::on_demand_worktree::TaskWorktreePort for TaskWorktreeAdapter {
    async fn is_git_repository(&self, path: &str) -> Result<bool, aionui_conversation::ConversationError> {
        self.worktrees
            .is_git_repository(path)
            .await
            .map_err(|error| match error {
                WorktreeError::BadRequest(message) => aionui_conversation::ConversationError::BadRequest {
                    reason: format!("WORKTREE_PATH_INVALID: {message}"),
                },
                other => launch_error(format!("{}: {other}", other.code())),
            })
    }

    async fn task_worktrees(
        &self,
        user_id: &str,
        task_session_id: &str,
    ) -> Result<Vec<aionui_api_types::TaskWorktreeInfo>, aionui_conversation::ConversationError> {
        let rows = live_task_worktrees(&self.worktrees, user_id, task_session_id)
            .await
            .map_err(|error| launch_error(format!("{}: {error}", error.code())))?;
        Ok(rows.iter().map(response_info).collect())
    }

    async fn provision_task_worktree(
        &self,
        user_id: &str,
        task_session_id: &str,
        repo_path: &str,
        base_ref: Option<&str>,
        title: &str,
    ) -> Result<(aionui_api_types::TaskWorktreeInfo, bool), aionui_conversation::ConversationError> {
        let (row, reused) = self
            .worktrees
            .provision_task_worktree(user_id, task_session_id, repo_path, base_ref, Some(title))
            .await
            .map_err(|error| launch_error(format!("{}: {error}", error.code())))?;
        Ok((row_info(&row), reused))
    }
}

#[cfg(test)]
mod q12_tests {
    use super::*;
    use aionui_db::{CreateTaskSessionParams, ITaskSessionRepository, SqliteTaskSessionRepository};
    use aionui_team::{SquadWorkItemWorktreePort, SquadWorktreeError};

    const USER: &str = "system_default_user";

    fn git(dir: &Path, args: &[&str]) -> bool {
        std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        assert!(git(dir, &["init", "-q", "-b", "main"]));
        std::fs::write(dir.join("README.md"), "hi\n").unwrap();
        assert!(git(dir, &["add", "."]));
        assert!(git(dir, &["commit", "-q", "-m", "init"]));
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        repo: std::path::PathBuf,
        plain: std::path::PathBuf,
        project_id: String,
        tasks: Arc<SqliteTaskSessionRepository>,
        adapter: SquadWorkItemWorktreeAdapter,
    }

    async fn fixture() -> Option<Fixture> {
        if !git(Path::new("."), &["--version"]) {
            eprintln!("git not available; skipping");
            return None;
        }
        let tmp = tempfile::tempdir().unwrap();
        let repo = dunce::canonicalize(tmp.path()).unwrap().join("repo");
        init_repo(&repo);
        let plain = repo.parent().unwrap().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let db = aionui_db::init_database_memory().await.unwrap();
        let service = WorktreeService::new(
            aionui_worktree::WorktreeStore::new(db.pool().clone()),
            aionui_worktree::WorktreeServiceConfig {
                root_dir: repo.parent().unwrap().join("worktrees"),
                git: aionui_worktree::GitCli::default(),
                events: aionui_worktree::WorktreeEvents::disabled(),
            },
        );
        let tasks = Arc::new(SqliteTaskSessionRepository::new(db.pool().clone()));
        service.set_task_sessions(tasks.clone());
        let projects = aionui_project::ProjectService::new(
            Arc::new(aionui_db::SqliteProjectStore::new(db.pool().clone())),
            repo.parent().unwrap().join("tmp-projects"),
        );
        let uri = aionui_project::canonical::to_file_uri(&repo).unwrap();
        let project_id = projects.create_standard(USER, uri).await.unwrap().project.project_id;
        Some(Fixture {
            _tmp: tmp,
            repo,
            plain,
            project_id,
            tasks: tasks.clone(),
            adapter: SquadWorkItemWorktreeAdapter {
                service,
                task_sessions: tasks,
                projects,
            },
        })
    }

    async fn item(f: &Fixture, project_id: Option<&str>) -> String {
        f.tasks
            .create(&CreateTaskSessionParams {
                user_id: USER,
                title: "Squad item",
                project_id,
                conversation_id: None,
                mode: "agent",
                objective: "g",
                acceptance_criteria: "[]",
                status: "ready",
                agent_type: "codex",
                agent_session_id: None,
            })
            .await
            .unwrap()
            .id
    }

    #[tokio::test]
    async fn project_workspace_is_the_default_source_and_is_reused() {
        let Some(f) = fixture().await else { return };
        let id = item(&f, Some(&f.project_id)).await;
        let first = f.adapter.ensure(USER, &id, None, None).await.unwrap().expect("created");
        assert!(!first.reused);
        assert_eq!(Path::new(&first.source_repo_path), f.repo.as_path());
        assert!(first.branch.ends_with("-squad-item"), "{}", first.branch);
        assert!(Path::new(&first.path).join("README.md").is_file());
        // A later instance reuses it, whatever it passes.
        let plain = f.plain.to_string_lossy().into_owned();
        let again = f.adapter.ensure(USER, &id, None, Some(&plain)).await.unwrap().unwrap();
        assert!(again.reused);
        assert_eq!(
            (again.id.as_str(), again.path.as_str()),
            (first.id.as_str(), first.path.as_str())
        );
    }

    #[tokio::test]
    async fn explicit_and_workspace_sources() {
        let Some(f) = fixture().await else { return };
        let plain = f.plain.to_string_lossy().into_owned();
        let repo = f.repo.to_string_lossy().into_owned();

        // A non-git workspace keeps the plain shared workspace (no silent
        // switch to the project repository).
        let id = item(&f, Some(&f.project_id)).await;
        assert!(f.adapter.ensure(USER, &id, None, Some(&plain)).await.unwrap().is_none());
        // An explicit non-git repo_path is a caller error.
        let err = f.adapter.ensure(USER, &id, Some(&plain), None).await.unwrap_err();
        assert!(matches!(err, SquadWorktreeError::InvalidSource(_)), "{err:?}");
        // A git workspace is used directly.
        let wt = f.adapter.ensure(USER, &id, None, Some(&repo)).await.unwrap().unwrap();
        assert_eq!(Path::new(&wt.source_repo_path), f.repo.as_path());

        // No project, no source: nothing to do.
        let bare = item(&f, None).await;
        assert!(f.adapter.ensure(USER, &bare, None, None).await.unwrap().is_none());
    }
}

/// 3.0 C3: a task's pull request. Pushes only the task's own fan-out branch
/// (to `origin`, never force), then opens the PR through the existing
/// `gh` / `glab` delivery (WorkMate never reads the CLI's token).
pub(crate) struct TaskDeliveryAdapter {
    pub(crate) fanout: aionui_worktree::FanoutService,
    pub(crate) delivery: Arc<aionui_review::DeliveryService>,
    pub(crate) git: aionui_worktree::GitCli,
}

fn delivery_error(code: &str, message: impl std::fmt::Display) -> aionui_conversation::ConversationError {
    let code = match code {
        aionui_review::delivery::CODE_CLI_NOT_INSTALLED => "github_cli_missing",
        aionui_review::delivery::CODE_CLI_NOT_AUTHENTICATED => "github_not_authenticated",
        aionui_review::delivery::CODE_PROVIDER_UNSUPPORTED => "pr_provider_unsupported",
        aionui_review::delivery::CODE_NO_REMOTE => "pr_no_remote",
        "push" => "task_branch_push_failed",
        _ => "pr_create_failed",
    };
    aionui_conversation::ConversationError::Unprocessable {
        reason: format!("{code}: {message}"),
    }
}

#[async_trait]
impl aionui_conversation::board::delivery::TaskDeliveryPort for TaskDeliveryAdapter {
    async fn pull_request(
        &self,
        user_id: &str,
        spec: &aionui_conversation::board::delivery::TaskPullRequestSpec,
    ) -> Result<aionui_conversation::board::delivery::TaskPullRequest, aionui_conversation::ConversationError> {
        let group = self.fanout.get(user_id, &spec.fanout_group_id).await.map_err(|error| {
            aionui_conversation::ConversationError::BadRequest {
                reason: format!("task worktree: {error}"),
            }
        })?;
        if group.task_session_id.as_deref() != Some(spec.task_session_id.as_str()) {
            return Err(aionui_conversation::ConversationError::BadRequest {
                reason: "the fan-out group does not belong to this task".into(),
            });
        }
        let slot = group
            .slots
            .first()
            .ok_or_else(|| aionui_conversation::ConversationError::BadRequest {
                reason: "the task worktree has no branch".into(),
            })?;
        let branch = slot.branch.clone();
        aionui_worktree::git_cli::validate_branch_name(&branch).map_err(|error| delivery_error("push", error))?;
        let refspec = format!("refs/heads/{branch}:refs/heads/{branch}");
        let push = self
            .git
            .run(
                ["push", "--porcelain", "origin", refspec.as_str()],
                aionui_worktree::git_cli::RunOptions::in_dir(std::path::Path::new(&group.source_repo_path)),
            )
            .await
            .map_err(|error| delivery_error("push", error))?;
        if !push.success() {
            return Err(delivery_error("push", push.stderr.trim()));
        }
        if spec.update {
            return Ok(aionui_conversation::board::delivery::TaskPullRequest {
                url: None,
                number: None,
                branch,
            });
        }
        let created = self
            .delivery
            .create_pull_request(
                user_id,
                aionui_review::delivery::CreatePullRequestRequest {
                    repo_path: group.source_repo_path.clone(),
                    branch: branch.clone(),
                    base: group.base_ref.clone(),
                    title: spec.title.clone(),
                    body: spec.body.clone(),
                    draft: spec.draft,
                    remote: None,
                    task_session_id: Some(spec.task_session_id.clone()),
                    run_id: None,
                    worktree_id: Some(slot.worktree_id.clone()),
                },
            )
            .await
            .map_err(|error| match error {
                aionui_review::ReviewError::Conflict { code, message } => delivery_error(code, message),
                other => delivery_error("", other),
            })?;
        Ok(aionui_conversation::board::delivery::TaskPullRequest {
            url: Some(created.pr_url),
            number: created.pr_number,
            branch,
        })
    }
}
