use aionui_common::TimestampMs;
use serde::{Deserialize, Serialize};

/// Row mapping for the `ai_provider_accounts` table.
///
/// Never stores plaintext OAuth tokens or API keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct AiProviderAccount {
    pub id: String,
    pub user_id: String,
    /// Canonical provider id: `openai`, `anthropic`, `xai`, `google_antigravity`, `gemini`, etc.
    pub provider: String,
    /// Account kind: `cli_system`, `cli_managed`, or `api_key`.
    pub kind: String,
    /// CLI backend identifier (`codex`, `claude`, `antigravity`, `grok`, `gemini`) when applicable.
    pub backend: Option<String>,
    pub label: String,
    /// Foreign key to `providers.id` for `api_key` accounts.
    pub provider_ref_id: Option<String>,
    /// Isolated managed home directory for `cli_managed` accounts (inside WorkMate data_dir).
    pub home_dir: Option<String>,
    /// Non-secret cached status/plan/email/quota JSON snapshot.
    pub last_status: Option<String>,
    pub last_checked_at: Option<TimestampMs>,
    pub created_at: TimestampMs,
    pub updated_at: TimestampMs,
}

/// Row mapping for the `ai_provider_account_selection` table.
///
/// Maps `(user_id, backend)` to the active `account_id`. Absence of a row
/// means the backend uses its system default account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow)]
pub struct AiProviderAccountSelection {
    pub user_id: String,
    pub backend: String,
    pub account_id: String,
    pub updated_at: TimestampMs,
}

/// Row mapping for the `ai_provider_account_policies` table.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct AiProviderAccountPolicy {
    pub user_id: String,
    pub provider: String,
    pub auto_switch_on_quota_exhausted: bool,
    pub updated_at: TimestampMs,
}
