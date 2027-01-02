//! Release Lock service integration for conversations, task sessions, and approvals.

use std::sync::Arc;

use aionui_ai_agent::release_lock::{ReleaseLockGate, ReleaseLockMatch, backend_release_lock_capability};
use aionui_api_types::{
    ReleaseLockActionKind, ReleaseLockDecision, ReleaseLockEventResponse, ReleaseLockSummary, TaskBoardItemResponse,
    TaskLane, TaskNeedsYouReason,
};
use aionui_common::{AgentType, now_ms};
use aionui_db::{
    AuditActorKind, AuditVia, IReleaseLockRepository, NewApprovalRequest, NewAuditEvent, NewReleaseLockEvent,
    ReleaseLockEventRow,
};
use serde_json::json;

use crate::error::ConversationError;
use crate::service::ConversationService;

const DEFAULT_RELEASE_GRANT_TTL_MS: i64 = 5 * 60 * 1000;
const RECENT_EVENTS_LIMIT: i64 = 20;

/// Parameters for recording a release-lock interception event.
pub struct ReleaseLockBlockParams<'a> {
    pub user_id: &'a str,
    pub conversation_id: &'a str,
    pub task_session_id: Option<&'a str>,
    pub team_id: Option<&'a str>,
    pub backend: &'a str,
    pub matched: &'a ReleaseLockMatch,
    pub user_message_id: Option<&'a str>,
}

pub(crate) fn event_row_to_response(row: ReleaseLockEventRow) -> Option<ReleaseLockEventResponse> {
    Some(ReleaseLockEventResponse {
        id: row.id,
        conversation_id: row.conversation_id,
        task_session_id: row.task_session_id,
        team_id: row.team_id,
        backend: row.backend,
        action_kind: ReleaseLockActionKind::parse(&row.action_kind)?,
        command_digest: row.command_digest,
        matched_rule: row.matched_rule,
        decision: ReleaseLockDecision::parse(&row.decision)?,
        approval_request_id: row.approval_request_id,
        user_message_id: row.user_message_id,
        created_at: row.created_at,
        decided_at: row.decided_at,
    })
}

fn extract_backend_and_mode(extra: &serde_json::Value) -> (Option<&str>, Option<&str>) {
    let backend = extra
        .get("backend")
        .or_else(|| extra.get("acpBackend"))
        .and_then(serde_json::Value::as_str);
    let mode = extra
        .get("permissionMode")
        .or_else(|| extra.get("mode"))
        .or_else(|| extra.get("approvalPolicy"))
        .and_then(serde_json::Value::as_str);
    (backend, mode)
}

impl ConversationService {
    pub fn with_release_lock_repo(&self, repo: Arc<dyn IReleaseLockRepository>) {
        *self.release_lock_repo.write().unwrap() = Some(repo);
    }

    pub fn release_lock_gate(&self) -> Arc<ReleaseLockGate> {
        Arc::clone(&self.release_lock_gate)
    }

    pub(crate) fn release_lock_repo(&self) -> Option<Arc<dyn IReleaseLockRepository>> {
        self.release_lock_repo.read().unwrap().clone()
    }

    /// Whether the global `release_lock` policy is currently enabled (defaults to `true`).
    pub async fn is_release_lock_enabled(&self) -> bool {
        let gov = self.governance.read().unwrap().clone();
        match gov {
            Some(gov) => gov.policies().await.map(|p| p.release_lock).unwrap_or(true),
            None => true,
        }
    }

    /// Build a `ReleaseLockSummary` for a conversation detail response.
    pub(crate) async fn build_conversation_release_lock_summary(
        &self,
        user_id: &str,
        conversation_id: &str,
        agent_type: AgentType,
        extra: &serde_json::Value,
    ) -> ReleaseLockSummary {
        let enabled = self.is_release_lock_enabled().await;
        let (acp_backend, mode) = extract_backend_and_mode(extra);
        let capability = backend_release_lock_capability(agent_type, acp_backend, mode);

        let recent_events = match self.release_lock_repo() {
            Some(repo) => repo
                .list_for_conversation(user_id, conversation_id, RECENT_EVENTS_LIMIT)
                .await
                .unwrap_or_default()
                .into_iter()
                .filter_map(event_row_to_response)
                .collect::<Vec<_>>(),
            None => Vec::new(),
        };
        let pending_count = recent_events
            .iter()
            .filter(|ev| ev.decision == ReleaseLockDecision::Blocked && ev.decided_at.is_none())
            .count();

        ReleaseLockSummary {
            enabled,
            capability,
            pending_count,
            recent_events,
        }
    }

    /// Decorate task board items with `release_lock` summary and promote any task
    /// with a pending release-lock block into `NeedsYou / ReleaseLock`.
    pub(crate) async fn decorate_release_lock(&self, user_id: &str, items: &mut [TaskBoardItemResponse]) {
        let Some(repo) = self.release_lock_repo() else {
            return;
        };
        let enabled = self.is_release_lock_enabled().await;

        for item in items.iter_mut() {
            let Ok(rows) = repo.list_for_task(user_id, &item.id, RECENT_EVENTS_LIMIT).await else {
                continue;
            };
            let recent_events: Vec<ReleaseLockEventResponse> =
                rows.into_iter().filter_map(event_row_to_response).collect();
            let pending_count = recent_events
                .iter()
                .filter(|ev| ev.decision == ReleaseLockDecision::Blocked && ev.decided_at.is_none())
                .count();

            if pending_count > 0 {
                item.lane = TaskLane::NeedsYou;
                item.needs_you_reason = Some(TaskNeedsYouReason::ReleaseLock);
            }

            if !recent_events.is_empty() || pending_count > 0 {
                let backend_label = recent_events
                    .first()
                    .map(|e| e.backend.clone())
                    .unwrap_or_else(|| "acp".to_owned());
                let capability = backend_release_lock_capability(AgentType::Acp, Some(&backend_label), None);
                item.release_lock = Some(ReleaseLockSummary {
                    enabled,
                    capability,
                    pending_count,
                    recent_events,
                });
            }
        }
    }

    /// Record a release-lock interception event for a conversation (and if linked to a
    /// task session, issue a bound `approval_requests(kind='release')` row).
    ///
    /// Returns `(event_id, approval_request_id)`.
    pub async fn record_release_lock_block(
        &self,
        params: &ReleaseLockBlockParams<'_>,
    ) -> Result<(String, Option<String>), ConversationError> {
        let user_id = params.user_id;
        let conversation_id = params.conversation_id;
        let task_session_id = params.task_session_id;
        let team_id = params.team_id;
        let backend = params.backend;
        let matched = params.matched;
        let user_message_id = params.user_message_id;
        let now = now_ms();
        let event_id = format!("rle-{}", uuid::Uuid::now_v7());

        // If linked to a task session and approval_request_repo is wired, create a bound
        // `approval_requests(kind='release')` so desktop/device/IM can decide via
        // `POST /api/approval-requests/{id}/decision`.
        let approval_request_id = if let Some(task_id) = task_session_id
            && let Ok(ar_repo) = self.approval_request_repo()
        {
            let ar_id = format!("rl-{}", uuid::Uuid::new_v4().simple());
            let ttl_minutes = ar_repo
                .ttl_minutes(user_id)
                .await
                .ok()
                .flatten()
                .unwrap_or(aionui_api_types::DEFAULT_APPROVAL_TTL_MINUTES);
            let expires_at = now + ttl_minutes * 60 * 1000;
            match ar_repo
                .create(&NewApprovalRequest {
                    id: &ar_id,
                    user_id,
                    task_session_id: task_id,
                    kind: "release",
                    digest: &matched.command_digest,
                    subject_digest: Some(&matched.command_digest),
                    requested_at: now,
                    expires_at,
                    ..Default::default()
                })
                .await
            {
                Ok(_) => Some(ar_id),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        task_session_id = task_id,
                        "release_lock: failed to create approval_requests row"
                    );
                    None
                }
            }
        } else {
            None
        };

        if let Some(repo) = self.release_lock_repo() {
            repo.insert(&NewReleaseLockEvent {
                id: &event_id,
                user_id,
                conversation_id,
                task_session_id,
                team_id,
                backend,
                action_kind: matched.action_kind.as_str(),
                command_digest: &matched.command_digest,
                matched_rule: &matched.matched_rule,
                decision: ReleaseLockDecision::Blocked.as_str(),
                approval_request_id: approval_request_id.as_deref(),
                user_message_id,
                created_at: now,
                decided_at: None,
            })
            .await?;
        }

        if let Some(audit) = self.remote_approval_audit() {
            audit
                .record(
                    NewAuditEvent::new("release_lock.blocked", AuditActorKind::Agent, AuditVia::System)
                        .with_ts(now)
                        .with_user(user_id)
                        .with_actor(conversation_id)
                        .with_target("conversation", conversation_id)
                        .with_summary(format!(
                            "Release lock blocked {} ({})",
                            matched.action_kind.as_str(),
                            matched.matched_rule
                        ))
                        .with_diff(json!({
                            "event_id": event_id,
                            "backend": backend,
                            "action_kind": matched.action_kind.as_str(),
                            "matched_rule": matched.matched_rule,
                            "command_digest": matched.command_digest,
                            "approval_request_id": approval_request_id,
                        })),
                )
                .await;
        }

        Ok((event_id, approval_request_id))
    }

    /// Resolve a previously recorded release-lock event (e.g. from interactive hook decision).
    pub async fn resolve_release_lock_event(
        &self,
        user_id: &str,
        event_id: &str,
        conversation_id: &str,
        decision: ReleaseLockDecision,
    ) {
        let now = now_ms();
        if let Some(repo) = self.release_lock_repo() {
            let _ = repo.update_decision(user_id, event_id, decision.as_str(), now).await;
        }
        if let Some(audit) = self.remote_approval_audit() {
            audit
                .record(
                    NewAuditEvent::new(
                        format!("release_lock.{}", decision.as_str()),
                        AuditActorKind::User,
                        AuditVia::Desktop,
                    )
                    .with_ts(now)
                    .with_user(user_id)
                    .with_actor(user_id)
                    .with_target("conversation", conversation_id)
                    .with_summary(format!(
                        "Release lock event {} resolved: {}",
                        event_id,
                        decision.as_str()
                    ))
                    .with_diff(json!({ "event_id": event_id, "decision": decision.as_str() })),
                )
                .await;
        }
    }

    /// Helper used by `antigravity_hook` to look up a conversation's owner user_id
    /// and optional linked task_session_id without exposing raw DB pools.
    pub async fn release_lock_conversation_context(&self, conversation_id: &str) -> Option<(String, Option<String>)> {
        let user_id = self.conversation_repo().owner_user_id(conversation_id).await.ok()??;
        let task_id = match self.task_session_repo() {
            Ok(ts_repo) => ts_repo
                .list(&user_id, Some(conversation_id))
                .await
                .ok()
                .and_then(|rows| rows.into_iter().next())
                .map(|t| t.id),
            Err(_) => None,
        };
        Some((user_id, task_id))
    }

    /// Called by `remote_approval` when an `approval_requests(kind='release')` is decided.
    pub(crate) async fn resolve_release_approval_decision(
        &self,
        user_id: &str,
        approval_request_id: &str,
        approve: bool,
    ) -> Result<Option<String>, ConversationError> {
        let repo = self
            .release_lock_repo()
            .ok_or_else(|| ConversationError::internal("Release lock repository is not configured"))?;
        let ev = repo
            .find_by_approval_request(user_id, approval_request_id)
            .await?
            .ok_or_else(|| ConversationError::not_found_reason("Release lock event not found for approval request"))?;

        let now = now_ms();
        let decision = if approve {
            self.release_lock_gate.grant_once(
                &ev.conversation_id,
                &ev.command_digest,
                now + DEFAULT_RELEASE_GRANT_TTL_MS,
            );
            ReleaseLockDecision::AllowedByUser
        } else {
            ReleaseLockDecision::Denied
        };

        repo.update_decision(user_id, &ev.id, decision.as_str(), now).await?;
        Ok(Some(ev.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_ai_agent::WorkerTaskManagerImpl;
    use aionui_ai_agent::release_lock::classify_shell_command;
    use aionui_api_types::{
        ApprovalRequestKind, ApprovalRequestStatus, RemoteApprovalDecision, RemoteApprovalDecisionRequest,
    };
    use aionui_db::{
        AuditEventFilter, AuditOrder, AuditSink, IAuditEventRepository, SqliteAcpSessionRepository,
        SqliteAgentMetadataRepository, SqliteApprovalRequestRepository, SqliteAuditEventRepository,
        SqliteConversationRepository, SqliteReleaseLockRepository, SqliteTaskBoardRepository,
        SqliteTaskSessionRepository, init_database_memory,
    };
    use aionui_realtime::BroadcastEventBus;
    use async_trait::async_trait;
    use futures_util::FutureExt;

    use crate::remote_approval::RemoteDecider;
    use crate::skill_resolver::{ResolvedAgentSkill, SkillResolver};

    struct NoopSkillResolver;

    #[async_trait]
    impl SkillResolver for NoopSkillResolver {
        async fn auto_inject_names(&self) -> Vec<String> {
            Vec::new()
        }
        async fn resolve_skills(&self, _names: &[String]) -> Vec<ResolvedAgentSkill> {
            Vec::new()
        }
    }

    async fn setup_service() -> (aionui_db::Database, ConversationService, Arc<dyn IAuditEventRepository>) {
        let db = init_database_memory().await.unwrap();
        let pool = db.pool().clone();
        let factory: aionui_ai_agent::task_manager::AgentFactory =
            Arc::new(|_| async { unreachable!("no live agent in release lock integration test") }.boxed());
        let service = ConversationService::new(
            std::path::PathBuf::from("/tmp"),
            Arc::new(BroadcastEventBus::new(16)),
            Arc::new(NoopSkillResolver),
            Arc::new(WorkerTaskManagerImpl::new(factory)),
            Arc::new(SqliteConversationRepository::new(pool.clone())),
            Arc::new(SqliteAgentMetadataRepository::new(pool.clone())),
            Arc::new(SqliteAcpSessionRepository::new(pool.clone())),
        );
        let audit: Arc<dyn IAuditEventRepository> = Arc::new(SqliteAuditEventRepository::new(pool.clone()));
        service.with_task_session_repo(Arc::new(SqliteTaskSessionRepository::new(pool.clone())));
        service.with_task_board_repo(Arc::new(SqliteTaskBoardRepository::new(pool.clone())));
        service.with_approval_request_repo(Arc::new(SqliteApprovalRequestRepository::new(pool.clone())));
        service.with_release_lock_repo(Arc::new(SqliteReleaseLockRepository::new(pool.clone())));
        service.with_remote_approval_audit(AuditSink::new(Arc::clone(&audit)));
        (db, service, audit)
    }

    async fn seed_task_and_conversation(db: &aionui_db::Database) {
        sqlx::query(
            r#"INSERT INTO conversations (id, user_id, name, type, status, extra, created_at, updated_at)
             VALUES ('conv-1', 'system_default_user', 'Deploy PR', 'acp', 'finished', '{"backend":"claude"}', 1, 1)"#,
        )
        .execute(db.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO task_sessions (id, user_id, title, mode, objective, acceptance_criteria, status,
             board_status, conversation_id, agent_type, created_at, updated_at)
             VALUES ('task-1', 'system_default_user', 'Release v1', 'plan', 'ship', '[]', 'running',
             'in_progress', 'conv-1', 'acp', 1, 1)",
        )
        .execute(db.pool())
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn release_lock_block_promotes_task_lane_and_approval_unlocks_once() {
        let (db, svc, audit) = setup_service().await;
        seed_task_and_conversation(&db).await;

        let matched = classify_shell_command("git push origin main").expect("classified");
        let (event_id, ar_id) = svc
            .record_release_lock_block(&ReleaseLockBlockParams {
                user_id: "system_default_user",
                conversation_id: "conv-1",
                task_session_id: Some("task-1"),
                team_id: None,
                backend: "acp",
                matched: &matched,
                user_message_id: None,
            })
            .await
            .unwrap();
        let ar_id = ar_id.expect("approval_request created for task-linked block");

        // Task board promotes task-1 into NeedsYou / ReleaseLock with summary.
        let board = svc
            .task_board("system_default_user", aionui_api_types::TaskBoardQuery::default())
            .await
            .unwrap();
        let item = board
            .columns
            .iter()
            .flat_map(|c| c.items.iter())
            .find(|i| i.id == "task-1")
            .expect("task-1 present");
        assert_eq!(item.lane, TaskLane::NeedsYou);
        assert_eq!(item.needs_you_reason, Some(TaskNeedsYouReason::ReleaseLock));
        let rl = item.release_lock.as_ref().expect("release_lock summary present");
        assert!(rl.enabled);
        assert_eq!(rl.pending_count, 1);

        // Wrong digest is rejected and does NOT grant.
        let bad = svc
            .decide_approval_request_remotely(
                "system_default_user",
                &ar_id,
                RemoteApprovalDecisionRequest {
                    decision: RemoteApprovalDecision::Approve,
                    digest: "00000000000000000000000000000000".into(),
                    comment: None,
                },
                RemoteDecider::Desktop,
            )
            .await;
        assert!(bad.is_err());
        assert!(
            !svc.release_lock_gate()
                .consume_grant("conv-1", &matched.command_digest, now_ms())
        );

        // Correct digest approves once via existing approval decision pipeline.
        let approved = svc
            .decide_approval_request_remotely(
                "system_default_user",
                &ar_id,
                RemoteApprovalDecisionRequest {
                    decision: RemoteApprovalDecision::Approve,
                    digest: matched.command_digest.clone(),
                    comment: None,
                },
                RemoteDecider::Desktop,
            )
            .await
            .unwrap();
        assert_eq!(approved.kind, ApprovalRequestKind::Release);
        assert_eq!(approved.status, ApprovalRequestStatus::Approved);
        assert_eq!(approved.result_ref.as_deref(), Some(event_id.as_str()));

        // Replay is rejected (one-shot).
        let replay = svc
            .decide_approval_request_remotely(
                "system_default_user",
                &ar_id,
                RemoteApprovalDecisionRequest {
                    decision: RemoteApprovalDecision::Approve,
                    digest: matched.command_digest.clone(),
                    comment: None,
                },
                RemoteDecider::Desktop,
            )
            .await;
        assert!(replay.is_err());

        // One-shot grant is consumable exactly once for the exact digest.
        assert!(
            svc.release_lock_gate()
                .consume_grant("conv-1", &matched.command_digest, now_ms())
        );
        assert!(
            !svc.release_lock_gate()
                .consume_grant("conv-1", &matched.command_digest, now_ms())
        );

        // Audit events recorded.
        let events = audit
            .list(&AuditEventFilter {
                order: AuditOrder::OldestFirst,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(events.iter().any(|e| e.action == "release_lock.blocked"));
    }

    #[tokio::test]
    async fn release_lock_rejection_marks_denied_without_grant() {
        let (db, svc, _audit) = setup_service().await;
        seed_task_and_conversation(&db).await;

        let matched = classify_shell_command("npm publish").expect("classified");
        let (_event_id, ar_id) = svc
            .record_release_lock_block(&ReleaseLockBlockParams {
                user_id: "system_default_user",
                conversation_id: "conv-1",
                task_session_id: Some("task-1"),
                team_id: None,
                backend: "acp",
                matched: &matched,
                user_message_id: None,
            })
            .await
            .unwrap();
        let ar_id = ar_id.unwrap();

        let rejected = svc
            .decide_approval_request_remotely(
                "system_default_user",
                &ar_id,
                RemoteApprovalDecisionRequest {
                    decision: RemoteApprovalDecision::Reject,
                    digest: matched.command_digest.clone(),
                    comment: Some("Not ready to publish".into()),
                },
                RemoteDecider::Desktop,
            )
            .await
            .unwrap();
        assert_eq!(rejected.status, ApprovalRequestStatus::Rejected);
        assert!(
            !svc.release_lock_gate()
                .consume_grant("conv-1", &matched.command_digest, now_ms())
        );

        let evs = svc
            .release_lock_repo()
            .unwrap()
            .list_for_task("system_default_user", "task-1", 10)
            .await
            .unwrap();
        assert_eq!(evs[0].decision, "denied");
    }
}
