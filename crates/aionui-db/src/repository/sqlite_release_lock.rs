use aionui_common::TimestampMs;
use async_trait::async_trait;
use sqlx::SqlitePool;

use crate::error::DbError;
use crate::repository::diagnostics_sanitizer::sanitize_credential_text;
use crate::repository::release_lock::{IReleaseLockRepository, NewReleaseLockEvent, ReleaseLockEventRow};

const COLUMNS: &str = "id, user_id, conversation_id, task_session_id, team_id, backend, action_kind,      command_digest, matched_rule, decision, approval_request_id, user_message_id, created_at, decided_at";

#[derive(Clone)]
pub struct SqliteReleaseLockRepository {
    pool: SqlitePool,
}

impl SqliteReleaseLockRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl IReleaseLockRepository for SqliteReleaseLockRepository {
    async fn insert(&self, event: &NewReleaseLockEvent<'_>) -> Result<ReleaseLockEventRow, DbError> {
        let sanitized_rule = sanitize_credential_text(event.matched_rule);
        let sanitized_digest = sanitize_credential_text(event.command_digest);
        let row: ReleaseLockEventRow = sqlx::query_as(&format!(
            "INSERT INTO release_lock_events ({COLUMNS})              VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)              RETURNING {COLUMNS}"
        ))
        .bind(event.id)
        .bind(event.user_id)
        .bind(event.conversation_id)
        .bind(event.task_session_id)
        .bind(event.team_id)
        .bind(event.backend)
        .bind(event.action_kind)
        .bind(&sanitized_digest)
        .bind(&sanitized_rule)
        .bind(event.decision)
        .bind(event.approval_request_id)
        .bind(event.user_message_id)
        .bind(event.created_at)
        .bind(event.decided_at)
        .fetch_one(&self.pool)
        .await?;
        Ok(row)
    }

    async fn list_for_conversation(
        &self,
        user_id: &str,
        conversation_id: &str,
        limit: i64,
    ) -> Result<Vec<ReleaseLockEventRow>, DbError> {
        let limit = limit.clamp(1, 100);
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM release_lock_events              WHERE user_id = ? AND conversation_id = ?              ORDER BY created_at DESC, id DESC LIMIT ?"
        ))
        .bind(user_id)
        .bind(conversation_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    async fn list_for_task(
        &self,
        user_id: &str,
        task_session_id: &str,
        limit: i64,
    ) -> Result<Vec<ReleaseLockEventRow>, DbError> {
        let limit = limit.clamp(1, 100);
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM release_lock_events              WHERE user_id = ? AND task_session_id = ?              ORDER BY created_at DESC, id DESC LIMIT ?"
        ))
        .bind(user_id)
        .bind(task_session_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?)
    }

    async fn find_by_approval_request(
        &self,
        user_id: &str,
        approval_request_id: &str,
    ) -> Result<Option<ReleaseLockEventRow>, DbError> {
        Ok(sqlx::query_as(&format!(
            "SELECT {COLUMNS} FROM release_lock_events              WHERE user_id = ? AND approval_request_id = ?              ORDER BY created_at DESC LIMIT 1"
        ))
        .bind(user_id)
        .bind(approval_request_id)
        .fetch_optional(&self.pool)
        .await?)
    }

    async fn update_decision(
        &self,
        user_id: &str,
        id: &str,
        decision: &str,
        decided_at: TimestampMs,
    ) -> Result<bool, DbError> {
        let res = sqlx::query(
            "UPDATE release_lock_events SET decision = ?, decided_at = ?              WHERE user_id = ? AND id = ?",
        )
        .bind(decision)
        .bind(decided_at)
        .bind(user_id)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() == 1)
    }

    async fn has_pending_block_for_task(&self, user_id: &str, task_session_id: &str) -> Result<bool, DbError> {
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM release_lock_events              WHERE user_id = ? AND task_session_id = ? AND decision = 'blocked' AND decided_at IS NULL              LIMIT 1",
        )
        .bind(user_id)
        .bind(task_session_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(exists.is_some())
    }
}
