//! Persisted task results summary for `GET /api/task-sessions/{id}` and
//! lightweight board badges for `GET /api/task-sessions/board` (Batch 3 PR-7).
//!
//! Every field is derived strictly from persisted DB / review / delivery
//! records. Empty lists and `None` mean no data exists — nothing is fabricated.

use std::collections::HashMap;

use aionui_api_types::{
    ChatFileRef, TaskBoardItemResponse, TaskChangedFileSummary, TaskDeliverableSummary, TaskDraftSummary,
    TaskResultsSummary, TaskReviewFileVersion, TaskVerificationStatus, TaskVerificationSummary,
};
use aionui_db::models::{TaskAcceptanceCriterionRow, TaskEvidenceRow};
use serde_json::Value;

use crate::board::issue_flow::parse_github_ref;
use crate::error::ConversationError;
use crate::service::ConversationService;

const DRAFT_PREVIEW_MAX_CHARS: usize = 240;

fn truncate_preview(text: &str, max_chars: usize) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    if trimmed.chars().count() > max_chars {
        out.push('…');
    }
    Some(out)
}

fn is_draft_artifact_kind(kind: &str) -> bool {
    matches!(kind, "draft" | "reply_draft" | "issue_comment_draft")
}

fn collect_changed_files_and_review_deliverables(
    evidence_rows: &[TaskEvidenceRow],
    changed_files: &mut Vec<TaskChangedFileSummary>,
    changed_index: &mut HashMap<String, usize>,
    deliverables: &mut Vec<TaskDeliverableSummary>,
) {
    for row in evidence_rows {
        match row.kind.as_str() {
            "file" => {
                let metadata = serde_json::from_str::<Value>(&row.metadata).ok();
                let path = metadata
                    .as_ref()
                    .and_then(|v| v.get("path"))
                    .and_then(Value::as_str)
                    .or(row.reference.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let Some(path) = path else { continue };

                let change_type = metadata
                    .as_ref()
                    .and_then(|v| v.get("change_type"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let added_lines = metadata
                    .as_ref()
                    .and_then(|v| v.get("added_lines"))
                    .and_then(Value::as_u64);
                let deleted_lines = metadata
                    .as_ref()
                    .and_then(|v| v.get("deleted_lines"))
                    .and_then(Value::as_u64);

                if let Some(&idx) = changed_index.get(path) {
                    let entry = &mut changed_files[idx];
                    if change_type.is_some() {
                        entry.change_type = change_type;
                    }
                    if added_lines.is_some() {
                        entry.added_lines = added_lines;
                    }
                    if deleted_lines.is_some() {
                        entry.deleted_lines = deleted_lines;
                    }
                    entry.run_id = Some(row.run_id.clone());
                } else {
                    let idx = changed_files.len();
                    changed_index.insert(path.to_owned(), idx);
                    changed_files.push(TaskChangedFileSummary {
                        path: path.to_owned(),
                        change_type,
                        added_lines,
                        deleted_lines,
                        run_id: Some(row.run_id.clone()),
                        diff_evidence_id: None,
                    });
                }
            }
            "diff" => {
                let metadata = serde_json::from_str::<Value>(&row.metadata).ok();
                let path = metadata
                    .as_ref()
                    .and_then(|v| v.get("path"))
                    .and_then(Value::as_str)
                    .or(row.reference.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let Some(path) = path else { continue };

                if let Some(&idx) = changed_index.get(path) {
                    let entry = &mut changed_files[idx];
                    entry.diff_evidence_id = Some(row.id.clone());
                    entry.run_id = Some(row.run_id.clone());
                } else {
                    let idx = changed_files.len();
                    changed_index.insert(path.to_owned(), idx);
                    changed_files.push(TaskChangedFileSummary {
                        path: path.to_owned(),
                        change_type: None,
                        added_lines: None,
                        deleted_lines: None,
                        run_id: Some(row.run_id.clone()),
                        diff_evidence_id: Some(row.id.clone()),
                    });
                }
            }
            "review_file_version" => {
                let detail = serde_json::from_str::<TaskReviewFileVersion>(&row.metadata).ok();
                let (title, reference, size_bytes) = match detail {
                    Some(version) => {
                        let rel_path = match &version.file {
                            ChatFileRef::Project { relative_path, .. } => Some(relative_path.clone()),
                            ChatFileRef::Upload { path } | ChatFileRef::Local { path } => Some(path.clone()),
                        };
                        let title = rel_path.clone().unwrap_or_else(|| row.summary.clone());
                        (title, rel_path, Some(version.size_bytes))
                    }
                    None => (row.summary.clone(), row.reference.clone(), None),
                };
                deliverables.push(TaskDeliverableSummary {
                    id: row.id.clone(),
                    kind: "review_file".to_owned(),
                    title,
                    reference,
                    status: None,
                    run_id: Some(row.run_id.clone()),
                    size_bytes,
                    updated_at: row.created_at,
                });
            }
            _ => {}
        }
    }
}

pub(crate) fn summarize_verification(criteria: &[TaskAcceptanceCriterionRow]) -> Option<TaskVerificationSummary> {
    if criteria.is_empty() {
        return None;
    }
    let mut passed = 0u32;
    let mut failed = 0u32;
    let mut pending = 0u32;
    let mut needs_verification = 0u32;
    let mut last_verified_at: Option<i64> = None;

    for row in criteria {
        match row.status.as_str() {
            "passed" => passed = passed.saturating_add(1),
            "failed" => failed = failed.saturating_add(1),
            "needs_verification" => needs_verification = needs_verification.saturating_add(1),
            _ => pending = pending.saturating_add(1),
        }
        if let Some(ts) = row.verified_at {
            last_verified_at = Some(last_verified_at.map_or(ts, |prev| prev.max(ts)));
        }
    }

    let total = u32::try_from(criteria.len()).unwrap_or(u32::MAX);
    let status = if failed > 0 {
        TaskVerificationStatus::Failed
    } else if passed == total {
        TaskVerificationStatus::Passed
    } else if passed > 0 {
        TaskVerificationStatus::Partial
    } else {
        TaskVerificationStatus::Pending
    };

    Some(TaskVerificationSummary {
        status,
        passed,
        failed,
        pending,
        needs_verification,
        total,
        last_verified_at,
    })
}

fn extract_delivery_drafts(delivery: &Value, drafts: &mut Vec<TaskDraftSummary>) {
    let Some(items) = delivery.get("drafts").and_then(Value::as_array) else {
        return;
    };
    for (idx, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else { continue };
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("delivery_draft_{idx}"));
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("reply_draft")
            .to_owned();
        let title = obj
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Draft")
            .to_owned();
        let preview = obj
            .get("body")
            .or_else(|| obj.get("preview"))
            .and_then(Value::as_str)
            .and_then(|s| truncate_preview(s, DRAFT_PREVIEW_MAX_CHARS));
        let posted_url = obj
            .get("posted_url")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        let updated_at = obj.get("updated_at").and_then(Value::as_i64);
        drafts.push(TaskDraftSummary {
            id,
            kind,
            title,
            preview,
            posted_url,
            updated_at,
        });
    }
}

impl ConversationService {
    /// Build a strictly persisted results summary for `GET /api/task-sessions/{id}`.
    pub async fn task_results_summary(
        &self,
        user_id: &str,
        task_id: &str,
    ) -> Result<TaskResultsSummary, ConversationError> {
        let repo = self.task_session_repo()?;
        let task = repo
            .get(user_id, task_id)
            .await?
            .ok_or_else(|| ConversationError::not_found_reason(format!("Task session '{task_id}' not found")))?;

        let mut changed_files = Vec::new();
        let mut changed_index = HashMap::new();
        let mut deliverables = Vec::new();
        let mut drafts = Vec::new();

        // 1. Run evidence: changed files (file / diff) and recorded review files (review_file_version).
        let runs = repo.list_runs(user_id, task_id).await?;
        for run in &runs {
            let evidence = repo.list_evidence(user_id, task_id, &run.id).await?;
            collect_changed_files_and_review_deliverables(
                &evidence,
                &mut changed_files,
                &mut changed_index,
                &mut deliverables,
            );
        }

        // 2. Persisted task artifacts (plan, goal, etc.).
        let task_artifacts = repo.list_artifacts(user_id, task_id).await?;
        for artifact in task_artifacts {
            deliverables.push(TaskDeliverableSummary {
                id: artifact.id,
                kind: artifact.kind.clone(),
                title: format!("{} v{}", artifact.kind, artifact.version),
                reference: None,
                status: Some(artifact.status),
                run_id: None,
                size_bytes: u64::try_from(artifact.content.len()).ok(),
                updated_at: artifact.updated_at,
            });
        }

        // 3. Persisted conversation artifacts (deliverables vs drafts).
        if let Some(conversation_id) = task.conversation_id.as_deref()
            && let Ok(conv_artifacts) = self.conversation_repo().list_artifacts(user_id, conversation_id).await
        {
            for artifact in conv_artifacts {
                let payload = serde_json::from_str::<Value>(&artifact.payload).ok();
                let title = payload
                    .as_ref()
                    .and_then(|v| v.get("title").and_then(Value::as_str))
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&artifact.kind)
                    .to_owned();
                if is_draft_artifact_kind(&artifact.kind) {
                    let preview = payload
                        .as_ref()
                        .and_then(|v| {
                            v.get("body")
                                .or_else(|| v.get("content"))
                                .or_else(|| v.get("text"))
                                .and_then(Value::as_str)
                        })
                        .and_then(|s| truncate_preview(s, DRAFT_PREVIEW_MAX_CHARS));
                    let posted_url = payload
                        .as_ref()
                        .and_then(|v| v.get("posted_url").and_then(Value::as_str))
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned);
                    drafts.push(TaskDraftSummary {
                        id: artifact.id,
                        kind: artifact.kind,
                        title,
                        preview,
                        posted_url,
                        updated_at: Some(artifact.updated_at),
                    });
                } else {
                    let reference = payload
                        .as_ref()
                        .and_then(|v| v.get("reference").or_else(|| v.get("path")).and_then(Value::as_str))
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned);
                    deliverables.push(TaskDeliverableSummary {
                        id: artifact.id,
                        kind: artifact.kind,
                        title,
                        reference,
                        status: Some(artifact.status),
                        run_id: None,
                        size_bytes: u64::try_from(artifact.payload.len()).ok(),
                        updated_at: artifact.updated_at,
                    });
                }
            }
        }

        // 4. Persisted verification summary from task acceptance criteria.
        let criteria = repo.list_acceptance_criteria(user_id, task_id).await?;
        let verification = summarize_verification(&criteria);

        // 5. Persisted delivery record & drafts from task board / flow metadata.
        let mut delivery: Option<Value> = None;
        if let Ok(board_repo) = self.task_board_repo() {
            if let Ok(Some(flow)) = board_repo.get_task_flow(user_id, task_id).await
                && let Some(raw) = flow.delivery_json.as_deref()
                && let Ok(parsed) = serde_json::from_str::<Value>(raw)
                && parsed.as_object().is_some_and(|map| !map.is_empty())
            {
                extract_delivery_drafts(&parsed, &mut drafts);
                delivery = Some(parsed);
            }

            if let Ok(Some(board_row)) = board_repo.get_board_item(user_id, task_id).await
                && board_row.external_ref.as_deref().and_then(parse_github_ref).is_some()
                && let Ok(issue_draft) = self.issue_comment_draft(user_id, task_id).await
            {
                drafts.push(TaskDraftSummary {
                    id: format!("issue_comment:{}#{}", issue_draft.repo, issue_draft.number),
                    kind: "issue_comment".to_owned(),
                    title: format!("GitHub Issue {}#{} comment", issue_draft.repo, issue_draft.number),
                    preview: truncate_preview(&issue_draft.body, DRAFT_PREVIEW_MAX_CHARS),
                    posted_url: issue_draft.posted_url,
                    updated_at: Some(board_row.updated_at),
                });
            }
        }

        Ok(TaskResultsSummary {
            changed_files,
            deliverables,
            verification,
            delivery,
            drafts,
        })
    }

    /// Best-effort decoration of lightweight `results` badges on board cards.
    pub(crate) async fn decorate_board_results(&self, user_id: &str, items: &mut [TaskBoardItemResponse]) {
        if self.task_session_repo_optional().is_none() {
            return;
        }
        for item in items.iter_mut() {
            match self.task_results_summary(user_id, &item.id).await {
                Ok(summary) => {
                    item.results = summary.board_summary();
                }
                Err(error) => {
                    tracing::warn!(task_id = %item.id, %error, "failed to summarize results for board card");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn criterion(status: &str, verified_at: Option<i64>) -> TaskAcceptanceCriterionRow {
        TaskAcceptanceCriterionRow {
            id: "crit_1".into(),
            task_session_id: "task_1".into(),
            goal_artifact_id: "art_1".into(),
            position: 0,
            description: "All checks pass".into(),
            status: status.into(),
            evidence: "[]".into(),
            verified_at,
        }
    }

    #[test]
    fn verification_summary_is_none_when_empty() {
        assert_eq!(summarize_verification(&[]), None);
    }

    #[test]
    fn verification_summary_computes_real_statuses() {
        let pending = summarize_verification(&[criterion("pending", None)]).unwrap();
        assert_eq!(pending.status, TaskVerificationStatus::Pending);
        assert_eq!(pending.pending, 1);
        assert_eq!(pending.total, 1);
        assert_eq!(pending.last_verified_at, None);

        let partial = summarize_verification(&[criterion("passed", Some(100)), criterion("pending", None)]).unwrap();
        assert_eq!(partial.status, TaskVerificationStatus::Partial);
        assert_eq!(partial.passed, 1);
        assert_eq!(partial.pending, 1);
        assert_eq!(partial.last_verified_at, Some(100));

        let passed = summarize_verification(&[criterion("passed", Some(100)), criterion("passed", Some(250))]).unwrap();
        assert_eq!(passed.status, TaskVerificationStatus::Passed);
        assert_eq!(passed.passed, 2);
        assert_eq!(passed.last_verified_at, Some(250));

        let failed = summarize_verification(&[criterion("passed", Some(100)), criterion("failed", Some(300))]).unwrap();
        assert_eq!(failed.status, TaskVerificationStatus::Failed);
        assert_eq!(failed.failed, 1);
        assert_eq!(failed.last_verified_at, Some(300));
    }

    #[test]
    fn changed_files_deduplicate_file_and_diff_evidence() {
        let rows = vec![
            TaskEvidenceRow {
                id: "ev_file".into(),
                task_session_id: "task_1".into(),
                run_id: "run_1".into(),
                trace_event_id: None,
                criterion_id: None,
                kind: "file".into(),
                summary: "modified: src/lib.rs".into(),
                reference: Some("src/lib.rs".into()),
                metadata: serde_json::json!({
                    "path": "src/lib.rs",
                    "change_type": "modified",
                    "added_lines": 12,
                    "deleted_lines": 3
                })
                .to_string(),
                created_at: 100,
            },
            TaskEvidenceRow {
                id: "ev_diff".into(),
                task_session_id: "task_1".into(),
                run_id: "run_1".into(),
                trace_event_id: None,
                criterion_id: None,
                kind: "diff".into(),
                summary: "Diff for src/lib.rs".into(),
                reference: Some("artifact://diff_1".into()),
                metadata: serde_json::json!({
                    "path": "src/lib.rs",
                    "size": 256
                })
                .to_string(),
                created_at: 101,
            },
        ];

        let mut files = Vec::new();
        let mut index = HashMap::new();
        let mut deliverables = Vec::new();
        collect_changed_files_and_review_deliverables(&rows, &mut files, &mut index, &mut deliverables);

        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[0].change_type.as_deref(), Some("modified"));
        assert_eq!(files[0].added_lines, Some(12));
        assert_eq!(files[0].deleted_lines, Some(3));
        assert_eq!(files[0].diff_evidence_id.as_deref(), Some("ev_diff"));
        assert!(deliverables.is_empty());
    }
}
