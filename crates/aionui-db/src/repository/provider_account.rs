use aionui_common::TimestampMs;

use crate::error::DbError;
use crate::models::{AiProviderAccount, AiProviderAccountPolicy, AiProviderAccountSelection};

/// Data access abstraction for `ai_provider_accounts` and `ai_provider_account_selection`.
#[async_trait::async_trait]
pub trait IProviderAccountRepository: Send + Sync {
    /// Lists all persisted provider accounts for a user, ordered by creation time ascending.
    async fn list(&self, user_id: &str) -> Result<Vec<AiProviderAccount>, DbError>;

    /// Finds a persisted provider account by ID for a user.
    async fn find_by_id(&self, user_id: &str, id: &str) -> Result<Option<AiProviderAccount>, DbError>;

    /// Finds a persisted API-key account linked to a `providers.id` for a user.
    async fn find_by_provider_ref(
        &self,
        user_id: &str,
        provider_ref_id: &str,
    ) -> Result<Option<AiProviderAccount>, DbError>;

    /// Creates a new provider account row and returns it.
    async fn create(&self, params: CreateProviderAccountParams<'_>) -> Result<AiProviderAccount, DbError>;

    /// Updates the display label of a provider account. Returns `DbError::NotFound` if missing.
    async fn update_label(&self, user_id: &str, id: &str, label: &str) -> Result<AiProviderAccount, DbError>;

    /// Updates cached non-secret status JSON and check timestamp.
    async fn update_cached_status(
        &self,
        user_id: &str,
        id: &str,
        last_status: Option<&str>,
        last_checked_at: Option<TimestampMs>,
    ) -> Result<(), DbError>;

    /// Deletes a provider account row. Returns `DbError::NotFound` if missing.
    async fn delete(&self, user_id: &str, id: &str) -> Result<(), DbError>;

    /// Lists all active account selections for a user.
    async fn list_selections(&self, user_id: &str) -> Result<Vec<AiProviderAccountSelection>, DbError>;

    /// Gets the active account selection for a specific backend/provider key.
    async fn get_selection(&self, user_id: &str, backend: &str) -> Result<Option<AiProviderAccountSelection>, DbError>;

    /// Sets (upserts) the active account selection for a backend/provider key.
    async fn set_selection(
        &self,
        user_id: &str,
        backend: &str,
        account_id: &str,
    ) -> Result<AiProviderAccountSelection, DbError>;

    /// Clears the active account selection for a backend/provider key (reverting to system default).
    async fn clear_selection(&self, user_id: &str, backend: &str) -> Result<(), DbError>;

    /// Clears any active account selections pointing at `account_id` for a user.
    async fn clear_selections_for_account(&self, user_id: &str, account_id: &str) -> Result<u64, DbError>;

    /// List all per-provider failover policies for a user.
    async fn list_policies(&self, user_id: &str) -> Result<Vec<AiProviderAccountPolicy>, DbError>;

    /// Get the failover policy for a specific user and canonical provider.
    async fn get_policy(&self, user_id: &str, provider: &str) -> Result<Option<AiProviderAccountPolicy>, DbError>;

    /// Upsert the failover policy for a specific user and canonical provider.
    async fn upsert_policy(
        &self,
        user_id: &str,
        provider: &str,
        auto_switch_on_quota_exhausted: bool,
    ) -> Result<AiProviderAccountPolicy, DbError>;
}

/// Parameters for creating a new persisted provider account.
#[derive(Debug)]
pub struct CreateProviderAccountParams<'a> {
    pub id: Option<&'a str>,
    pub user_id: &'a str,
    pub provider: &'a str,
    pub kind: &'a str,
    pub backend: Option<&'a str>,
    pub label: &'a str,
    pub provider_ref_id: Option<&'a str>,
    pub home_dir: Option<&'a str>,
    pub last_status: Option<&'a str>,
    pub last_checked_at: Option<TimestampMs>,
}
