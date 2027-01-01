//! Leader proactive compaction reads the context usage Core persists per
//! conversation from `acp_session.session_config.runtime.context_usage`.
//! aionrs conversations own no `acp_session` row, so their latest real usage
//! is kept on the conversation row (`conversations.extra.context_usage`) by
//! the stream relay instead.
//!
//! This read-only wrapper sits in front of the ACP session repository for the
//! team usage port only: when the ACP runtime state carries no context usage,
//! it falls back to the aionrs snapshot on the conversation row. Every other
//! operation is delegated unchanged, and no other repository consumer sees the
//! fallback.

use std::sync::Arc;

use aionui_db::{
    CreateAcpSessionParams, DbError, IAcpSessionRepository, IConversationRepository, PersistedSessionState,
    SaveRuntimeStateParams, models::AcpSessionRow,
};

pub(crate) struct AionrsAwareAcpSessionRepository {
    inner: Arc<dyn IAcpSessionRepository>,
    conversations: Arc<dyn IConversationRepository>,
}

impl AionrsAwareAcpSessionRepository {
    pub(crate) fn new(inner: Arc<dyn IAcpSessionRepository>, conversations: Arc<dyn IConversationRepository>) -> Self {
        Self { inner, conversations }
    }
}

#[async_trait::async_trait]
impl IAcpSessionRepository for AionrsAwareAcpSessionRepository {
    async fn get_for_user(&self, user_id: &str, conversation_id: &str) -> Result<Option<AcpSessionRow>, DbError> {
        self.inner.get_for_user(user_id, conversation_id).await
    }

    async fn create(&self, params: &CreateAcpSessionParams<'_>) -> Result<AcpSessionRow, DbError> {
        self.inner.create(params).await
    }

    async fn update_session_id_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        session_id: &str,
    ) -> Result<bool, DbError> {
        self.inner
            .update_session_id_for_user(user_id, conversation_id, session_id)
            .await
    }

    async fn clear_session_id_for_user(&self, user_id: &str, conversation_id: &str) -> Result<bool, DbError> {
        self.inner.clear_session_id_for_user(user_id, conversation_id).await
    }

    async fn delete_for_user(&self, user_id: &str, conversation_id: &str) -> Result<bool, DbError> {
        self.inner.delete_for_user(user_id, conversation_id).await
    }

    async fn load_runtime_state_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
    ) -> Result<Option<PersistedSessionState>, DbError> {
        let state = self.inner.load_runtime_state_for_user(user_id, conversation_id).await?;
        if state.as_ref().is_some_and(|state| state.context_usage_json.is_some()) {
            return Ok(state);
        }
        let aionrs_usage =
            aionui_conversation::load_aionrs_context_usage(self.conversations.as_ref(), user_id, conversation_id)
                .await
                .map_err(|error| DbError::Init(format!("aionrs context usage read failed: {error}")))?;
        let Some(usage) = aionrs_usage else {
            return Ok(state);
        };
        let mut state = state.unwrap_or_default();
        state.context_usage_json = Some(usage.to_string());
        Ok(Some(state))
    }

    async fn save_runtime_state_for_user(
        &self,
        user_id: &str,
        conversation_id: &str,
        params: &SaveRuntimeStateParams<'_>,
    ) -> Result<bool, DbError> {
        self.inner
            .save_runtime_state_for_user(user_id, conversation_id, params)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_common::now_ms;
    use aionui_db::{
        ConversationRowUpdate, SqliteAcpSessionRepository, SqliteConversationRepository, init_database_memory,
        models::ConversationRow,
    };
    use serde_json::json;

    const USER: &str = "system_default_user";

    async fn conversation(repo: &SqliteConversationRepository, id: &str, kind: &str) {
        let now = now_ms();
        repo.create(&ConversationRow {
            id: id.into(),
            user_id: USER.into(),
            name: id.into(),
            r#type: kind.into(),
            extra: "{}".into(),
            model: None,
            status: Some("finished".into()),
            source: None,
            channel_chat_id: None,
            pinned: false,
            pinned_at: None,
            created_at: now,
            updated_at: now,
            project_id: None,
            folder_id: None,
            name_source: None,
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn leader_usage_port_reads_persisted_aionrs_usage() {
        let db = init_database_memory().await.unwrap();
        let conversations = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        let acp: Arc<dyn IAcpSessionRepository> = Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
        let repo = AionrsAwareAcpSessionRepository::new(acp.clone(), conversations.clone());

        conversation(&conversations, "leader-aionrs", "aionrs").await;
        // No usage yet: nothing is invented.
        assert!(
            repo.load_runtime_state_for_user(USER, "leader-aionrs")
                .await
                .unwrap()
                .is_none()
        );

        conversations
            .update(
                USER,
                "leader-aionrs",
                &ConversationRowUpdate {
                    extra: Some(json!({ "context_usage": { "used": 170_000, "size": 200_000 } }).to_string()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let state = repo
            .load_runtime_state_for_user(USER, "leader-aionrs")
            .await
            .unwrap()
            .expect("aionrs usage is visible to the leader usage port");
        let usage: serde_json::Value = serde_json::from_str(state.context_usage_json.as_deref().unwrap()).unwrap();
        // Same `{used, size}` shape the leader's proactive compaction parses.
        assert_eq!(usage["used"], 170_000);
        assert_eq!(usage["size"], 200_000);

        // Other users cannot read it.
        assert!(
            repo.load_runtime_state_for_user("someone-else", "leader-aionrs")
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn acp_runtime_usage_keeps_priority() {
        let db = init_database_memory().await.unwrap();
        let conversations = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
        let acp: Arc<dyn IAcpSessionRepository> = Arc::new(SqliteAcpSessionRepository::new(db.pool().clone()));
        let repo = AionrsAwareAcpSessionRepository::new(acp.clone(), conversations.clone());
        conversation(&conversations, "conv-acp", "acp").await;
        acp.create(&CreateAcpSessionParams {
            user_id: USER,
            conversation_id: "conv-acp",
            agent_source: "builtin",
            agent_id: "builtin-claude",
        })
        .await
        .unwrap();
        let usage = json!({ "used": 10, "size": 100 }).to_string();
        acp.save_runtime_state_for_user(
            USER,
            "conv-acp",
            &SaveRuntimeStateParams {
                context_usage_json: Some(Some(&usage)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let state = repo
            .load_runtime_state_for_user(USER, "conv-acp")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(state.context_usage_json.as_deref(), Some(usage.as_str()));
    }
}
