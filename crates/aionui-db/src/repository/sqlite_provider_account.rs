use aionui_common::TimestampMs;
use sqlx::SqlitePool;

use crate::error::DbError;
use crate::models::{AiProviderAccount, AiProviderAccountPolicy, AiProviderAccountSelection};
use crate::repository::provider_account::{CreateProviderAccountParams, IProviderAccountRepository};

/// SQLite-backed implementation of [`IProviderAccountRepository`].
#[derive(Clone, Debug)]
pub struct SqliteProviderAccountRepository {
    pool: SqlitePool,
}

impl SqliteProviderAccountRepository {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl IProviderAccountRepository for SqliteProviderAccountRepository {
    async fn list(&self, user_id: &str) -> Result<Vec<AiProviderAccount>, DbError> {
        let rows = sqlx::query_as::<_, AiProviderAccount>(
            "SELECT * FROM ai_provider_accounts WHERE user_id = ? ORDER BY created_at ASC, id ASC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows)
    }

    async fn find_by_id(&self, user_id: &str, id: &str) -> Result<Option<AiProviderAccount>, DbError> {
        let row =
            sqlx::query_as::<_, AiProviderAccount>("SELECT * FROM ai_provider_accounts WHERE user_id = ? AND id = ?")
                .bind(user_id)
                .bind(id)
                .fetch_optional(&self.pool)
                .await?;

        Ok(row)
    }

    async fn find_by_provider_ref(
        &self,
        user_id: &str,
        provider_ref_id: &str,
    ) -> Result<Option<AiProviderAccount>, DbError> {
        let row = sqlx::query_as::<_, AiProviderAccount>(
            "SELECT * FROM ai_provider_accounts WHERE user_id = ? AND provider_ref_id = ?",
        )
        .bind(user_id)
        .bind(provider_ref_id)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row)
    }

    async fn create(&self, params: CreateProviderAccountParams<'_>) -> Result<AiProviderAccount, DbError> {
        let id = params
            .id
            .map(String::from)
            .unwrap_or_else(|| aionui_common::generate_prefixed_id("acct"));
        let now = aionui_common::now_ms();

        sqlx::query(
            "INSERT INTO ai_provider_accounts                 (id, user_id, provider, kind, backend, label, provider_ref_id, home_dir,                  last_status, last_checked_at, created_at, updated_at)              VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(params.user_id)
        .bind(params.provider)
        .bind(params.kind)
        .bind(params.backend)
        .bind(params.label)
        .bind(params.provider_ref_id)
        .bind(params.home_dir)
        .bind(params.last_status)
        .bind(params.last_checked_at)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db_err) if crate::message_indicates_unique_violation(db_err.message()) => {
                DbError::Conflict(format!("Provider account conflict for id '{id}'"))
            }
            _ => DbError::Query(e),
        })?;

        Ok(AiProviderAccount {
            id,
            user_id: params.user_id.to_string(),
            provider: params.provider.to_string(),
            kind: params.kind.to_string(),
            backend: params.backend.map(String::from),
            label: params.label.to_string(),
            provider_ref_id: params.provider_ref_id.map(String::from),
            home_dir: params.home_dir.map(String::from),
            last_status: params.last_status.map(String::from),
            last_checked_at: params.last_checked_at,
            created_at: now,
            updated_at: now,
        })
    }

    async fn update_label(&self, user_id: &str, id: &str, label: &str) -> Result<AiProviderAccount, DbError> {
        let now = aionui_common::now_ms();
        let res = sqlx::query("UPDATE ai_provider_accounts SET label = ?, updated_at = ? WHERE user_id = ? AND id = ?")
            .bind(label)
            .bind(now)
            .bind(user_id)
            .bind(id)
            .execute(&self.pool)
            .await?;

        if res.rows_affected() == 0 {
            return Err(DbError::NotFound(format!("Provider account '{id}' not found")));
        }

        self.find_by_id(user_id, id)
            .await?
            .ok_or_else(|| DbError::NotFound(format!("Provider account '{id}' not found")))
    }

    async fn update_cached_status(
        &self,
        user_id: &str,
        id: &str,
        last_status: Option<&str>,
        last_checked_at: Option<TimestampMs>,
    ) -> Result<(), DbError> {
        let now = aionui_common::now_ms();
        let res = sqlx::query(
            "UPDATE ai_provider_accounts              SET last_status = ?, last_checked_at = ?, updated_at = ?              WHERE user_id = ? AND id = ?",
        )
        .bind(last_status)
        .bind(last_checked_at)
        .bind(now)
        .bind(user_id)
        .bind(id)
        .execute(&self.pool)
        .await?;

        if res.rows_affected() == 0 {
            return Err(DbError::NotFound(format!("Provider account '{id}' not found")));
        }

        Ok(())
    }

    async fn delete(&self, user_id: &str, id: &str) -> Result<(), DbError> {
        let res = sqlx::query("DELETE FROM ai_provider_accounts WHERE user_id = ? AND id = ?")
            .bind(user_id)
            .bind(id)
            .execute(&self.pool)
            .await?;

        if res.rows_affected() == 0 {
            return Err(DbError::NotFound(format!("Provider account '{id}' not found")));
        }

        Ok(())
    }

    async fn list_selections(&self, user_id: &str) -> Result<Vec<AiProviderAccountSelection>, DbError> {
        let rows = sqlx::query_as::<_, AiProviderAccountSelection>(
            "SELECT * FROM ai_provider_account_selection WHERE user_id = ? ORDER BY backend ASC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows)
    }

    async fn get_selection(&self, user_id: &str, backend: &str) -> Result<Option<AiProviderAccountSelection>, DbError> {
        let row = sqlx::query_as::<_, AiProviderAccountSelection>(
            "SELECT * FROM ai_provider_account_selection WHERE user_id = ? AND backend = ?",
        )
        .bind(user_id)
        .bind(backend)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row)
    }

    async fn set_selection(
        &self,
        user_id: &str,
        backend: &str,
        account_id: &str,
    ) -> Result<AiProviderAccountSelection, DbError> {
        let now = aionui_common::now_ms();
        sqlx::query(
            "INSERT INTO ai_provider_account_selection (user_id, backend, account_id, updated_at)              VALUES (?, ?, ?, ?)              ON CONFLICT(user_id, backend) DO UPDATE SET account_id = excluded.account_id, updated_at = excluded.updated_at",
        )
        .bind(user_id)
        .bind(backend)
        .bind(account_id)
        .bind(now)
        .execute(&self.pool)
        .await?;

        Ok(AiProviderAccountSelection {
            user_id: user_id.to_string(),
            backend: backend.to_string(),
            account_id: account_id.to_string(),
            updated_at: now,
        })
    }

    async fn clear_selection(&self, user_id: &str, backend: &str) -> Result<(), DbError> {
        sqlx::query("DELETE FROM ai_provider_account_selection WHERE user_id = ? AND backend = ?")
            .bind(user_id)
            .bind(backend)
            .execute(&self.pool)
            .await?;

        Ok(())
    }

    async fn clear_selections_for_account(&self, user_id: &str, account_id: &str) -> Result<u64, DbError> {
        let res = sqlx::query("DELETE FROM ai_provider_account_selection WHERE user_id = ? AND account_id = ?")
            .bind(user_id)
            .bind(account_id)
            .execute(&self.pool)
            .await?;

        Ok(res.rows_affected())
    }

    async fn list_policies(&self, user_id: &str) -> Result<Vec<AiProviderAccountPolicy>, DbError> {
        let rows = sqlx::query_as::<_, AiProviderAccountPolicy>(
            "SELECT user_id, provider, auto_switch_on_quota_exhausted, updated_at
             FROM ai_provider_account_policies
             WHERE user_id = ?
             ORDER BY provider ASC",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows)
    }

    async fn get_policy(&self, user_id: &str, provider: &str) -> Result<Option<AiProviderAccountPolicy>, DbError> {
        let row = sqlx::query_as::<_, AiProviderAccountPolicy>(
            "SELECT user_id, provider, auto_switch_on_quota_exhausted, updated_at
             FROM ai_provider_account_policies
             WHERE user_id = ? AND provider = ?",
        )
        .bind(user_id)
        .bind(provider)
        .fetch_optional(&self.pool)
        .await?;

        Ok(row)
    }

    async fn upsert_policy(
        &self,
        user_id: &str,
        provider: &str,
        auto_switch_on_quota_exhausted: bool,
    ) -> Result<AiProviderAccountPolicy, DbError> {
        let now = aionui_common::now_ms();
        let flag: i64 = i64::from(auto_switch_on_quota_exhausted);
        sqlx::query(
            "INSERT INTO ai_provider_account_policies (user_id, provider, auto_switch_on_quota_exhausted, updated_at)
             VALUES (?, ?, ?, ?)
             ON CONFLICT(user_id, provider) DO UPDATE SET
                 auto_switch_on_quota_exhausted = excluded.auto_switch_on_quota_exhausted,
                 updated_at = excluded.updated_at",
        )
        .bind(user_id)
        .bind(provider)
        .bind(flag)
        .bind(now)
        .execute(&self.pool)
        .await?;

        Ok(AiProviderAccountPolicy {
            user_id: user_id.to_string(),
            provider: provider.to_string(),
            auto_switch_on_quota_exhausted,
            updated_at: now,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CreateProviderParams;
    use crate::database::init_database_memory;
    use crate::repository::{IProviderRepository, SqliteProviderRepository};

    #[tokio::test]
    async fn crud_and_selection_lifecycle() {
        let db = init_database_memory().await.expect("in-memory db");
        let repo = SqliteProviderAccountRepository::new(db.pool().clone());

        let created = repo
            .create(CreateProviderAccountParams {
                id: None,
                user_id: "user-1",
                provider: "openai",
                kind: "cli_managed",
                backend: Some("codex"),
                label: "Work Codex",
                provider_ref_id: None,
                home_dir: Some("/tmp/data/provider-accounts/acct_1"),
                last_status: None,
                last_checked_at: None,
            })
            .await
            .expect("create account");

        assert!(created.id.starts_with("acct_"));
        assert_eq!(created.label, "Work Codex");

        // User isolation: user-2 cannot see user-1's account.
        assert!(repo.list("user-2").await.unwrap().is_empty());
        assert!(repo.find_by_id("user-2", &created.id).await.unwrap().is_none());

        // Rename
        let renamed = repo
            .update_label("user-1", &created.id, "Personal Codex")
            .await
            .expect("rename");
        assert_eq!(renamed.label, "Personal Codex");

        // Cached status
        repo.update_cached_status("user-1", &created.id, Some(r#"{"plan":"pro"}"#), Some(12345))
            .await
            .expect("update status");
        let fetched = repo.find_by_id("user-1", &created.id).await.unwrap().unwrap();
        assert_eq!(fetched.last_status.as_deref(), Some(r#"{"plan":"pro"}"#));
        assert_eq!(fetched.last_checked_at, Some(12345));

        // Selection upsert & switch
        let sel = repo.set_selection("user-1", "codex", &created.id).await.unwrap();
        assert_eq!(sel.account_id, created.id);
        assert_eq!(
            repo.get_selection("user-1", "codex").await.unwrap().unwrap().account_id,
            created.id
        );

        let cleared = repo.clear_selections_for_account("user-1", &created.id).await.unwrap();
        assert_eq!(cleared, 1);
        assert!(repo.get_selection("user-1", "codex").await.unwrap().is_none());

        // Delete
        repo.delete("user-1", &created.id).await.unwrap();
        assert!(repo.find_by_id("user-1", &created.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn api_key_account_cascades_on_provider_delete() {
        let db = init_database_memory().await.expect("in-memory db");
        let prov_repo = SqliteProviderRepository::new(db.pool().clone());
        let acct_repo = SqliteProviderAccountRepository::new(db.pool().clone());

        let provider = prov_repo
            .create(CreateProviderParams {
                id: None,
                user_id: "user-1",
                platform: "xai",
                name: "xAI Team Key",
                base_url: "https://api.x.ai/v1",
                api_key_encrypted: "enc:secret",
                models: r#"["grok-3"]"#,
                enabled: true,
                capabilities: "[]",
                context_limit: None,
                model_protocols: None,
                model_enabled: None,
                model_health: None,
                model_settings: "{}",
                bedrock_config: None,
                is_full_url: false,
            })
            .await
            .expect("create provider");

        let acct = acct_repo
            .create(CreateProviderAccountParams {
                id: None,
                user_id: "user-1",
                provider: "xai",
                kind: "api_key",
                backend: None,
                label: "Grok API",
                provider_ref_id: Some(&provider.id),
                home_dir: None,
                last_status: None,
                last_checked_at: None,
            })
            .await
            .expect("create api key account");

        // Duplicate link to the same provider_ref_id for the same user fails with Conflict.
        let dup = acct_repo
            .create(CreateProviderAccountParams {
                id: None,
                user_id: "user-1",
                provider: "xai",
                kind: "api_key",
                backend: None,
                label: "Dup",
                provider_ref_id: Some(&provider.id),
                home_dir: None,
                last_status: None,
                last_checked_at: None,
            })
            .await;
        assert!(matches!(dup, Err(DbError::Conflict(_))));

        assert!(
            acct_repo
                .find_by_provider_ref("user-1", &provider.id)
                .await
                .unwrap()
                .is_some()
        );

        // Deleting the underlying provider row cascades to ai_provider_accounts.
        prov_repo.delete("user-1", &provider.id).await.unwrap();
        assert!(acct_repo.find_by_id("user-1", &acct.id).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn policy_migration_defaults_and_crud_isolation() {
        let db = init_database_memory().await.expect("in-memory db");
        let repo = SqliteProviderAccountRepository::new(db.pool().clone());

        // Initially absent (default opt-in false).
        assert!(repo.get_policy("user-1", "openai").await.unwrap().is_none());
        assert!(repo.list_policies("user-1").await.unwrap().is_empty());

        // Upsert enabled for user-1/openai.
        let enabled = repo.upsert_policy("user-1", "openai", true).await.unwrap();
        assert_eq!(enabled.user_id, "user-1");
        assert_eq!(enabled.provider, "openai");
        assert!(enabled.auto_switch_on_quota_exhausted);

        let fetched = repo.get_policy("user-1", "openai").await.unwrap().unwrap();
        assert!(fetched.auto_switch_on_quota_exhausted);

        // User isolation: user-2 does not inherit user-1 policy.
        assert!(repo.get_policy("user-2", "openai").await.unwrap().is_none());
        assert!(repo.list_policies("user-2").await.unwrap().is_empty());

        // Upsert toggles cleanly back to false and supports multiple providers.
        let _ = repo.upsert_policy("user-1", "anthropic", true).await.unwrap();
        let disabled = repo.upsert_policy("user-1", "openai", false).await.unwrap();
        assert!(!disabled.auto_switch_on_quota_exhausted);

        let all = repo.list_policies("user-1").await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].provider, "anthropic");
        assert!(all[0].auto_switch_on_quota_exhausted);
        assert_eq!(all[1].provider, "openai");
        assert!(!all[1].auto_switch_on_quota_exhausted);
    }
}
