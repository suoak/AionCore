//! On-demand task worktrees and lightweight (non-git) task execution.
//!
//! `POST /api/task-sessions` accepts `worktree_mode` (`eager` default,
//! `on_demand`, `none`); it is stored under a reserved key of the task's
//! `prompt_json` (no schema change). `start` passes it to the launch port.
//!
//! `POST /api/task-sessions/{id}/worktree` creates a real managed git
//! worktree for a task whose `repo_path` is a git repository and that has no
//! worktree yet, recorded in `task_worktrees.task_session_id`. The task's
//! conversation keeps its working directory.

use aionui_api_types::{ProvisionTaskWorktreeResponse, TaskWorktreeInfo};
use async_trait::async_trait;

use crate::error::ConversationError;
use crate::service::ConversationService;
use crate::task_flow::stored_worktree_mode;

/// Worktree operations the conversation crate needs from the worktree
/// service (implemented by the composition layer).
#[async_trait]
pub trait TaskWorktreePort: Send + Sync {
    /// `Ok(true)`: `path` is inside a git repository. `Ok(false)`: the
    /// directory exists but is not a git repository. Errors when the path
    /// does not exist or git itself is unavailable.
    async fn is_git_repository(&self, path: &str) -> Result<bool, ConversationError>;

    /// Live worktrees recorded for the task (fan-out slots or shared).
    async fn task_worktrees(
        &self,
        user_id: &str,
        task_session_id: &str,
    ) -> Result<Vec<TaskWorktreeInfo>, ConversationError>;

    /// Create the task's shared worktree and wait until it is ready.
    /// `reused` is true when a concurrent request created it first.
    async fn provision_task_worktree(
        &self,
        user_id: &str,
        task_session_id: &str,
        repo_path: &str,
        base_ref: Option<&str>,
        title: &str,
    ) -> Result<(TaskWorktreeInfo, bool), ConversationError>;
}

impl ConversationService {
    pub fn with_task_worktree_port(&self, port: std::sync::Arc<dyn TaskWorktreePort>) {
        if let Ok(mut guard) = self.task_worktree_port.write() {
            *guard = Some(port);
        }
    }

    pub(crate) fn task_worktree_port(&self) -> Result<std::sync::Arc<dyn TaskWorktreePort>, ConversationError> {
        self.task_worktree_port
            .read()
            .ok()
            .and_then(|guard| guard.clone())
            .ok_or_else(|| ConversationError::internal("Task worktrees are not configured"))
    }

    /// Create the isolated git worktree of a task on demand.
    pub async fn provision_task_worktree(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<ProvisionTaskWorktreeResponse, ConversationError> {
        self.task_session_repo()?
            .get(user_id, id)
            .await?
            .ok_or_else(|| ConversationError::not_found_reason(format!("Task session '{id}' not found")))?;
        let flow = self
            .task_board_repo()?
            .get_task_flow(user_id, id)
            .await?
            .ok_or_else(|| ConversationError::not_found_reason(format!("Task session '{id}' not found")))?;
        let repo_path = flow
            .repo_path
            .clone()
            .filter(|path| !path.trim().is_empty())
            .ok_or_else(|| {
                ConversationError::bad_request(
                    "WORKTREE_NO_REPOSITORY: the task has no repo_path to create a worktree from",
                )
            })?;
        let port = self.task_worktree_port()?;
        if flow.fanout_group_id.is_some() {
            return Err(ConversationError::Busy {
                reason: "WORKTREE_ALREADY_EXISTS: the task already runs in a worktree".into(),
            });
        }
        let existing = port.task_worktrees(user_id, id).await?;
        if let Some(existing) = existing.first() {
            return Err(ConversationError::Busy {
                reason: format!("WORKTREE_ALREADY_EXISTS: the task already has worktree {}", existing.id),
            });
        }
        if !port.is_git_repository(&repo_path).await? {
            return Err(ConversationError::bad_request(format!(
                "NOT_A_REPOSITORY: '{repo_path}' is not a git repository; a worktree cannot be created"
            )));
        }
        let task = self.get_task_session(user_id, id).await?;
        let (worktree, reused) = port
            .provision_task_worktree(user_id, id, &repo_path, flow.base_ref.as_deref(), &task.title)
            .await?;
        if reused {
            return Err(ConversationError::Busy {
                reason: format!("WORKTREE_ALREADY_EXISTS: the task already has worktree {}", worktree.id),
            });
        }
        tracing::info!(task_session_id = %id, worktree_id = %worktree.id, "task worktree provisioned on demand");
        Ok(ProvisionTaskWorktreeResponse {
            task_session_id: id.to_owned(),
            worktree_mode: stored_worktree_mode(flow.prompt_json.as_deref()),
            worktree,
            task,
        })
    }
}
