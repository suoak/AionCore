//! Release lock event repository (migration 089).

use aionui_common::TimestampMs;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use crate::error::DbError;

#[derive(Debug, Clone, Serialize, Deserialize, FromRow, PartialEq, Eq)]
pub struct ReleaseLockEventRow {
    pub id: String,
    pub user_id: String,
    pub conversation_id: String,
    pub task_session_id: Option<String>,
    pub team_id: Option<String>,
    pub backend: String,
    pub action_kind: String,
    pub command_digest: String,
    pub matched_rule: String,
    pub decision: String,
    pub approval_request_id: Option<String>,
    pub user_message_id: Option<String>,
    pub created_at: TimestampMs,
    pub decided_at: Option<TimestampMs>,
}

#[derive(Debug, Clone)]
pub struct NewReleaseLockEvent<'a> {
    pub id: &'a str,
    pub user_id: &'a str,
    pub conversation_id: &'a str,
    pub task_session_id: Option<&'a str>,
    pub team_id: Option<&'a str>,
    pub backend: &'a str,
    pub action_kind: &'a str,
    pub command_digest: &'a str,
    pub matched_rule: &'a str,
    pub decision: &'a str,
    pub approval_request_id: Option<&'a str>,
    pub user_message_id: Option<&'a str>,
    pub created_at: TimestampMs,
    pub decided_at: Option<TimestampMs>,
}

#[async_trait]
pub trait IReleaseLockRepository: Send + Sync {
    async fn insert(&self, event: &NewReleaseLockEvent<'_>) -> Result<ReleaseLockEventRow, DbError>;
    async fn list_for_conversation(
        &self,
        user_id: &str,
        conversation_id: &str,
        limit: i64,
    ) -> Result<Vec<ReleaseLockEventRow>, DbError>;
    async fn list_for_task(
        &self,
        user_id: &str,
        task_session_id: &str,
        limit: i64,
    ) -> Result<Vec<ReleaseLockEventRow>, DbError>;
    async fn find_by_approval_request(
        &self,
        user_id: &str,
        approval_request_id: &str,
    ) -> Result<Option<ReleaseLockEventRow>, DbError>;
    async fn update_decision(
        &self,
        user_id: &str,
        id: &str,
        decision: &str,
        decided_at: TimestampMs,
    ) -> Result<bool, DbError>;
    async fn has_pending_block_for_task(&self, user_id: &str, task_session_id: &str) -> Result<bool, DbError>;
}
