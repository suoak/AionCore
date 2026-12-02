use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aionui_ai_agent::AgentStreamEvent;
use aionui_ai_agent::protocol::events::tool_call::{AcpToolCallContentItem, AcpToolCallStatus, ToolCallStatus};
use aionui_api_types::{ContextHit, ContextQuery};
use aionui_common::now_ms;
use aionui_db::{
    AppendTaskTraceEventParams, ContextSnapshotRow, CreateContextSnapshotParams, CreateTaskCheckpointParams,
    CreateTaskEvidenceParams, DbError, ITaskSessionRepository, LinkContextSnapshotArtifactParams,
};
use aionui_realtime::EventBroadcaster;
use sha2::{Digest, Sha256};

use crate::stream_persistence::OutputRetentionPolicy;
use crate::trace_redaction::sanitize_json;

/// Realtime push for every persisted task trace event (M7 E5), so open replay
/// timelines append live instead of polling `/trace`.
pub(crate) const EVENT_TASK_TRACE_APPENDED: &str = "task.trace.appended";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskTracePolicy {
    StrictPlanning,
    ApprovedExecution,
}

#[derive(Clone)]
pub(crate) struct TaskTraceContext {
    pub user_id: String,
    pub task_id: String,
    pub run_id: String,
    conversation_id: String,
    pub policy: TaskTracePolicy,
    repo: Arc<dyn ITaskSessionRepository>,
    output_retention: OutputRetentionPolicy,
    observed_calls: Arc<Mutex<HashMap<String, bool>>>,
    broadcaster: Option<Arc<dyn EventBroadcaster>>,
}

impl TaskTraceContext {
    pub(crate) fn new(
        user_id: String,
        task_id: String,
        run_id: String,
        conversation_id: String,
        policy: TaskTracePolicy,
        repo: Arc<dyn ITaskSessionRepository>,
        output_retention: OutputRetentionPolicy,
    ) -> Self {
        Self {
            user_id,
            task_id,
            run_id,
            conversation_id,
            policy,
            repo,
            output_retention,
            observed_calls: Arc::new(Mutex::new(HashMap::new())),
            broadcaster: None,
        }
    }

    pub(crate) fn with_broadcaster(mut self, broadcaster: Arc<dyn EventBroadcaster>) -> Self {
        self.broadcaster = Some(broadcaster);
        self
    }

    async fn event(&self, event_type: &str, payload: serde_json::Value) -> Result<String, DbError> {
        let payload = sanitize_json(&payload).to_string();
        let event = self
            .repo
            .append_trace_event(&AppendTaskTraceEventParams {
                user_id: &self.user_id,
                task_session_id: &self.task_id,
                run_id: &self.run_id,
                event_type,
                timestamp: now_ms(),
                payload: &payload,
            })
            .await?;
        if let Some(broadcaster) = &self.broadcaster {
            // Metadata only: subscribers refetch `/trace` for the (redacted)
            // payload, so nothing beyond ids and the type leaves the store here.
            broadcaster.broadcast(aionui_api_types::WebSocketMessage::new(
                EVENT_TASK_TRACE_APPENDED,
                serde_json::json!({
                    "user_id": self.user_id,
                    "task_session_id": self.task_id,
                    "run_id": self.run_id,
                    "conversation_id": self.conversation_id,
                    "event_id": event.id,
                    "event_type": event_type,
                    "timestamp": event.timestamp,
                }),
            ));
        }
        Ok(event.id)
    }

    async fn evidence(
        &self,
        trace_event_id: Option<&str>,
        kind: &str,
        summary: &str,
        reference: Option<&str>,
        metadata: serde_json::Value,
    ) -> Result<(), DbError> {
        let metadata = sanitize_json(&metadata).to_string();
        self.repo
            .create_evidence(&CreateTaskEvidenceParams {
                user_id: &self.user_id,
                task_session_id: &self.task_id,
                run_id: &self.run_id,
                trace_event_id,
                criterion_id: None,
                kind,
                summary,
                reference,
                metadata: &metadata,
                review_workspace: None,
                created_at: now_ms(),
            })
            .await?;
        Ok(())
    }

    pub(crate) async fn record_context_snapshot(
        &self,
        provider: &str,
        query: &ContextQuery,
        hits: &[ContextHit],
        artifact_id: Option<&str>,
    ) -> Result<ContextSnapshotRow, DbError> {
        let query_text = crate::trace_redaction::redact_and_bound(&query.query);
        let scope_value = sanitize_json(
            &serde_json::to_value(&query.scope)
                .map_err(|error| DbError::Init(format!("Failed to serialize context scope: {error}")))?,
        );
        let scope = scope_value.to_string();
        let result_refs = sanitize_json(
            &serde_json::to_value(hits)
                .map_err(|error| DbError::Init(format!("Failed to serialize context hits: {error}")))?,
        );
        let purpose = serde_json::to_value(query.purpose)
            .ok()
            .and_then(|value| value.as_str().map(str::to_owned))
            .ok_or_else(|| DbError::Init("Failed to serialize context purpose".to_owned()))?;
        let hash_payload = serde_json::json!({
            "provider": provider,
            "query": query_text,
            "scope": scope_value,
            "purpose": purpose,
            "result_refs": result_refs
        });
        let snapshot_hash = sha256(&hash_payload.to_string());
        let result_refs = result_refs.to_string();
        let created_at = now_ms();
        let snapshot = self
            .repo
            .create_context_snapshot(&CreateContextSnapshotParams {
                user_id: &self.user_id,
                task_session_id: &self.task_id,
                run_id: &self.run_id,
                provider,
                query: &query_text,
                scope: &scope,
                purpose: &purpose,
                result_refs: &result_refs,
                snapshot_hash: &snapshot_hash,
                created_at,
            })
            .await?;
        if let Some(artifact_id) = artifact_id {
            self.repo
                .link_context_snapshot_artifact(&LinkContextSnapshotArtifactParams {
                    user_id: &self.user_id,
                    task_session_id: &self.task_id,
                    snapshot_id: &snapshot.id,
                    artifact_id,
                    created_at,
                })
                .await?;
        }

        let event_id = self
            .event(
                "context.used",
                serde_json::json!({
                    "snapshot_id": snapshot.id,
                    "snapshot_hash": snapshot.snapshot_hash,
                    "provider": provider,
                    "purpose": purpose,
                    "scope": query.scope,
                    "hit_count": hits.len()
                }),
            )
            .await?;
        for hit in hits {
            self.evidence(
                Some(&event_id),
                "knowledge",
                &format!("Knowledge used: {}", hit.title),
                Some(&hit.source_id),
                serde_json::json!({
                    "snapshot_id": snapshot.id,
                    "provider": hit.provider,
                    "source_id": hit.source_id,
                    "query": query_text,
                    "snippet": hit.snippet,
                    "content_hash": hit.content_hash,
                    "version_or_updated_at": hit.version_or_updated_at,
                    "retrieved_at": hit.retrieved_at,
                    "permission_scope": hit.permission_scope,
                    "provenance": hit.provenance
                }),
            )
            .await?;
        }
        Ok(snapshot)
    }

    fn observed_decision(&self, call_id: &str) -> Option<bool> {
        self.observed_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(call_id)
            .copied()
    }

    async fn record_start(&self, call_id: &str, tool: &str, capability: &str) -> Result<(bool, bool), DbError> {
        if let Some(allowed) = self.observed_decision(call_id) {
            return Ok((allowed, false));
        }
        let requested = serde_json::json!({
            "call_id": call_id,
            "tool": tool,
            "capability": capability
        });
        self.event("tool.requested", requested.clone()).await?;

        let (allowed, rule_id, reason) = match self.policy {
            TaskTracePolicy::ApprovedExecution => (
                true,
                "execution.approved_plan",
                "Tool execution is authorized by the approved immutable plan",
            ),
            TaskTracePolicy::StrictPlanning => {
                let allowed = matches!(tool, "Read" | "Grep" | "Glob" | "ViewImage");
                if allowed {
                    (
                        true,
                        "planning.strict.allow_only",
                        "Read-only tool is present in the strict planning allowlist",
                    )
                } else {
                    (
                        false,
                        "planning.strict.deny",
                        "Tool is absent from the strict planning allowlist",
                    )
                }
            }
        };
        let decision = serde_json::json!({
            "call_id": call_id,
            "tool": tool,
            "capability": capability,
            "decision": if allowed { "allow" } else { "deny" },
            "rule_id": rule_id,
            "reason": reason
        });
        let event_type = if allowed { "tool.allowed" } else { "tool.denied" };
        let event_id = self.event(event_type, decision.clone()).await?;
        self.evidence(Some(&event_id), "policy", reason, Some(rule_id), decision)
            .await?;
        self.observed_calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(call_id.to_owned(), allowed);
        Ok((allowed, true))
    }

    pub(crate) async fn observe(&self, event: &AgentStreamEvent) -> Result<(), DbError> {
        match event {
            AgentStreamEvent::System(payload)
                if payload.get("event").and_then(serde_json::Value::as_str) == Some("runtime_model_selected") =>
            {
                self.event(
                    "runtime.model.selected",
                    serde_json::json!({
                        "runtime_type": "codex",
                        "requested_model": payload.get("requested_model"),
                        "effective_model": payload.get("effective_model"),
                        "reasoning_effort": payload.get("reasoning_effort"),
                        "service_tier": payload.get("service_tier")
                    }),
                )
                .await?;
            }
            AgentStreamEvent::BackendTurnBound(turn_id) => {
                self.event(
                    "runtime.turn.bound",
                    serde_json::json!({
                        "runtime_type": "codex",
                        "integration_mode": "app_server",
                        "turn_id": turn_id
                    }),
                )
                .await?;
            }
            AgentStreamEvent::Finish(data) if data.session_id.is_some() => {
                self.event(
                    "runtime.session.observed",
                    serde_json::json!({
                        "runtime_type": "codex",
                        "integration_mode": "app_server",
                        "runtime_session_id": data.session_id
                    }),
                )
                .await?;
            }
            AgentStreamEvent::ToolCall(data) => {
                let capability = capability_for_tool(&data.name);
                let (allowed, first) = self.record_start(&data.call_id, &data.name, capability).await?;
                match data.status {
                    ToolCallStatus::Running if allowed => {
                        self.event(
                            "tool.started",
                            serde_json::json!({ "call_id": data.call_id, "tool": data.name, "capability": capability }),
                        )
                        .await?;
                    }
                    ToolCallStatus::Completed => {
                        if allowed && first {
                            self.event(
                                "tool.started",
                                serde_json::json!({ "call_id": data.call_id, "tool": data.name, "capability": capability }),
                            )
                            .await?;
                        }
                        self.event(
                            "tool.completed",
                            serde_json::json!({ "call_id": data.call_id, "tool": data.name, "capability": capability }),
                        )
                        .await?;
                    }
                    ToolCallStatus::Error | ToolCallStatus::Canceled => {
                        self.event(
                            "tool.failed",
                            serde_json::json!({
                                "call_id": data.call_id,
                                "tool": data.name,
                                "capability": capability,
                                "result": data.output
                            }),
                        )
                        .await?;
                    }
                    ToolCallStatus::Running => {}
                }
            }
            AgentStreamEvent::AcpToolCall(data) => {
                let update = &data.update;
                let tool = update.title.as_deref().unwrap_or("ACP tool");
                let capability = update
                    .kind
                    .map(|kind| format!("{kind:?}").to_ascii_lowercase())
                    .unwrap_or_else(|| "unknown".into());
                let (allowed, first) = self.record_start(&update.tool_call_id, tool, &capability).await?;
                match update.status {
                    Some(AcpToolCallStatus::Pending | AcpToolCallStatus::InProgress) if allowed => {
                        self.event(
                            "tool.started",
                            serde_json::json!({ "call_id": update.tool_call_id, "tool": tool, "capability": capability }),
                        )
                        .await?;
                    }
                    Some(AcpToolCallStatus::Completed) => {
                        if allowed && first {
                            self.event(
                                "tool.started",
                                serde_json::json!({ "call_id": update.tool_call_id, "tool": tool, "capability": capability }),
                            )
                            .await?;
                        }
                        self.event(
                            "tool.completed",
                            serde_json::json!({ "call_id": update.tool_call_id, "tool": tool, "capability": capability }),
                        )
                        .await?;
                        if allowed && let Some(content) = &update.content {
                            for item in content {
                                if let AcpToolCallContentItem::Diff {
                                    path,
                                    old_text,
                                    new_text,
                                } = item
                                {
                                    self.record_file_change(path, old_text.as_deref(), new_text).await?;
                                }
                            }
                        }
                    }
                    Some(AcpToolCallStatus::Failed) => {
                        self.event(
                            "tool.failed",
                            serde_json::json!({ "call_id": update.tool_call_id, "tool": tool, "capability": capability }),
                        )
                        .await?;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Ok(())
    }

    async fn record_file_change(&self, path: &str, before: Option<&str>, after: &str) -> Result<(), DbError> {
        let change_type = match (before, after.is_empty()) {
            (None, false) => "added",
            (Some(_), true) => "deleted",
            _ => "modified",
        };
        let before_hash = before.map(sha256);
        let after_hash = (!after.is_empty()).then(|| sha256(after));
        let (added_lines, deleted_lines) = line_change_counts(before.unwrap_or_default(), after);
        let diff = crate::trace_redaction::redact_text(&format!(
            "--- a/{path}\n+++ b/{path}\n@@\n-{}\n+{}",
            before.unwrap_or_default(),
            after
        ));
        let payload = serde_json::json!({
            "path": path,
            "change_type": change_type,
            "before_hash": before_hash.clone(),
            "after_hash": after_hash.clone(),
            "added_lines": added_lines,
            "deleted_lines": deleted_lines
        });
        let event_id = self.event("file.changed", payload.clone()).await?;
        self.evidence(
            Some(&event_id),
            "file",
            &format!("{change_type}: {path}"),
            Some(path),
            payload,
        )
        .await?;
        let retained = self
            .output_retention
            .retain_evidence(&self.user_id, &self.conversation_id, &diff)
            .await
            .map_err(|error| DbError::Init(format!("Failed to retain task diff evidence: {error}")))?;
        let diff_reference = retained.reference.clone();
        self.evidence(
            Some(&event_id),
            "diff",
            &format!("Diff for {path}"),
            Some(&retained.reference),
            serde_json::json!({
                "path": path,
                "diff_preview": retained.preview,
                "sha256": retained.sha256,
                "size": retained.size
            }),
        )
        .await?;
        let checkpoint_state = serde_json::json!({
            "path": path,
            "change_type": change_type,
            "before_hash": before_hash,
            "after_hash": after_hash,
            "diff_reference": diff_reference
        })
        .to_string();
        self.repo
            .create_checkpoint(&CreateTaskCheckpointParams {
                user_id: &self.user_id,
                task_session_id: &self.task_id,
                run_id: &self.run_id,
                checkpoint_type: "after_mutation",
                artifact_id: None,
                state: &checkpoint_state,
                created_at: now_ms(),
            })
            .await?;
        Ok(())
    }
}

fn sha256(value: &str) -> String {
    format!("{:x}", Sha256::digest(value.as_bytes()))
}

fn line_change_counts(before: &str, after: &str) -> (usize, usize) {
    let before = before.lines().collect::<Vec<_>>();
    let after = after.lines().collect::<Vec<_>>();
    let prefix = before
        .iter()
        .zip(after.iter())
        .take_while(|(left, right)| left == right)
        .count();
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(left, right)| left == right)
        .count();
    (
        after.len().saturating_sub(prefix + suffix),
        before.len().saturating_sub(prefix + suffix),
    )
}

fn capability_for_tool(tool: &str) -> &'static str {
    match tool {
        "Read" | "Grep" | "Glob" | "ViewImage" => "filesystem.read",
        "Write" | "Edit" => "filesystem.write",
        "ExecCommand" => "shell.execute",
        _ => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_ai_agent::protocol::events::tool_call::{
        AcpToolCallEventData, AcpToolCallKind, AcpToolCallSessionUpdateKind, AcpToolCallUpdateData, ToolCallEventData,
    };
    use aionui_api_types::{ContextProvenance, ContextPurpose, ContextResourceRef, ContextScope};
    use aionui_db::{SqliteTaskSessionRepository, init_database_memory};

    #[tokio::test]
    async fn persists_real_policy_and_file_evidence_without_secrets() {
        let db = init_database_memory().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO conversations (id, user_id, name, type, created_at, updated_at)
             VALUES ('trace-conversation', 'system_default_user', 'Trace', 'aionrs', 1, 1);
             INSERT INTO task_sessions
             (id, user_id, title, conversation_id, mode, objective, acceptance_criteria, status, agent_type, created_at, updated_at)
             VALUES ('trace-task', 'system_default_user', 'Trace', 'trace-conversation', 'plan', '', '[]', 'running', 'aionrs', 1, 1);
             INSERT INTO task_artifacts
             (id, task_session_id, kind, version, content, content_hash, status, created_at, updated_at)
             VALUES ('trace-artifact', 'trace-task', 'plan', 1, 'plan', 'hash', 'approved', 1, 1);
             INSERT INTO task_approvals
             (id, task_session_id, approval_type, artifact_id, artifact_hash, status, requested_at, resolved_at, resolved_by)
             VALUES ('trace-approval', 'trace-task', 'plan', 'trace-artifact', 'hash', 'approved', 1, 2, 'system_default_user');
             INSERT INTO task_runs
             (id, task_session_id, conversation_id, run_kind, plan_artifact_id, approval_id, status, started_at)
             VALUES ('trace-run', 'trace-task', 'trace-conversation', 'execution', 'trace-artifact', 'trace-approval', 'running', 3);",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let repo = Arc::new(SqliteTaskSessionRepository::new(db.pool().clone()));
        let retained = tempfile::tempdir().unwrap();
        let strict = TaskTraceContext::new(
            "system_default_user".into(),
            "trace-task".into(),
            "trace-run".into(),
            "trace-conversation".into(),
            TaskTracePolicy::StrictPlanning,
            repo.clone(),
            OutputRetentionPolicy::new(retained.path().to_path_buf()),
        );
        strict
            .observe(&AgentStreamEvent::ToolCall(ToolCallEventData {
                call_id: "denied-write".into(),
                name: "Write".into(),
                args: serde_json::json!({ "password": "do-not-store" }),
                status: ToolCallStatus::Running,
                input: None,
                output: None,
                description: None,
                parent_call_id: None,
            }))
            .await
            .unwrap();
        strict
            .record_context_snapshot(
                "knowhub-test",
                &ContextQuery {
                    task_id: "trace-task".into(),
                    project_id: None,
                    query: "release password=hunter2".into(),
                    scope: ContextScope::AllAccessible,
                    limit: 5,
                    filters: Default::default(),
                    purpose: ContextPurpose::Planning,
                },
                &[ContextHit {
                    provider: "knowhub-test".into(),
                    source_id: "doc-1".into(),
                    title: "Release policy".into(),
                    snippet: "password=hunter2 must not persist".into(),
                    score: Some(1.0),
                    permission_scope: "read".into(),
                    version_or_updated_at: Some("v3".into()),
                    retrieved_at: 3,
                    content_hash: Some("content-hash".into()),
                    provenance: ContextProvenance {
                        provider: "knowhub-test".into(),
                        source_id: "doc-1".into(),
                        tenant: None,
                        space: Some(ContextResourceRef {
                            id: "space-1".into(),
                            name: Some("Engineering".into()),
                        }),
                        knowledge_base: None,
                        document: Some(ContextResourceRef {
                            id: "doc-1".into(),
                            name: Some("Release policy".into()),
                        }),
                        provider_data: serde_json::from_value(serde_json::json!({
                            "authorization": "Bearer do-not-store"
                        }))
                        .unwrap(),
                    },
                }],
                Some("trace-artifact"),
            )
            .await
            .unwrap();

        let approved = TaskTraceContext::new(
            "system_default_user".into(),
            "trace-task".into(),
            "trace-run".into(),
            "trace-conversation".into(),
            TaskTracePolicy::ApprovedExecution,
            repo.clone(),
            OutputRetentionPolicy::new(retained.path().to_path_buf()),
        );
        approved
            .observe(&AgentStreamEvent::AcpToolCall(AcpToolCallEventData {
                session_id: "session".into(),
                update: AcpToolCallUpdateData {
                    session_update: AcpToolCallSessionUpdateKind::ToolCallUpdate,
                    tool_call_id: "edit-1".into(),
                    status: Some(AcpToolCallStatus::Completed),
                    title: Some("Edit".into()),
                    kind: Some(AcpToolCallKind::Edit),
                    raw_input: Some(serde_json::json!({ "authorization": "Bearer do-not-store" })),
                    raw_output: None,
                    content: Some(vec![AcpToolCallContentItem::Diff {
                        path: "src/auth.ts".into(),
                        old_text: Some("token=do-not-store".into()),
                        new_text: "token=safe-value".into(),
                    }]),
                    locations: None,
                },
                meta: None,
            }))
            .await
            .unwrap();
        approved
            .observe(&AgentStreamEvent::System(serde_json::json!({
                "event": "runtime_model_selected",
                "requested_model": "model-a",
                "effective_model": "model-a",
                "reasoning_effort": "high",
                "service_tier": "auto"
            })))
            .await
            .unwrap();

        let events = repo
            .list_trace_events("system_default_user", "trace-task", "trace-run")
            .await
            .unwrap();
        assert!(events.iter().any(|event| event.event_type == "tool.denied"));
        assert!(events.iter().any(|event| event.event_type == "tool.allowed"));
        assert!(events.iter().any(|event| event.event_type == "file.changed"));
        assert!(events.iter().any(|event| event.event_type == "context.used"));
        assert!(events.iter().any(|event| {
            event.event_type == "runtime.model.selected"
                && event.payload.contains("model-a")
                && event.payload.contains("high")
        }));
        assert!(!events.iter().any(|event| event.payload.contains("do-not-store")));

        let evidence = repo
            .list_evidence("system_default_user", "trace-task", "trace-run")
            .await
            .unwrap();
        assert!(evidence.iter().any(|item| item.kind == "file"));
        assert!(evidence.iter().any(|item| item.kind == "diff"));
        assert!(evidence.iter().any(|item| item.kind == "knowledge"));
        let file_metadata = &evidence.iter().find(|item| item.kind == "file").unwrap().metadata;
        assert!(file_metadata.contains(r#""added_lines":1"#));
        assert!(file_metadata.contains(r#""deleted_lines":1"#));
        assert!(
            !evidence.iter().any(|item| item.metadata.contains("do-not-store")),
            "persisted evidence leaked a secret: {evidence:?}"
        );
        let snapshots = repo
            .list_context_snapshots("system_default_user", "trace-task", "trace-run")
            .await
            .unwrap();
        assert_eq!(snapshots.len(), 1);
        assert!(!snapshots[0].query.contains("hunter2"));
        assert!(!snapshots[0].result_refs.contains("hunter2"));
        assert!(!snapshots[0].result_refs.contains("do-not-store"));
        assert_eq!(
            repo.list_context_snapshots_for_artifact("system_default_user", "trace-task", "trace-artifact")
                .await
                .unwrap()
                .len(),
            1
        );
        let diff_reference = evidence
            .iter()
            .find(|item| item.kind == "diff")
            .and_then(|item| item.reference.as_deref())
            .unwrap();
        let (_, full_diff) = OutputRetentionPolicy::new(retained.path().to_path_buf())
            .read("system_default_user", "trace-conversation", diff_reference)
            .await
            .unwrap();
        assert!(full_diff.contains("src/auth.ts"));
        assert!(!full_diff.contains("do-not-store"));
        let checkpoints = repo
            .list_checkpoints("system_default_user", "trace-task", "trace-run")
            .await
            .unwrap();
        assert!(
            checkpoints
                .iter()
                .any(|checkpoint| checkpoint.checkpoint_type == "after_mutation")
        );
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<aionui_api_types::WebSocketMessage<serde_json::Value>>>);

    impl EventBroadcaster for Recorder {
        fn broadcast(&self, event: aionui_api_types::WebSocketMessage<serde_json::Value>) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[tokio::test]
    async fn appended_trace_events_are_pushed_with_metadata_only() {
        let db = init_database_memory().await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO conversations (id, user_id, name, type, created_at, updated_at)
             VALUES ('push-conversation', 'system_default_user', 'Trace', 'aionrs', 1, 1);
             INSERT INTO task_sessions
             (id, user_id, title, conversation_id, mode, objective, acceptance_criteria, status, agent_type, created_at, updated_at)
             VALUES ('push-task', 'system_default_user', 'Trace', 'push-conversation', 'plan', '', '[]', 'running', 'aionrs', 1, 1);
             INSERT INTO task_runs
             (id, task_session_id, conversation_id, run_kind, status, started_at)
             VALUES ('push-run', 'push-task', 'push-conversation', 'planning', 'running', 3);",
        )
        .execute(db.pool())
        .await
        .unwrap();
        let repo = Arc::new(SqliteTaskSessionRepository::new(db.pool().clone()));
        let retained = tempfile::tempdir().unwrap();
        let recorder = Arc::new(Recorder::default());
        let silent = TaskTraceContext::new(
            "system_default_user".into(),
            "push-task".into(),
            "push-run".into(),
            "push-conversation".into(),
            TaskTracePolicy::StrictPlanning,
            repo.clone(),
            OutputRetentionPolicy::new(retained.path().to_path_buf()),
        );
        silent
            .event("tool.started", serde_json::json!({"secret": "sk-test"}))
            .await
            .unwrap();
        let ctx = silent.clone().with_broadcaster(recorder.clone());
        let id = ctx
            .event("tool.started", serde_json::json!({"secret": "sk-test"}))
            .await
            .unwrap();

        let events = recorder.0.lock().unwrap();
        assert_eq!(events.len(), 1, "only the context with a broadcaster pushes");
        assert_eq!(events[0].name, EVENT_TASK_TRACE_APPENDED);
        let data = &events[0].data;
        assert_eq!(data["user_id"], "system_default_user");
        assert_eq!(data["task_session_id"], "push-task");
        assert_eq!(data["run_id"], "push-run");
        assert_eq!(data["conversation_id"], "push-conversation");
        assert_eq!(data["event_id"], id.as_str());
        assert_eq!(data["event_type"], "tool.started");
        assert!(data.get("payload").is_none());
        assert!(!data.to_string().contains("sk-test"));
    }

    #[test]
    fn line_counts_ignore_unchanged_prefix_and_suffix() {
        assert_eq!(line_change_counts("same\nold\ntail", "same\nnew\nextra\ntail"), (2, 1));
    }
}
