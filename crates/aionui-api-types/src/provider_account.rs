//! Unified AI provider account DTOs.
//!
//! Security invariant: these DTOs NEVER carry plaintext API keys, OAuth access
//! tokens, or refresh tokens. API keys are always returned in masked form only.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::CreateProviderRequest;

/// Kind of AI provider account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAccountKind {
    /// System-default CLI login (e.g. `~/.codex`, `~/.claude`, machine-wide `agy`).
    /// Always synthesized per CLI backend; cannot be deleted or renamed.
    CliSystem,
    /// WorkMate-managed isolated CLI home directory under WorkMate's app data dir.
    CliManaged,
    /// API-key account referencing a row in `providers`.
    ApiKey,
}

impl ProviderAccountKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CliSystem => "cli_system",
            Self::CliManaged => "cli_managed",
            Self::ApiKey => "api_key",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "cli_system" => Some(Self::CliSystem),
            "cli_managed" => Some(Self::CliManaged),
            "api_key" => Some(Self::ApiKey),
            _ => None,
        }
    }
}

/// Authentication / configuration state of an AI provider account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAccountAuthState {
    SignedIn,
    SignedOut,
    Authenticating,
    Configured,
    CliNotInstalled,
    Unknown,
    Error,
}

/// How multiple accounts are supported for a provider group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderMultiAccountMode {
    /// Each managed CLI account gets an isolated home/config directory.
    IsolatedHome,
    /// Single login per machine (e.g. Antigravity `agy` using system keychain).
    SingleMachine,
    /// Multiple API keys supported via `providers` rows.
    MultipleKeys,
}

/// One rate-limit / quota window (e.g. 5-hour or weekly window).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderQuotaWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub used_percent: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<i64>,
}

/// Provider-reported quota/usage projection.
///
/// When a provider does not expose quota data, `ProviderAccountView::quota` is
/// `None` (unavailable) rather than fabricated zeros.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderQuotaView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinary_usage_allowed: Option<bool>,
    #[serde(default)]
    pub windows: Vec<ProviderQuotaWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits_balance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits_unlimited: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<i64>,
}

/// Latest connectivity/health probe outcome for an account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccountHealthView {
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<i64>,
}

/// Capabilities exposed by a provider group so UI only renders real actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderCapabilitiesView {
    pub can_add_managed: bool,
    pub can_add_api_key: bool,
    pub can_login: bool,
    pub can_logout: bool,
    pub can_switch: bool,
    pub can_test: bool,
    pub multi_account_mode: ProviderMultiAccountMode,
}

/// Unified read model for a single AI provider account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccountView {
    pub id: String,
    pub provider: String,
    pub kind: ProviderAccountKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    pub label: String,
    pub auth_state: ProviderAccountAuthState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_method: Option<String>,
    /// Masked email (e.g. `a***@example.com`) or masked API key (`sk-…abcd`). Never plaintext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_hint: Option<String>,
    /// Masked API key for `api_key` accounts. Never plaintext.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub masked_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_ref_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_installed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_version: Option<String>,
    #[serde(default)]
    pub models_available: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<ProviderQuotaView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<ProviderAccountHealthView>,
    pub is_active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<i64>,
    #[serde(default)]
    pub warnings: Vec<String>,
    /// Honest list of actions currently supported for this specific account.
    #[serde(default)]
    pub supported_actions: Vec<String>,
}

/// Accounts grouped by canonical provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderGroupView {
    pub provider: String,
    pub display_name: String,
    pub accounts: Vec<ProviderAccountView>,
    pub capabilities: ProviderCapabilitiesView,
    /// Opt-in policy: when `true`, confirmed 100% quota exhaustion on the active
    /// account automatically fails over to the next healthy logged-in account.
    /// Defaults to `false`.
    #[serde(default)]
    pub auto_switch_on_quota_exhausted: bool,
}

/// Response for `GET /api/provider-accounts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccountsListResponse {
    pub groups: Vec<ProviderGroupView>,
    /// Map from selection key (backend or provider) to active account ID.
    pub active_selections: HashMap<String, String>,
    /// Explicit runtime precedence notes (e.g. Claude managed account vs cc-switch).
    #[serde(default)]
    pub priority_notes: Vec<String>,
}

/// Request for `POST /api/provider-accounts`.
#[derive(Debug, Clone, Deserialize)]
pub struct CreateProviderAccountRequest {
    pub provider: String,
    pub kind: ProviderAccountKind,
    #[serde(default)]
    pub backend: Option<String>,
    pub label: String,
    /// Existing `providers.id` to link when `kind == api_key`.
    #[serde(default)]
    pub provider_ref_id: Option<String>,
    /// Optional inline provider creation payload when `kind == api_key` and `provider_ref_id` is omitted.
    #[serde(default)]
    pub api_key_config: Option<CreateProviderRequest>,
}

/// Request for `PATCH /api/provider-accounts/{id}`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateProviderAccountRequest {
    pub label: String,
}

/// Request for `PATCH /api/provider-accounts/providers/{provider}/policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProviderAccountPolicyRequest {
    pub auto_switch_on_quota_exhausted: bool,
}

/// Response for `PATCH /api/provider-accounts/providers/{provider}/policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccountPolicyView {
    pub provider: String,
    pub auto_switch_on_quota_exhausted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

/// Response for `POST /api/provider-accounts/{id}/activate`.
///
/// Flattens `ProviderAccountView` so existing clients reading account fields
/// directly from `data` remain 100% backward-compatible, while newer clients
/// can inspect `restart_required_session_ids` and `restart_required_session_count`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivateProviderAccountResponse {
    #[serde(flatten)]
    pub account: ProviderAccountView,
    #[serde(default)]
    pub restart_required_session_ids: Vec<String>,
    #[serde(default)]
    pub restart_required_session_count: usize,
}

/// Query params for `DELETE /api/provider-accounts/{id}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct DeleteProviderAccountQuery {
    /// For `api_key` accounts: if `true`, also delete the underlying `providers` row.
    /// Defaults to `false` (only removes the account link).
    #[serde(default)]
    pub delete_provider: bool,
}

/// Response for `POST /api/provider-accounts/{id}/login`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderAccountLoginResponse {
    pub account_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_code: Option<String>,
    pub status: String,
}

/// Request for `POST /api/provider-accounts/{id}/test`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TestProviderAccountRequest {
    /// Optional model ID override for API-key health checks.
    #[serde(default)]
    pub model: Option<String>,
}

/// Response for `POST /api/provider-accounts/{id}/test`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestProviderAccountResponse {
    pub account_id: String,
    pub ok: bool,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// Masks an API key so plaintext secrets never cross the `/api/provider-accounts` API.
///
/// Examples:
/// - `""` -> `None`
/// - `"sk-proj-1234567890abcdef"` -> `Some("sk-…cdef")`
/// - `"short"` -> `Some("••••")`
pub fn mask_api_key(key: &str) -> Option<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return None;
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return Some("••••".to_owned());
    }
    let prefix: String = chars.iter().take(3).collect();
    let suffix: String = chars.iter().rev().take(4).rev().collect();
    Some(format!("{prefix}…{suffix}"))
}

/// Masks an email address for UI identity display (e.g. `alice@example.com` -> `a***@example.com`).
pub fn mask_email(email: &str) -> Option<String> {
    let trimmed = email.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Some((local, domain)) = trimmed.split_once('@') else {
        let chars: Vec<char> = trimmed.chars().collect();
        if chars.len() <= 2 {
            return Some("***".to_owned());
        }
        return Some(format!("{}***", chars[0]));
    };
    let mut local_chars = local.chars();
    let first = local_chars.next().unwrap_or('*');
    Some(format!("{first}***@{domain}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mask_api_key_hides_secret_middle() {
        assert_eq!(mask_api_key(""), None);
        assert_eq!(mask_api_key("   "), None);
        assert_eq!(mask_api_key("short"), Some("••••".to_owned()));
        assert_eq!(mask_api_key("12345678"), Some("••••".to_owned()));
        let masked = mask_api_key("sk-proj-supersecret-9876").unwrap();
        assert_eq!(masked, "sk-…9876");
        assert!(!masked.contains("supersecret"));
    }

    #[test]
    fn mask_email_preserves_domain_only() {
        assert_eq!(mask_email(""), None);
        assert_eq!(mask_email("alice@example.com"), Some("a***@example.com".to_owned()));
        assert_eq!(mask_email("x@y.io"), Some("x***@y.io".to_owned()));
    }
}
