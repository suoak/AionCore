//! Unified AI provider account service and adapter trait (Core PR 1).
//!
//! Aggregates:
//! - Synthesized system-default CLI accounts (sys:codex, sys:claude,
//!   sys:antigravity, sys:grok)
//! - Persisted WorkMate-managed CLI accounts (ai_provider_accounts rows with
//!   kind = 'cli_managed' and an isolated home dir inside <data_dir>/provider-accounts/<id>)
//! - API-key accounts backed by providers rows (either linked via
//!   ai_provider_accounts.provider_ref_id or synthesized as apikey:<provider_id>)
//!
//! Security invariants:
//! - NEVER stores plaintext tokens/secrets in ai_provider_accounts.
//! - NEVER returns plaintext API keys in any DTO; always masks via mask_api_key.
//! - Managed home directories are strictly generated and validated inside
//!   <data_dir>/provider-accounts/ with 0700 permissions on Unix.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use aionui_api_types::{
    ActivateProviderAccountResponse, CodexAccountView, CodexAuthState, CodexUsageAvailability,
    CreateProviderAccountRequest, HealthStatus, ProviderAccountAuthState, ProviderAccountHealthView,
    ProviderAccountKind, ProviderAccountLoginResponse, ProviderAccountPolicyView, ProviderAccountView,
    ProviderAccountsListResponse, ProviderCapabilitiesView, ProviderGroupView, ProviderHealthCheckRequest,
    ProviderMultiAccountMode, ProviderQuotaView, ProviderQuotaWindow, TestProviderAccountRequest,
    TestProviderAccountResponse, UpdateProviderAccountPolicyRequest, UpdateProviderAccountRequest, mask_api_key,
    mask_email,
};
use aionui_common::{decrypt_string, now_ms};
use aionui_db::{
    AiProviderAccount, AuditActorKind, AuditSink, AuditVia, CreateProviderAccountParams, DbError,
    IProviderAccountRepository, IProviderRepository, NewAuditEvent, models::Provider,
};
use aionui_system::ProviderService;
use async_trait::async_trait;

use crate::error::AgentError;
use crate::services::codex_account::CodexAccountService;
use crate::services::provider_account_adapters::{
    AntigravityCliAdapter, ClaudeCliAdapter, CodexAdapter, GrokCliAdapter,
};
use crate::services::provider_health::ProviderHealthCheckService;
use crate::task_manager::IWorkerTaskManager;

pub const SYS_CODEX_ID: &str = "sys:codex";
pub const SYS_CLAUDE_ID: &str = "sys:claude";
pub const SYS_ANTIGRAVITY_ID: &str = "sys:antigravity";
pub const SYS_GROK_ID: &str = "sys:grok";

const API_KEY_SYNTH_PREFIX: &str = "apikey:";
const MANAGED_ACCOUNTS_DIR_NAME: &str = "provider-accounts";

/// Claude priority rule documented and surfaced in list responses:
/// explicit managed account selection overrides cc-switch; system default
/// preserves cc-switch behavior.
pub const CLAUDE_CC_SWITCH_PRIORITY_NOTE: &str = "Claude: selecting a managed account overrides cc-switch environment variables; keeping System default preserves cc-switch behavior.";

struct SystemCliSpec {
    id: &'static str,
    provider: &'static str,
    backend: &'static str,
    label: &'static str,
    cli_binary: &'static str,
}

const SYSTEM_CLI_SPECS: &[SystemCliSpec] = &[
    SystemCliSpec {
        id: SYS_CODEX_ID,
        provider: "openai",
        backend: "codex",
        label: "ChatGPT / Codex (System default)",
        cli_binary: "codex",
    },
    SystemCliSpec {
        id: SYS_CLAUDE_ID,
        provider: "anthropic",
        backend: "claude",
        label: "Claude Code (System default)",
        cli_binary: "claude",
    },
    SystemCliSpec {
        id: SYS_GROK_ID,
        provider: "xai",
        backend: "grok",
        label: "Grok (System default)",
        cli_binary: "grok",
    },
    SystemCliSpec {
        id: SYS_ANTIGRAVITY_ID,
        provider: "google_antigravity",
        backend: "antigravity",
        label: "Antigravity (System default)",
        cli_binary: "agy",
    },
];

/// Primary provider groups always shown in deterministic order.
const PRIMARY_PROVIDER_ORDER: &[&str] = &["openai", "anthropic", "xai", "google_antigravity", "gemini"];

/// Resolved context for a single account passed into ProviderAccountAdapter.
#[derive(Debug, Clone)]
pub struct ProviderAccountContext {
    pub id: String,
    pub user_id: String,
    pub provider: String,
    pub kind: ProviderAccountKind,
    pub backend: Option<String>,
    pub label: String,
    #[allow(dead_code)]
    pub home_dir: Option<PathBuf>,
    pub provider_row: Option<Provider>,
    pub is_active: bool,
}

/// Adapter abstraction per provider/account mechanism.
///
/// Core PR 1 implements:
/// - CodexSystemAdapter (delegates to real CodexAccountService)
/// - ApiKeyAdapter (reads providers, masks API key, delegates test to ProviderHealthCheckService)
/// - UnsupportedCliAdapter (honest status + coded UNSUPPORTED on login/logout until PR 2)
#[async_trait]
pub trait ProviderAccountAdapter: Send + Sync {
    async fn view(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError>;
    async fn refresh(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError>;
    async fn login_start(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountLoginResponse, AgentError>;
    async fn login_cancel(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError>;
    async fn logout(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError>;
    async fn test_connection(
        &self,
        ctx: &ProviderAccountContext,
        model: Option<&str>,
    ) -> Result<TestProviderAccountResponse, AgentError>;
}

/// Adapter for Codex system-default account delegating to CodexAccountService.
struct ApiKeyAdapter {
    health_checker: Arc<ProviderHealthCheckService>,
    encryption_key: [u8; 32],
}

#[async_trait]
impl ProviderAccountAdapter for ApiKeyAdapter {
    async fn view(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let row = ctx
            .provider_row
            .as_ref()
            .ok_or_else(|| AgentError::not_found(format!("Backing provider missing for account '{}'", ctx.id)))?;
        Ok(project_api_key_view(ctx, row, &self.encryption_key))
    }

    async fn refresh(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        self.view(ctx).await
    }

    async fn login_start(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountLoginResponse, AgentError> {
        Err(AgentError::unsupported(
            ctx.provider.clone(),
            "login",
            "API-key accounts do not use OAuth/CLI login; manage keys via model provider settings.",
        ))
    }

    async fn login_cancel(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        Err(AgentError::unsupported(
            ctx.provider.clone(),
            "login_cancel",
            "API-key accounts do not have an interactive login flow.",
        ))
    }

    async fn logout(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        Err(AgentError::unsupported(
            ctx.provider.clone(),
            "logout",
            "API-key accounts do not use CLI logout; delete or update the provider key instead.",
        ))
    }

    async fn test_connection(
        &self,
        ctx: &ProviderAccountContext,
        model: Option<&str>,
    ) -> Result<TestProviderAccountResponse, AgentError> {
        let row = ctx
            .provider_row
            .as_ref()
            .ok_or_else(|| AgentError::not_found(format!("Backing provider missing for account '{}'", ctx.id)))?;
        let target_model = model
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| first_enabled_model(row))
            .ok_or_else(|| {
                AgentError::bad_request(
                    "No model configured on this API-key provider; pass 'model' in the test request or configure a model first.",
                )
            })?;

        let probe = self
            .health_checker
            .health_check(
                &ctx.user_id,
                ProviderHealthCheckRequest {
                    provider_id: row.id.clone(),
                    model: target_model.clone(),
                },
            )
            .await?;

        let ok = probe.status == HealthStatus::Healthy;
        let status = match probe.status {
            HealthStatus::Healthy => "healthy",
            HealthStatus::Unhealthy => "unhealthy",
            HealthStatus::Unknown => "unknown",
        }
        .to_owned();
        let message = if ok {
            format!("Connection verified with model '{target_model}'.")
        } else {
            probe
                .message
                .unwrap_or_else(|| format!("Health check returned status '{status}'."))
        };

        Ok(TestProviderAccountResponse {
            account_id: ctx.id.clone(),
            ok,
            status,
            latency_ms: Some(probe.elapsed_ms),
            message,
            model: Some(target_model),
        })
    }
}

/// Honest adapter for CLI backends (and managed CLI accounts) not yet wired to
/// live CLI probes in Core PR 1. Reports CLI presence honestly and returns
/// coded UNSUPPORTED errors for login/logout until PR 2 lands.
struct UnsupportedCliAdapter;

#[async_trait]
impl ProviderAccountAdapter for UnsupportedCliAdapter {
    async fn view(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let binary = ctx.backend.as_deref().and_then(cli_binary_for_backend);
        let cli_installed = binary.map(|bin| aionui_runtime::resolve_command_path(bin).is_some());
        let (auth_state, warnings) = match cli_installed {
            Some(false) => (
                ProviderAccountAuthState::CliNotInstalled,
                vec![format!(
                    "CLI binary '{}' was not found on PATH.",
                    binary.unwrap_or("cli")
                )],
            ),
            _ => (
                ProviderAccountAuthState::Unknown,
                vec![format!(
                    "Live account probing for '{}' will be enabled in a follow-up update.",
                    ctx.backend.as_deref().unwrap_or(&ctx.provider)
                )],
            ),
        };

        let mut supported_actions = vec!["refresh".to_owned(), "activate".to_owned()];
        if ctx.kind == ProviderAccountKind::CliManaged {
            supported_actions.push("rename".to_owned());
            supported_actions.push("delete".to_owned());
        }

        Ok(ProviderAccountView {
            id: ctx.id.clone(),
            provider: ctx.provider.clone(),
            kind: ctx.kind,
            backend: ctx.backend.clone(),
            label: ctx.label.clone(),
            auth_state,
            auth_method: Some("cli".to_owned()),
            identity_hint: None,
            masked_api_key: None,
            provider_ref_id: None,
            base_url: None,
            plan: None,
            cli_installed,
            cli_version: None,
            models_available: Vec::new(),
            quota: None,
            health: None,
            is_active: ctx.is_active,
            checked_at: Some(aionui_common::now_ms()),
            warnings,
            supported_actions,
        })
    }

    async fn refresh(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        self.view(ctx).await
    }

    async fn login_start(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountLoginResponse, AgentError> {
        let backend = ctx.backend.as_deref().unwrap_or(&ctx.provider);
        Err(AgentError::unsupported(
            backend,
            "login",
            format!("Interactive login for '{backend}' is not supported yet."),
        ))
    }

    async fn login_cancel(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let backend = ctx.backend.as_deref().unwrap_or(&ctx.provider);
        Err(AgentError::unsupported(
            backend,
            "login_cancel",
            format!("Login cancellation for '{backend}' is not supported yet."),
        ))
    }

    async fn logout(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let backend = ctx.backend.as_deref().unwrap_or(&ctx.provider);
        Err(AgentError::unsupported(
            backend,
            "logout",
            format!("Logout for '{backend}' is not supported yet."),
        ))
    }

    async fn test_connection(
        &self,
        ctx: &ProviderAccountContext,
        _model: Option<&str>,
    ) -> Result<TestProviderAccountResponse, AgentError> {
        let view = self.view(ctx).await?;
        let status = match view.auth_state {
            ProviderAccountAuthState::CliNotInstalled => "cli_not_installed",
            _ => "unknown",
        }
        .to_owned();
        let message = view
            .warnings
            .first()
            .cloned()
            .unwrap_or_else(|| "Status probe is unavailable for this backend.".to_owned());
        Ok(TestProviderAccountResponse {
            account_id: ctx.id.clone(),
            ok: false,
            status,
            latency_ms: None,
            message,
            model: None,
        })
    }
}

/// Core service for unified AI provider account management.
pub struct ProviderAccountService {
    account_repo: Arc<dyn IProviderAccountRepository>,
    provider_repo: Arc<dyn IProviderRepository>,
    provider_service: Arc<ProviderService>,
    codex_adapter: CodexAdapter,
    claude_adapter: ClaudeCliAdapter,
    antigravity_adapter: AntigravityCliAdapter,
    grok_adapter: GrokCliAdapter,
    api_key_adapter: ApiKeyAdapter,
    unsupported_cli_adapter: UnsupportedCliAdapter,
    managed_root: PathBuf,
    worker_task_manager: Option<Arc<dyn IWorkerTaskManager>>,
    audit_sink: Option<AuditSink>,
}

impl ProviderAccountService {
    pub fn new(
        account_repo: Arc<dyn IProviderAccountRepository>,
        provider_repo: Arc<dyn IProviderRepository>,
        provider_service: Arc<ProviderService>,
        codex_account: Arc<CodexAccountService>,
        encryption_key: [u8; 32],
        data_dir: PathBuf,
    ) -> Self {
        let health_checker = Arc::new(ProviderHealthCheckService::new(
            provider_repo.clone(),
            encryption_key,
            data_dir.clone(),
        ));
        let managed_root = data_dir.join(MANAGED_ACCOUNTS_DIR_NAME);
        Self {
            account_repo,
            provider_repo,
            provider_service,
            codex_adapter: CodexAdapter::new(codex_account, managed_root.clone()),
            claude_adapter: ClaudeCliAdapter::new(managed_root.clone()),
            antigravity_adapter: AntigravityCliAdapter::new(),
            grok_adapter: GrokCliAdapter::new(managed_root.clone()),
            api_key_adapter: ApiKeyAdapter {
                health_checker,
                encryption_key,
            },
            unsupported_cli_adapter: UnsupportedCliAdapter,
            managed_root,
            worker_task_manager: None,
            audit_sink: None,
        }
    }

    /// Attaches the runtime worker task manager so account activation can report
    /// running sessions that require restart to pick up the new account.
    pub fn with_worker_task_manager(mut self, worker_task_manager: Arc<dyn IWorkerTaskManager>) -> Self {
        self.worker_task_manager = Some(worker_task_manager);
        self
    }

    /// Attaches an audit sink for recording automatic quota-failover events.
    pub fn with_audit_sink(mut self, audit_sink: AuditSink) -> Self {
        self.audit_sink = Some(audit_sink);
        self
    }

    /// Returns the managed accounts root directory (<data_dir>/provider-accounts).
    pub fn managed_root(&self) -> &Path {
        &self.managed_root
    }

    /// Lists all provider groups and accounts (synthesized system defaults + managed CLI + API keys).
    pub async fn list(&self, user_id: &str) -> Result<ProviderAccountsListResponse, AgentError> {
        let persisted = self.account_repo.list(user_id).await.map_err(map_db_error)?;
        let providers = self.provider_repo.list(user_id).await.map_err(map_db_error)?;
        let selections = self.account_repo.list_selections(user_id).await.map_err(map_db_error)?;
        let policies: HashMap<String, bool> = self
            .account_repo
            .list_policies(user_id)
            .await
            .map_err(map_db_error)?
            .into_iter()
            .map(|p| (normalize_provider_id(&p.provider), p.auto_switch_on_quota_exhausted))
            .collect();

        let mut active_selections: HashMap<String, String> = selections
            .into_iter()
            .map(|sel| (sel.backend, sel.account_id))
            .collect();

        // Populate implicit system-default selections when no explicit selection exists.
        for spec in SYSTEM_CLI_SPECS {
            active_selections
                .entry(spec.backend.to_owned())
                .or_insert_with(|| spec.id.to_owned());
        }

        let providers_by_id: HashMap<&str, &Provider> = providers.iter().map(|p| (p.id.as_str(), p)).collect();
        let mut linked_provider_ids: HashSet<&str> = HashSet::new();

        // Build grouped accounts.
        let mut grouped: BTreeMap<String, Vec<ProviderAccountView>> = BTreeMap::new();
        for &p in PRIMARY_PROVIDER_ORDER {
            grouped.entry(p.to_owned()).or_default();
        }

        // 1. Synthesized system-default CLI accounts.
        for spec in SYSTEM_CLI_SPECS {
            let is_active = active_selections
                .get(spec.backend)
                .map(|id| id == spec.id)
                .unwrap_or(true);
            let ctx = ProviderAccountContext {
                id: spec.id.to_owned(),
                user_id: user_id.to_owned(),
                provider: spec.provider.to_owned(),
                kind: ProviderAccountKind::CliSystem,
                backend: Some(spec.backend.to_owned()),
                label: spec.label.to_owned(),
                home_dir: None,
                provider_row: None,
                is_active,
            };
            let view = self.adapter_for(&ctx).view(&ctx).await?;
            grouped.entry(spec.provider.to_owned()).or_default().push(view);
        }

        // 2. Persisted accounts (cli_managed and linked api_key rows).
        for row in &persisted {
            let kind = ProviderAccountKind::parse(&row.kind).unwrap_or(ProviderAccountKind::CliManaged);
            let provider = normalize_provider_id(&row.provider);
            let selection_key = selection_key_for(&provider, row.backend.as_deref());
            let is_active = active_selections
                .get(&selection_key)
                .map(|id| id == &row.id)
                .unwrap_or(false);

            let provider_row = match row.provider_ref_id.as_deref() {
                Some(ref_id) => {
                    linked_provider_ids.insert(ref_id);
                    match providers_by_id.get(ref_id) {
                        Some(p) => Some((*p).clone()),
                        None => continue, // Backing provider deleted; skip stale ref.
                    }
                }
                None => None,
            };

            let ctx = ProviderAccountContext {
                id: row.id.clone(),
                user_id: user_id.to_owned(),
                provider: provider.clone(),
                kind,
                backend: row.backend.clone(),
                label: row.label.clone(),
                home_dir: row.home_dir.as_deref().map(PathBuf::from),
                provider_row,
                is_active,
            };
            let view = self.adapter_for(&ctx).view(&ctx).await?;
            grouped.entry(provider).or_default().push(view);
        }

        // 3. Synthesized API-key rows for any unlinked providers entries.
        for prov in &providers {
            if linked_provider_ids.contains(prov.id.as_str()) {
                continue;
            }
            let provider = normalize_provider_id(&prov.platform);
            let synth_id = format!("{API_KEY_SYNTH_PREFIX}{}", prov.id);
            let is_active = active_selections
                .get(&provider)
                .map(|id| id == &synth_id)
                .unwrap_or(false);

            let ctx = ProviderAccountContext {
                id: synth_id,
                user_id: user_id.to_owned(),
                provider: provider.clone(),
                kind: ProviderAccountKind::ApiKey,
                backend: None,
                label: prov.name.clone(),
                home_dir: None,
                provider_row: Some(prov.clone()),
                is_active,
            };
            let view = self.adapter_for(&ctx).view(&ctx).await?;
            grouped.entry(provider).or_default().push(view);
        }

        // Emit groups in deterministic order: primary providers first, then remaining alphabetically.
        let mut groups = Vec::with_capacity(grouped.len());
        for &primary in PRIMARY_PROVIDER_ORDER {
            if let Some(accounts) = grouped.remove(primary) {
                let capabilities = provider_capabilities(primary);
                let auto_switch_on_quota_exhausted = capabilities.can_switch
                    && capabilities.multi_account_mode != ProviderMultiAccountMode::SingleMachine
                    && policies.get(primary).copied().unwrap_or(false);
                groups.push(ProviderGroupView {
                    provider: primary.to_owned(),
                    display_name: provider_display_name(primary).to_owned(),
                    capabilities,
                    auto_switch_on_quota_exhausted,
                    accounts,
                });
            }
        }
        for (provider, accounts) in grouped {
            if accounts.is_empty() {
                continue;
            }
            let capabilities = provider_capabilities(&provider);
            let auto_switch_on_quota_exhausted = capabilities.can_switch
                && capabilities.multi_account_mode != ProviderMultiAccountMode::SingleMachine
                && policies.get(&provider).copied().unwrap_or(false);
            groups.push(ProviderGroupView {
                display_name: provider_display_name(&provider).to_owned(),
                capabilities,
                auto_switch_on_quota_exhausted,
                provider,
                accounts,
            });
        }

        Ok(ProviderAccountsListResponse {
            groups,
            active_selections,
            priority_notes: vec![CLAUDE_CC_SWITCH_PRIORITY_NOTE.to_owned()],
        })
    }

    /// Creates a managed CLI account (with isolated directory) or links/creates an API-key account.
    pub async fn create(
        &self,
        user_id: &str,
        req: CreateProviderAccountRequest,
    ) -> Result<ProviderAccountView, AgentError> {
        let label = req.label.trim();
        if label.is_empty() {
            return Err(AgentError::bad_request("label is required"));
        }
        if label.chars().count() > 120 {
            return Err(AgentError::bad_request("label must be at most 120 characters"));
        }

        let provider = normalize_provider_id(&req.provider);
        if provider.is_empty() {
            return Err(AgentError::bad_request("provider is required"));
        }

        match req.kind {
            ProviderAccountKind::CliSystem => Err(AgentError::bad_request(
                "System-default CLI accounts are managed automatically and cannot be created manually.",
            )),
            ProviderAccountKind::CliManaged => {
                let backend = resolve_managed_backend(&provider, req.backend.as_deref())?;
                if backend == "antigravity" {
                    return Err(AgentError::bad_request(
                        "Antigravity uses a single machine-wide login; managed multi-account directories are not supported.",
                    ));
                }

                let account_id = aionui_common::generate_prefixed_id("acct");
                let home_dir = prepare_managed_home_dir(&self.managed_root, &account_id)?;
                let home_dir_str = home_dir
                    .to_str()
                    .ok_or_else(|| AgentError::internal("Managed account directory path is not valid UTF-8"))?;

                let created = match self
                    .account_repo
                    .create(CreateProviderAccountParams {
                        id: Some(&account_id),
                        user_id,
                        provider: &provider,
                        kind: ProviderAccountKind::CliManaged.as_str(),
                        backend: Some(backend),
                        label,
                        provider_ref_id: None,
                        home_dir: Some(home_dir_str),
                        last_status: None,
                        last_checked_at: None,
                    })
                    .await
                {
                    Ok(row) => row,
                    Err(err) => {
                        let _ = std::fs::remove_dir_all(&home_dir);
                        return Err(map_db_error(err));
                    }
                };

                let ctx = ProviderAccountContext {
                    id: created.id,
                    user_id: user_id.to_owned(),
                    provider,
                    kind: ProviderAccountKind::CliManaged,
                    backend: created.backend,
                    label: created.label,
                    home_dir: Some(home_dir),
                    provider_row: None,
                    is_active: false,
                };
                self.adapter_for(&ctx).view(&ctx).await
            }
            ProviderAccountKind::ApiKey => {
                let provider_row =
                    if let Some(ref_id) = req.provider_ref_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        self.provider_repo
                            .find_by_id(user_id, ref_id)
                            .await
                            .map_err(map_db_error)?
                            .ok_or_else(|| AgentError::not_found(format!("Provider '{ref_id}' not found")))?
                    } else if let Some(api_cfg) = req.api_key_config {
                        let created_prov = self
                            .provider_service
                            .create(user_id, api_cfg)
                            .await
                            .map_err(map_system_error)?;
                        self.provider_repo
                            .find_by_id(user_id, &created_prov.id)
                            .await
                            .map_err(map_db_error)?
                            .ok_or_else(|| AgentError::internal("Created provider could not be reloaded"))?
                    } else {
                        return Err(AgentError::bad_request(
                            "API-key account creation requires either 'provider_ref_id' or 'api_key_config'.",
                        ));
                    };

                let canonical_provider = normalize_provider_id(&provider_row.platform);
                let created = self
                    .account_repo
                    .create(CreateProviderAccountParams {
                        id: None,
                        user_id,
                        provider: &canonical_provider,
                        kind: ProviderAccountKind::ApiKey.as_str(),
                        backend: None,
                        label,
                        provider_ref_id: Some(&provider_row.id),
                        home_dir: None,
                        last_status: None,
                        last_checked_at: None,
                    })
                    .await
                    .map_err(map_db_error)?;

                let ctx = ProviderAccountContext {
                    id: created.id,
                    user_id: user_id.to_owned(),
                    provider: canonical_provider,
                    kind: ProviderAccountKind::ApiKey,
                    backend: None,
                    label: created.label,
                    home_dir: None,
                    provider_row: Some(provider_row),
                    is_active: false,
                };
                self.adapter_for(&ctx).view(&ctx).await
            }
        }
    }

    /// Renames a persisted provider account. System-default accounts cannot be renamed.
    pub async fn rename(
        &self,
        user_id: &str,
        id: &str,
        req: UpdateProviderAccountRequest,
    ) -> Result<ProviderAccountView, AgentError> {
        let label = req.label.trim();
        if label.is_empty() {
            return Err(AgentError::bad_request("label is required"));
        }
        if label.chars().count() > 120 {
            return Err(AgentError::bad_request("label must be at most 120 characters"));
        }

        if is_system_account_id(id) {
            return Err(AgentError::bad_request("System-default accounts cannot be renamed."));
        }

        // If renaming a synthesized apikey:<provider_id>, promote it to a persisted link row.
        if let Some(provider_id) = id.strip_prefix(API_KEY_SYNTH_PREFIX) {
            let prov = self
                .provider_repo
                .find_by_id(user_id, provider_id)
                .await
                .map_err(map_db_error)?
                .ok_or_else(|| AgentError::not_found(format!("Provider account '{id}' not found")))?;
            let existing = self
                .account_repo
                .find_by_provider_ref(user_id, provider_id)
                .await
                .map_err(map_db_error)?;
            let updated = match existing {
                Some(row) => self
                    .account_repo
                    .update_label(user_id, &row.id, label)
                    .await
                    .map_err(map_db_error)?,
                None => self
                    .account_repo
                    .create(CreateProviderAccountParams {
                        id: None,
                        user_id,
                        provider: &normalize_provider_id(&prov.platform),
                        kind: ProviderAccountKind::ApiKey.as_str(),
                        backend: None,
                        label,
                        provider_ref_id: Some(provider_id),
                        home_dir: None,
                        last_status: None,
                        last_checked_at: None,
                    })
                    .await
                    .map_err(map_db_error)?,
            };
            return self.view_persisted_row(user_id, &updated).await;
        }

        let updated = self
            .account_repo
            .update_label(user_id, id, label)
            .await
            .map_err(map_db_error)?;
        self.view_persisted_row(user_id, &updated).await
    }

    /// Deletes a managed CLI account (and its isolated directory inside managed_root) or
    /// unlinks/deletes an API-key account. Never deletes system-default accounts or user system CLI dirs.
    pub async fn delete(&self, user_id: &str, id: &str, delete_provider: bool) -> Result<(), AgentError> {
        if is_system_account_id(id) {
            return Err(AgentError::bad_request("System-default accounts cannot be deleted."));
        }

        if let Some(provider_id) = id.strip_prefix(API_KEY_SYNTH_PREFIX) {
            let _ = self
                .provider_repo
                .find_by_id(user_id, provider_id)
                .await
                .map_err(map_db_error)?
                .ok_or_else(|| AgentError::not_found(format!("Provider account '{id}' not found")))?;
            if !delete_provider {
                return Err(AgentError::bad_request(
                    "Synthesized API-key account has no separate link row; pass delete_provider=true to delete the underlying provider.",
                ));
            }
            self.account_repo
                .clear_selections_for_account(user_id, id)
                .await
                .map_err(map_db_error)?;
            self.provider_service
                .delete(user_id, provider_id)
                .await
                .map_err(map_system_error)?;
            return Ok(());
        }

        let row = self
            .account_repo
            .find_by_id(user_id, id)
            .await
            .map_err(map_db_error)?
            .ok_or_else(|| AgentError::not_found(format!("Provider account '{id}' not found")))?;

        self.account_repo
            .clear_selections_for_account(user_id, &row.id)
            .await
            .map_err(map_db_error)?;

        self.account_repo.delete(user_id, &row.id).await.map_err(map_db_error)?;

        if row.kind == ProviderAccountKind::CliManaged.as_str() {
            if row.backend.as_deref() == Some("codex") {
                self.codex_adapter.evict_managed(&row.id).await;
            }
            if let Some(home_dir) = row.home_dir.as_deref() {
                safe_remove_managed_dir(&self.managed_root, Path::new(home_dir));
            }
        }

        if delete_provider
            && row.kind == ProviderAccountKind::ApiKey.as_str()
            && let Some(ref_id) = row.provider_ref_id.as_deref()
        {
            self.provider_service
                .delete(user_id, ref_id)
                .await
                .map_err(map_system_error)?;
        }

        Ok(())
    }

    /// Sets the active account for its backend/provider selection key and returns
    /// any currently running sessions on that backend that require restart to pick
    /// up the new account environment.
    pub async fn activate(&self, user_id: &str, id: &str) -> Result<ActivateProviderAccountResponse, AgentError> {
        let mut ctx = self.resolve_context(user_id, id).await?;
        let key = selection_key_for(&ctx.provider, ctx.backend.as_deref());

        if ctx.kind == ProviderAccountKind::CliSystem {
            // Clearing explicit selection reverts cleanly to system default (preserving cc-switch for Claude).
            self.account_repo
                .clear_selection(user_id, &key)
                .await
                .map_err(map_db_error)?;
        } else {
            self.account_repo
                .set_selection(user_id, &key, &ctx.id)
                .await
                .map_err(map_db_error)?;
        }

        ctx.is_active = true;
        let account = self.adapter_for(&ctx).view(&ctx).await?;
        let restart_required_session_ids = match (&self.worker_task_manager, ctx.backend.as_deref()) {
            (Some(wtm), Some(backend)) => wtm.active_conversation_ids_for_backend(user_id, backend),
            _ => Vec::new(),
        };
        let restart_required_session_count = restart_required_session_ids.len();

        Ok(ActivateProviderAccountResponse {
            account,
            restart_required_session_ids,
            restart_required_session_count,
        })
    }

    /// Updates the opt-in quota auto-failover policy for a provider.
    ///
    /// Rejects single-account providers (such as Antigravity) with 400 Bad Request.
    pub async fn update_policy(
        &self,
        user_id: &str,
        raw_provider: &str,
        req: UpdateProviderAccountPolicyRequest,
    ) -> Result<ProviderAccountPolicyView, AgentError> {
        let provider = normalize_provider_id(raw_provider);
        if provider.is_empty() {
            return Err(AgentError::bad_request("provider is required"));
        }

        let caps = provider_capabilities(&provider);
        if caps.multi_account_mode == ProviderMultiAccountMode::SingleMachine || !caps.can_switch {
            return Err(AgentError::bad_request(format!(
                "Provider '{provider}' only supports a single machine-wide account; automatic quota failover is not supported."
            )));
        }

        let saved = self
            .account_repo
            .upsert_policy(user_id, &provider, req.auto_switch_on_quota_exhausted)
            .await
            .map_err(map_db_error)?;

        Ok(ProviderAccountPolicyView {
            provider: saved.provider,
            auto_switch_on_quota_exhausted: saved.auto_switch_on_quota_exhausted,
            updated_at: Some(saved.updated_at),
        })
    }

    /// Checks whether the currently active account for `backend` has confirmed
    /// quota exhaustion while opt-in auto-failover is enabled for its provider.
    ///
    /// When triggered, selects and activates the next healthy logged-in account
    /// (preferring non-exhausted accounts with lowest active `used_percent`) and
    /// records a diagnostic/audit event. Fails safe (returns `Ok(None)`) when
    /// disabled, quota is unavailable, reset window has elapsed, or no healthy
    /// fallback account exists.
    pub async fn maybe_auto_failover(
        &self,
        user_id: &str,
        backend: &str,
    ) -> Result<Option<FailoverDecision>, AgentError> {
        let normalized_backend = backend.trim().to_ascii_lowercase();
        let Some(spec) = SYSTEM_CLI_SPECS.iter().find(|s| s.backend == normalized_backend) else {
            return Ok(None);
        };
        let provider = spec.provider;
        let caps = provider_capabilities(provider);
        if caps.multi_account_mode == ProviderMultiAccountMode::SingleMachine || !caps.can_switch {
            return Ok(None);
        }

        let policy_enabled = self
            .account_repo
            .get_policy(user_id, provider)
            .await
            .map_err(map_db_error)?
            .map(|p| p.auto_switch_on_quota_exhausted)
            .unwrap_or(false);
        if !policy_enabled {
            return Ok(None);
        }

        let current_selection = self
            .account_repo
            .get_selection(user_id, &normalized_backend)
            .await
            .map_err(map_db_error)?;
        let active_id = current_selection
            .map(|s| s.account_id)
            .unwrap_or_else(|| spec.id.to_owned());

        let persisted = self.account_repo.list(user_id).await.map_err(map_db_error)?;
        let mut candidates: Vec<FailoverAccountCandidate> = Vec::new();

        // Include synthesized system-default account.
        let sys_ctx = ProviderAccountContext {
            id: spec.id.to_owned(),
            user_id: user_id.to_owned(),
            provider: provider.to_owned(),
            kind: ProviderAccountKind::CliSystem,
            backend: Some(normalized_backend.clone()),
            label: spec.label.to_owned(),
            home_dir: None,
            provider_row: None,
            is_active: active_id == spec.id,
        };
        if let Ok(view) = self.adapter_for(&sys_ctx).view(&sys_ctx).await {
            candidates.push(FailoverAccountCandidate {
                id: view.id,
                auth_state: view.auth_state,
                quota: view.quota,
            });
        }

        // Include persisted managed CLI accounts for this backend.
        for row in persisted.into_iter().filter(|r| {
            r.kind == ProviderAccountKind::CliManaged.as_str()
                && r.backend.as_deref() == Some(normalized_backend.as_str())
        }) {
            let cached = parse_cached_account_status(row.last_status.as_deref());
            let live_view = self.view_persisted_row(user_id, &row).await.ok();
            let auth_state = live_view
                .as_ref()
                .map(|v| v.auth_state)
                .filter(|s| !matches!(s, ProviderAccountAuthState::Unknown))
                .or_else(|| cached.as_ref().and_then(|c| c.auth_state))
                .unwrap_or(ProviderAccountAuthState::Unknown);
            let quota = live_view.and_then(|v| v.quota).or_else(|| cached.and_then(|c| c.quota));
            candidates.push(FailoverAccountCandidate {
                id: row.id,
                auth_state,
                quota,
            });
        }

        let now = now_ms();
        let Some(target) = select_failover_candidate(&active_id, &candidates, now) else {
            return Ok(None);
        };

        if is_system_account_id(&target.id) {
            self.account_repo
                .clear_selection(user_id, &normalized_backend)
                .await
                .map_err(map_db_error)?;
        } else {
            self.account_repo
                .set_selection(user_id, &normalized_backend, &target.id)
                .await
                .map_err(map_db_error)?;
        }

        let decision = FailoverDecision {
            from_account_id: active_id,
            to_account_id: target.id.clone(),
            provider: provider.to_owned(),
            backend: normalized_backend,
            reason: "confirmed_quota_exhausted".to_owned(),
        };
        record_auto_failover_event(user_id, &decision, self.audit_sink.as_ref()).await;
        Ok(Some(decision))
    }

    /// Refreshes status for one account.
    pub async fn refresh(&self, user_id: &str, id: &str) -> Result<ProviderAccountView, AgentError> {
        let ctx = self.resolve_context(user_id, id).await?;
        let view = self.adapter_for(&ctx).refresh(&ctx).await?;
        if ctx.kind != ProviderAccountKind::CliSystem && !ctx.id.starts_with(API_KEY_SYNTH_PREFIX) {
            let status_json = serde_json::to_string(&serde_json::json!({
                "auth_state": view.auth_state,
                "plan": view.plan,
                "cli_installed": view.cli_installed,
                "quota": view.quota,
            }))
            .ok();
            let _ = self
                .account_repo
                .update_cached_status(user_id, &ctx.id, status_json.as_deref(), view.checked_at)
                .await;
        }
        Ok(view)
    }

    /// Starts interactive login for an account (wired for Codex system default; coded UNSUPPORTED for others in PR 1).
    pub async fn login_start(&self, user_id: &str, id: &str) -> Result<ProviderAccountLoginResponse, AgentError> {
        let ctx = self.resolve_context(user_id, id).await?;
        self.adapter_for(&ctx).login_start(&ctx).await
    }

    /// Cancels an active login attempt.
    pub async fn login_cancel(&self, user_id: &str, id: &str) -> Result<ProviderAccountView, AgentError> {
        let ctx = self.resolve_context(user_id, id).await?;
        self.adapter_for(&ctx).login_cancel(&ctx).await
    }

    /// Logs out of an account.
    pub async fn logout(&self, user_id: &str, id: &str) -> Result<ProviderAccountView, AgentError> {
        let ctx = self.resolve_context(user_id, id).await?;
        self.adapter_for(&ctx).logout(&ctx).await
    }

    /// Tests connectivity for an account (real provider health check for API key accounts, status refresh for Codex).
    pub async fn test_connection(
        &self,
        user_id: &str,
        id: &str,
        req: TestProviderAccountRequest,
    ) -> Result<TestProviderAccountResponse, AgentError> {
        let ctx = self.resolve_context(user_id, id).await?;
        self.adapter_for(&ctx).test_connection(&ctx, req.model.as_deref()).await
    }

    fn adapter_for(&self, ctx: &ProviderAccountContext) -> &dyn ProviderAccountAdapter {
        match ctx.kind {
            ProviderAccountKind::ApiKey => &self.api_key_adapter,
            ProviderAccountKind::CliSystem | ProviderAccountKind::CliManaged => match ctx.backend.as_deref() {
                Some("codex") => &self.codex_adapter,
                Some("claude") => &self.claude_adapter,
                Some("antigravity") => &self.antigravity_adapter,
                Some("grok") => &self.grok_adapter,
                _ => &self.unsupported_cli_adapter,
            },
        }
    }

    async fn resolve_context(&self, user_id: &str, id: &str) -> Result<ProviderAccountContext, AgentError> {
        if let Some(spec) = SYSTEM_CLI_SPECS.iter().find(|s| s.id == id) {
            let sel = self
                .account_repo
                .get_selection(user_id, spec.backend)
                .await
                .map_err(map_db_error)?;
            let is_active = sel.map(|s| s.account_id == spec.id).unwrap_or(true);
            return Ok(ProviderAccountContext {
                id: spec.id.to_owned(),
                user_id: user_id.to_owned(),
                provider: spec.provider.to_owned(),
                kind: ProviderAccountKind::CliSystem,
                backend: Some(spec.backend.to_owned()),
                label: spec.label.to_owned(),
                home_dir: None,
                provider_row: None,
                is_active,
            });
        }

        if let Some(provider_id) = id.strip_prefix(API_KEY_SYNTH_PREFIX) {
            let prov = self
                .provider_repo
                .find_by_id(user_id, provider_id)
                .await
                .map_err(map_db_error)?
                .ok_or_else(|| AgentError::not_found(format!("Provider account '{id}' not found")))?;
            let provider = normalize_provider_id(&prov.platform);
            let sel = self
                .account_repo
                .get_selection(user_id, &provider)
                .await
                .map_err(map_db_error)?;
            let is_active = sel.map(|s| s.account_id == id).unwrap_or(false);
            return Ok(ProviderAccountContext {
                id: id.to_owned(),
                user_id: user_id.to_owned(),
                provider,
                kind: ProviderAccountKind::ApiKey,
                backend: None,
                label: prov.name.clone(),
                home_dir: None,
                provider_row: Some(prov),
                is_active,
            });
        }

        let row = self
            .account_repo
            .find_by_id(user_id, id)
            .await
            .map_err(map_db_error)?
            .ok_or_else(|| AgentError::not_found(format!("Provider account '{id}' not found")))?;
        self.context_from_row(user_id, &row).await
    }

    async fn context_from_row(
        &self,
        user_id: &str,
        row: &AiProviderAccount,
    ) -> Result<ProviderAccountContext, AgentError> {
        let kind = ProviderAccountKind::parse(&row.kind).unwrap_or(ProviderAccountKind::CliManaged);
        let provider = normalize_provider_id(&row.provider);
        let key = selection_key_for(&provider, row.backend.as_deref());
        let sel = self
            .account_repo
            .get_selection(user_id, &key)
            .await
            .map_err(map_db_error)?;
        let is_active = sel.map(|s| s.account_id == row.id).unwrap_or(false);

        let provider_row = match row.provider_ref_id.as_deref() {
            Some(ref_id) => self
                .provider_repo
                .find_by_id(user_id, ref_id)
                .await
                .map_err(map_db_error)?,
            None => None,
        };

        Ok(ProviderAccountContext {
            id: row.id.clone(),
            user_id: user_id.to_owned(),
            provider,
            kind,
            backend: row.backend.clone(),
            label: row.label.clone(),
            home_dir: row.home_dir.as_deref().map(PathBuf::from),
            provider_row,
            is_active,
        })
    }

    async fn view_persisted_row(
        &self,
        user_id: &str,
        row: &AiProviderAccount,
    ) -> Result<ProviderAccountView, AgentError> {
        let ctx = self.context_from_row(user_id, row).await?;
        self.adapter_for(&ctx).view(&ctx).await
    }
}

/// Resolved active provider account environment variables for session/agent launch.
///
/// When `cli_system` (or no explicit selection) is active, `env_vars` is empty and
/// `overrides_cc_switch` is `false`, preserving 100% of existing system-CLI and
/// `cc-switch` behavior.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedProviderAccountEnv {
    /// Isolated home/config env vars to inject (e.g. `CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `GROK_HOME`).
    pub env_vars: Vec<(String, String)>,
    /// True when an explicit managed Claude account is active and takes priority over `cc-switch`.
    pub overrides_cc_switch: bool,
    /// Active managed account ID (for structured logging only; never secrets).
    pub account_id: Option<String>,
}

/// Maps a CLI backend name to the official isolated home/config env var name.
pub fn isolated_home_env_var_for_backend(backend: &str) -> Option<&'static str> {
    match backend.trim().to_ascii_lowercase().as_str() {
        "codex" => Some("CODEX_HOME"),
        "claude" => Some("CLAUDE_CONFIG_DIR"),
        "grok" => Some("GROK_HOME"),
        _ => None,
    }
}

/// Candidate account input for pure quota-failover selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverAccountCandidate {
    pub id: String,
    pub auth_state: ProviderAccountAuthState,
    pub quota: Option<ProviderQuotaView>,
}

/// Outcome emitted when opt-in quota auto-failover switches the active account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailoverDecision {
    pub from_account_id: String,
    pub to_account_id: String,
    pub provider: String,
    pub backend: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
struct CachedAccountStatus {
    #[serde(default)]
    auth_state: Option<ProviderAccountAuthState>,
    #[serde(default)]
    quota: Option<ProviderQuotaView>,
}

fn parse_cached_account_status(raw: Option<&str>) -> Option<CachedAccountStatus> {
    let text = raw?.trim();
    if text.is_empty() {
        return None;
    }
    serde_json::from_str::<CachedAccountStatus>(text).ok()
}

/// Normalizes a quota reset timestamp (Unix seconds or milliseconds) into milliseconds.
fn normalize_reset_ts_ms(ts: i64) -> i64 {
    if ts > 1_000_000_000_000 {
        ts
    } else {
        ts.saturating_mul(1000)
    }
}

/// Returns `true` if a single quota window is actively confirmed exhausted:
/// `used_percent >= 100` and `resets_at` (if present) has not yet passed.
pub fn is_quota_window_exhausted(window: &ProviderQuotaWindow, now_ms: i64) -> bool {
    if window.used_percent < 100 {
        return false;
    }
    match window.resets_at {
        Some(resets_at) => normalize_reset_ts_ms(resets_at) > now_ms,
        None => true,
    }
}

/// Returns `true` only when real quota data confirms at least one active window
/// has reached `used_percent >= 100` whose `resets_at` has not passed.
/// Returns `false` when quota is unavailable (`None`).
pub fn is_quota_confirmed_exhausted(quota: Option<&ProviderQuotaView>, now_ms: i64) -> bool {
    let Some(quota) = quota else {
        return false;
    };
    quota
        .windows
        .iter()
        .any(|window| is_quota_window_exhausted(window, now_ms))
}

/// Returns the highest `used_percent` among currently active (unexpired) windows,
/// or `None` when no active window metrics are available.
pub fn effective_active_used_percent(quota: Option<&ProviderQuotaView>, now_ms: i64) -> Option<i64> {
    let quota = quota?;
    quota
        .windows
        .iter()
        .filter(|window| match window.resets_at {
            Some(resets_at) => normalize_reset_ts_ms(resets_at) > now_ms,
            None => true,
        })
        .map(|window| window.used_percent)
        .max()
}

/// Selects the best healthy logged-in fallback account when `active_id` has
/// confirmed quota exhaustion.
///
/// Selection rules:
/// - Only triggers if `active_id` is present in `candidates` and confirmed exhausted.
/// - Only considers other accounts with `auth_state == SignedIn` that are not exhausted.
/// - Prefers accounts with known active `used_percent` (lowest first), then accounts
///   with unknown quota (`None`), breaking ties deterministically by account ID.
/// - Returns `None` gracefully when no healthy fallback exists.
pub fn select_failover_candidate<'a>(
    active_id: &str,
    candidates: &'a [FailoverAccountCandidate],
    now_ms: i64,
) -> Option<&'a FailoverAccountCandidate> {
    let active = candidates.iter().find(|c| c.id == active_id)?;
    if !is_quota_confirmed_exhausted(active.quota.as_ref(), now_ms) {
        return None;
    }

    let mut eligible: Vec<(&FailoverAccountCandidate, Option<i64>)> = candidates
        .iter()
        .filter(|c| c.id != active_id)
        .filter(|c| c.auth_state == ProviderAccountAuthState::SignedIn)
        .filter(|c| !is_quota_confirmed_exhausted(c.quota.as_ref(), now_ms))
        .map(|c| (c, effective_active_used_percent(c.quota.as_ref(), now_ms)))
        .collect();

    eligible.sort_by(|(a, a_pct), (b, b_pct)| {
        let rank_a = match a_pct {
            Some(pct) => (0u8, *pct),
            None => (1u8, i64::MAX),
        };
        let rank_b = match b_pct {
            Some(pct) => (0u8, *pct),
            None => (1u8, i64::MAX),
        };
        rank_a.cmp(&rank_b).then_with(|| a.id.cmp(&b.id))
    });

    eligible.first().map(|(candidate, _)| *candidate)
}

async fn record_auto_failover_event(user_id: &str, decision: &FailoverDecision, audit_sink: Option<&AuditSink>) {
    tracing::info!(
        user_id = %user_id,
        provider = %decision.provider,
        backend = %decision.backend,
        from_account_id = %decision.from_account_id,
        to_account_id = %decision.to_account_id,
        reason = %decision.reason,
        "provider_accounts: auto-failover switched active account after confirmed quota exhaustion"
    );
    if let Some(sink) = audit_sink {
        let event = NewAuditEvent::new(
            "config.provider_account.auto_failover",
            AuditActorKind::System,
            AuditVia::System,
        )
        .with_user(user_id)
        .with_target("provider_account", decision.to_account_id.clone())
        .with_summary(format!(
            "Auto-switched {} ({}) from {} to {} due to confirmed quota exhaustion",
            decision.provider, decision.backend, decision.from_account_id, decision.to_account_id
        ))
        .with_diff(serde_json::json!({
            "provider": decision.provider,
            "backend": decision.backend,
            "from_account_id": decision.from_account_id,
            "to_account_id": decision.to_account_id,
            "reason": decision.reason,
        }));
        sink.record(event).await;
    }
}

/// Evaluates opt-in quota auto-failover using cached account statuses stored in
/// `IProviderAccountRepository`. Fail-safe: any DB error or missing data is a no-op.
async fn maybe_auto_failover_from_repo(
    account_repo: &dyn IProviderAccountRepository,
    user_id: &str,
    normalized_backend: &str,
    audit_sink: Option<&AuditSink>,
) -> Option<FailoverDecision> {
    let spec = SYSTEM_CLI_SPECS.iter().find(|s| s.backend == normalized_backend)?;
    let provider = spec.provider;
    let caps = provider_capabilities(provider);
    if caps.multi_account_mode == ProviderMultiAccountMode::SingleMachine || !caps.can_switch {
        return None;
    }

    let policy_enabled = match account_repo.get_policy(user_id, provider).await {
        Ok(Some(policy)) => policy.auto_switch_on_quota_exhausted,
        Ok(None) => false,
        Err(err) => {
            tracing::warn!(
                user_id = %user_id,
                provider = %provider,
                error = %err,
                "provider_accounts: failed to query auto-failover policy; keeping current account"
            );
            return None;
        }
    };
    if !policy_enabled {
        return None;
    }

    let active_id = match account_repo.get_selection(user_id, normalized_backend).await {
        Ok(Some(sel)) => sel.account_id,
        Ok(None) => spec.id.to_owned(),
        Err(_) => return None,
    };

    let rows = account_repo.list(user_id).await.ok()?;
    let candidates: Vec<FailoverAccountCandidate> = rows
        .into_iter()
        .filter(|r| {
            r.kind == ProviderAccountKind::CliManaged.as_str() && r.backend.as_deref() == Some(normalized_backend)
        })
        .map(|row| {
            let cached = parse_cached_account_status(row.last_status.as_deref());
            FailoverAccountCandidate {
                id: row.id,
                auth_state: cached
                    .as_ref()
                    .and_then(|c| c.auth_state)
                    .unwrap_or(ProviderAccountAuthState::Unknown),
                quota: cached.and_then(|c| c.quota),
            }
        })
        .collect();

    let target = select_failover_candidate(&active_id, &candidates, now_ms())?;
    if account_repo
        .set_selection(user_id, normalized_backend, &target.id)
        .await
        .is_err()
    {
        return None;
    }

    let decision = FailoverDecision {
        from_account_id: active_id,
        to_account_id: target.id.clone(),
        provider: provider.to_owned(),
        backend: normalized_backend.to_owned(),
        reason: "confirmed_quota_exhausted".to_owned(),
    };
    record_auto_failover_event(user_id, &decision, audit_sink).await;
    Some(decision)
}

/// Resolves the active provider account environment variables for a session launch.
///
/// When opt-in `auto_switch_on_quota_exhausted` is enabled for the backend's
/// provider and the active account's cached quota shows confirmed exhaustion,
/// automatically fails over to the next healthy logged-in managed account first.
///
/// Fail-safe: on missing selection, `cli_system`, DB error, or invalid/escaped path,
/// returns an empty `ResolvedProviderAccountEnv` so session startup never injects an
/// untrusted path and never breaks existing system-default flows.
pub async fn resolve_active_account_env(
    account_repo: &dyn IProviderAccountRepository,
    data_dir: &Path,
    user_id: &str,
    backend: &str,
) -> ResolvedProviderAccountEnv {
    let normalized_backend = backend.trim().to_ascii_lowercase();
    let Some(env_var_name) = isolated_home_env_var_for_backend(&normalized_backend) else {
        return ResolvedProviderAccountEnv::default();
    };

    let _ = maybe_auto_failover_from_repo(account_repo, user_id, &normalized_backend, None).await;

    let selection = match account_repo.get_selection(user_id, &normalized_backend).await {
        Ok(Some(sel)) => sel,
        Ok(None) => return ResolvedProviderAccountEnv::default(),
        Err(err) => {
            tracing::warn!(
                user_id = %user_id,
                backend = %normalized_backend,
                error = %err,
                "provider_accounts: failed to query active account selection; falling back to system default"
            );
            return ResolvedProviderAccountEnv::default();
        }
    };

    if is_system_account_id(&selection.account_id) {
        return ResolvedProviderAccountEnv::default();
    }

    let row = match account_repo.find_by_id(user_id, &selection.account_id).await {
        Ok(Some(row)) => row,
        Ok(None) => return ResolvedProviderAccountEnv::default(),
        Err(err) => {
            tracing::warn!(
                user_id = %user_id,
                backend = %normalized_backend,
                account_id = %selection.account_id,
                error = %err,
                "provider_accounts: failed to load selected account; falling back to system default"
            );
            return ResolvedProviderAccountEnv::default();
        }
    };

    if row.kind != ProviderAccountKind::CliManaged.as_str()
        || row.backend.as_deref() != Some(normalized_backend.as_str())
    {
        return ResolvedProviderAccountEnv::default();
    }

    let managed_root = data_dir.join(MANAGED_ACCOUNTS_DIR_NAME);
    let expected_dir = match validate_managed_home_dir(&managed_root, &row.id) {
        Ok(dir) => dir,
        Err(err) => {
            tracing::warn!(
                account_id = %row.id,
                error = %err,
                "provider_accounts: rejecting invalid managed home dir during session env resolution"
            );
            return ResolvedProviderAccountEnv::default();
        }
    };

    if let Some(stored) = row.home_dir.as_deref()
        && Path::new(stored) != expected_dir.as_path()
    {
        tracing::warn!(
            account_id = %row.id,
            "provider_accounts: stored managed home_dir does not match expected isolated path; ignoring"
        );
        return ResolvedProviderAccountEnv::default();
    }

    if expected_dir.exists() && managed_root.exists() {
        let Ok(canonical_root) = std::fs::canonicalize(&managed_root) else {
            return ResolvedProviderAccountEnv::default();
        };
        let Ok(canonical_dir) = std::fs::canonicalize(&expected_dir) else {
            return ResolvedProviderAccountEnv::default();
        };
        if canonical_dir.parent() != Some(canonical_root.as_path()) {
            tracing::warn!(
                account_id = %row.id,
                "provider_accounts: managed home_dir escapes managed root via symlink; ignoring"
            );
            return ResolvedProviderAccountEnv::default();
        }
    }

    ResolvedProviderAccountEnv {
        env_vars: vec![(env_var_name.to_owned(), expected_dir.to_string_lossy().into_owned())],
        overrides_cc_switch: normalized_backend == "claude",
        account_id: Some(row.id),
    }
}

/// Normalizes provider aliases into canonical provider IDs.
pub fn normalize_provider_id(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "chatgpt" | "codex" | "openai" => "openai".to_owned(),
        "claude" | "anthropic" => "anthropic".to_owned(),
        "grok" | "xai" | "x.ai" => "xai".to_owned(),
        "antigravity" | "agy" | "google_antigravity" | "google-antigravity" => "google_antigravity".to_owned(),
        "gemini" | "google" => "gemini".to_owned(),
        other => other.to_owned(),
    }
}

fn provider_display_name(provider: &str) -> &str {
    match provider {
        "openai" => "ChatGPT / OpenAI",
        "anthropic" => "Claude / Anthropic",
        "xai" => "Grok / xAI",
        "google_antigravity" => "Antigravity",
        "gemini" => "Gemini",
        other => other,
    }
}

fn provider_capabilities(provider: &str) -> ProviderCapabilitiesView {
    match provider {
        "openai" => ProviderCapabilitiesView {
            can_add_managed: true,
            can_add_api_key: true,
            can_login: true,
            can_logout: true,
            can_switch: true,
            can_test: true,
            multi_account_mode: ProviderMultiAccountMode::IsolatedHome,
        },
        "anthropic" | "xai" => ProviderCapabilitiesView {
            can_add_managed: true,
            can_add_api_key: true,
            can_login: true,
            can_logout: true,
            can_switch: true,
            can_test: true,
            multi_account_mode: ProviderMultiAccountMode::IsolatedHome,
        },
        "google_antigravity" => ProviderCapabilitiesView {
            can_add_managed: false,
            can_add_api_key: false,
            can_login: true,
            can_logout: true,
            can_switch: false,
            can_test: true,
            multi_account_mode: ProviderMultiAccountMode::SingleMachine,
        },
        _ => ProviderCapabilitiesView {
            can_add_managed: false,
            can_add_api_key: true,
            can_login: false,
            can_logout: false,
            can_switch: true,
            can_test: true,
            multi_account_mode: ProviderMultiAccountMode::MultipleKeys,
        },
    }
}

fn resolve_managed_backend(provider: &str, requested: Option<&str>) -> Result<&'static str, AgentError> {
    let candidate = requested.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(provider);
    match candidate.to_ascii_lowercase().as_str() {
        "codex" | "openai" | "chatgpt" => Ok("codex"),
        "claude" | "anthropic" => Ok("claude"),
        "grok" | "xai" => Ok("grok"),
        "antigravity" | "agy" | "google_antigravity" => Ok("antigravity"),
        other => Err(AgentError::bad_request(format!(
            "Managed CLI accounts are not supported for backend/provider '{other}'."
        ))),
    }
}

fn cli_binary_for_backend(backend: &str) -> Option<&'static str> {
    SYSTEM_CLI_SPECS
        .iter()
        .find(|s| s.backend == backend)
        .map(|s| s.cli_binary)
}

fn is_system_account_id(id: &str) -> bool {
    SYSTEM_CLI_SPECS.iter().any(|s| s.id == id)
}

fn selection_key_for(provider: &str, backend: Option<&str>) -> String {
    backend
        .map(str::trim)
        .filter(|b| !b.is_empty())
        .unwrap_or(provider)
        .to_owned()
}

/// Validates account_id and creates an isolated 0700 directory strictly inside managed_root.
pub fn prepare_managed_home_dir(managed_root: &Path, account_id: &str) -> Result<PathBuf, AgentError> {
    let dir = validate_managed_home_dir(managed_root, account_id)?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| AgentError::internal(format!("Failed to create managed account directory: {e}")))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(&dir, perms).map_err(|e| {
            AgentError::internal(format!("Failed to set permissions on managed account directory: {e}"))
        })?;
    }

    Ok(dir)
}

/// Pure path validation: ensures account_id is strictly ASCII alphanumeric/underscore/hyphen
/// and the resulting path stays directly under managed_root.
pub fn validate_managed_home_dir(managed_root: &Path, account_id: &str) -> Result<PathBuf, AgentError> {
    if account_id.is_empty()
        || account_id.len() > 80
        || !account_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(AgentError::bad_request("Invalid managed account identifier."));
    }
    let candidate = managed_root.join(account_id);
    if !candidate.starts_with(managed_root) {
        return Err(AgentError::bad_request("Managed account path escapes managed root."));
    }
    if candidate
        .strip_prefix(managed_root)
        .map(|rel| {
            rel.components().count() != 1
                || matches!(rel.components().next(), Some(Component::ParentDir | Component::RootDir))
        })
        .unwrap_or(true)
    {
        return Err(AgentError::bad_request(
            "Managed account path must be a direct child of managed root.",
        ));
    }
    Ok(candidate)
}

fn safe_remove_managed_dir(managed_root: &Path, target: &Path) {
    let Ok(canonical_root) = std::fs::canonicalize(managed_root) else {
        return;
    };
    let Ok(canonical_target) = std::fs::canonicalize(target) else {
        return;
    };
    if canonical_target != canonical_root && canonical_target.parent() == Some(canonical_root.as_path()) {
        let _ = std::fs::remove_dir_all(&canonical_target);
    }
}

pub(crate) fn project_codex_unavailable(ctx: &ProviderAccountContext, err: &AgentError) -> ProviderAccountView {
    let cli_installed = aionui_runtime::resolve_command_path("codex").is_some();
    let msg = err.public_message();
    let auth_state = if !cli_installed || msg.contains("RUNTIME_UNAVAILABLE") {
        ProviderAccountAuthState::CliNotInstalled
    } else {
        ProviderAccountAuthState::Error
    };
    ProviderAccountView {
        id: ctx.id.clone(),
        provider: ctx.provider.clone(),
        kind: ctx.kind,
        backend: ctx.backend.clone(),
        label: ctx.label.clone(),
        auth_state,
        auth_method: Some("chatgpt".to_owned()),
        identity_hint: None,
        masked_api_key: None,
        provider_ref_id: None,
        base_url: None,
        plan: None,
        cli_installed: Some(cli_installed),
        cli_version: None,
        models_available: Vec::new(),
        quota: None,
        health: None,
        is_active: ctx.is_active,
        checked_at: Some(aionui_common::now_ms()),
        warnings: vec![msg],
        supported_actions: vec![
            "refresh".to_owned(),
            "activate".to_owned(),
            "login".to_owned(),
            "login_cancel".to_owned(),
            "logout".to_owned(),
            "test".to_owned(),
        ],
    }
}

pub(crate) fn project_codex_view(ctx: &ProviderAccountContext, codex: CodexAccountView) -> ProviderAccountView {
    let auth_state = match codex.account.auth_state {
        CodexAuthState::SignedIn => ProviderAccountAuthState::SignedIn,
        CodexAuthState::SignedOut => ProviderAccountAuthState::SignedOut,
        CodexAuthState::Authenticating => ProviderAccountAuthState::Authenticating,
        CodexAuthState::Error => ProviderAccountAuthState::Error,
        CodexAuthState::Unknown => ProviderAccountAuthState::Unknown,
    };

    let identity_hint = codex.account.email.as_deref().and_then(mask_email);
    let quota = codex.rate_limits.map(|rl| {
        let mut windows = Vec::new();
        let mut credits_balance = None;
        let mut credits_unlimited = None;
        for bucket in rl.buckets {
            if let Some(primary) = bucket.primary {
                windows.push(ProviderQuotaWindow {
                    label: bucket.limit_name.clone().or_else(|| Some(bucket.key.clone())),
                    used_percent: primary.used_percent,
                    resets_at: primary.resets_at,
                    window_duration_mins: primary.window_duration_mins,
                });
            }
            if let Some(secondary) = bucket.secondary {
                windows.push(ProviderQuotaWindow {
                    label: Some(format!(
                        "{} (secondary)",
                        bucket.limit_name.as_deref().unwrap_or(&bucket.key)
                    )),
                    used_percent: secondary.used_percent,
                    resets_at: secondary.resets_at,
                    window_duration_mins: secondary.window_duration_mins,
                });
            }
            if credits_balance.is_none()
                && let Some(credits) = bucket.credits
            {
                credits_balance = credits.balance;
                credits_unlimited = Some(credits.unlimited);
            }
        }
        let availability = match rl.availability {
            CodexUsageAvailability::Available => "available",
            CodexUsageAvailability::Limited => "limited",
            CodexUsageAvailability::Blocked => "blocked",
            CodexUsageAvailability::Unknown => "unknown",
        }
        .to_owned();
        ProviderQuotaView {
            availability: Some(availability),
            ordinary_usage_allowed: rl.ordinary_usage_allowed,
            windows,
            credits_balance,
            credits_unlimited,
            fetched_at: Some(rl.fetched_at),
        }
    });

    let warnings = codex.warnings.into_iter().map(|w| w.message).collect();
    let cli_installed = Some(aionui_runtime::resolve_command_path("codex").is_some());

    ProviderAccountView {
        id: ctx.id.clone(),
        provider: ctx.provider.clone(),
        kind: ctx.kind,
        backend: ctx.backend.clone(),
        label: ctx.label.clone(),
        auth_state,
        auth_method: codex.account.auth_mode.or_else(|| Some("chatgpt".to_owned())),
        identity_hint,
        masked_api_key: None,
        provider_ref_id: None,
        base_url: None,
        plan: codex.account.plan_type,
        cli_installed,
        cli_version: codex.installed_version,
        models_available: Vec::new(),
        quota,
        health: None,
        is_active: ctx.is_active,
        checked_at: if codex.account.updated_at > 0 {
            Some(codex.account.updated_at)
        } else {
            None
        },
        warnings,
        supported_actions: vec![
            "refresh".to_owned(),
            "activate".to_owned(),
            "login".to_owned(),
            "login_cancel".to_owned(),
            "logout".to_owned(),
            "test".to_owned(),
        ],
    }
}

fn project_api_key_view(
    ctx: &ProviderAccountContext,
    row: &Provider,
    encryption_key: &[u8; 32],
) -> ProviderAccountView {
    let mut warnings = Vec::new();
    let masked = match decrypt_string(&row.api_key_encrypted, encryption_key) {
        Ok(plaintext) => mask_api_key(&plaintext),
        Err(_) => {
            warnings.push("Stored API key could not be decrypted.".to_owned());
            None
        }
    };

    let models_available = parse_models_list(&row.models);
    let auth_state = if masked.is_some() && row.enabled {
        ProviderAccountAuthState::Configured
    } else if !row.enabled {
        ProviderAccountAuthState::SignedOut
    } else {
        ProviderAccountAuthState::Unknown
    };

    let health = extract_provider_health(row);
    let supported_actions = vec![
        "refresh".to_owned(),
        "activate".to_owned(),
        "test".to_owned(),
        "rename".to_owned(),
        "delete".to_owned(),
    ];

    ProviderAccountView {
        id: ctx.id.clone(),
        provider: ctx.provider.clone(),
        kind: ProviderAccountKind::ApiKey,
        backend: None,
        label: ctx.label.clone(),
        auth_state,
        auth_method: Some("api_key".to_owned()),
        identity_hint: masked.clone(),
        masked_api_key: masked,
        provider_ref_id: Some(row.id.clone()),
        base_url: Some(row.base_url.clone()),
        plan: None,
        cli_installed: None,
        cli_version: None,
        models_available,
        quota: None,
        health,
        is_active: ctx.is_active,
        checked_at: Some(row.updated_at),
        warnings,
        supported_actions,
    }
}

fn parse_models_list(models_json: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(models_json).unwrap_or_default()
}

fn first_enabled_model(row: &Provider) -> Option<String> {
    let models = parse_models_list(&row.models);
    if models.is_empty() {
        return None;
    }
    let enabled_map: HashMap<String, bool> = row
        .model_enabled
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    models
        .iter()
        .find(|m| *enabled_map.get(*m).unwrap_or(&true))
        .cloned()
        .or_else(|| models.into_iter().next())
}

fn extract_provider_health(row: &Provider) -> Option<ProviderAccountHealthView> {
    let raw = row.model_health.as_deref()?;
    let map: HashMap<String, serde_json::Value> = serde_json::from_str(raw).ok()?;
    let (model, entry) = map.into_iter().next()?;
    let status = entry
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_owned();
    let latency_ms = entry.get("latency").and_then(|v| v.as_u64());
    let message = entry.get("error").and_then(|v| v.as_str()).map(ToOwned::to_owned);
    let checked_at = entry.get("lastCheck").and_then(|v| v.as_i64());
    Some(ProviderAccountHealthView {
        status,
        latency_ms,
        message,
        model: Some(model),
        checked_at,
    })
}

fn map_db_error(err: DbError) -> AgentError {
    match err {
        DbError::NotFound(msg) => AgentError::not_found(msg),
        DbError::Conflict(msg) => AgentError::conflict(msg),
        other => AgentError::internal(other.to_string()),
    }
}

fn map_system_error(err: aionui_system::SystemError) -> AgentError {
    match err {
        aionui_system::SystemError::BadRequest(msg) => AgentError::bad_request(msg),
        aionui_system::SystemError::NotFound(msg) => AgentError::not_found(msg),
        aionui_system::SystemError::Conflict(msg) => AgentError::conflict(msg),
        other => AgentError::internal(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_api_types::CreateProviderRequest;
    use aionui_api_types::WebSocketMessage;
    use aionui_common::CommandSpec;
    use aionui_common::encrypt_string;
    use aionui_db::{
        CreateProviderParams, SqliteProviderAccountRepository, SqliteProviderRepository, init_database_memory,
    };
    use aionui_process::{ManagedProcess, ProcessError, Spawner};
    use aionui_realtime::EventBroadcaster;

    struct NeverSpawner;
    #[async_trait]
    impl Spawner for NeverSpawner {
        async fn spawn(
            &self,
            _spec: CommandSpec,
            _extra_env: &[(String, String)],
            _opaque_owner_tag: &str,
        ) -> Result<Arc<ManagedProcess>, ProcessError> {
            Err(ProcessError::internal("disabled in unit test"))
        }
    }

    struct NoopBroadcaster;
    impl EventBroadcaster for NoopBroadcaster {
        fn broadcast(&self, _event: WebSocketMessage<serde_json::Value>) {}
    }

    async fn build_test_service() -> (ProviderAccountService, Arc<dyn IProviderRepository>, tempfile::TempDir) {
        let db = init_database_memory().await.expect("in-memory db");
        let pool = db.pool().clone();
        let account_repo: Arc<dyn IProviderAccountRepository> =
            Arc::new(SqliteProviderAccountRepository::new(pool.clone()));
        let provider_repo: Arc<dyn IProviderRepository> = Arc::new(SqliteProviderRepository::new(pool));
        let encryption_key = [7u8; 32];
        let provider_service = Arc::new(ProviderService::new(provider_repo.clone(), encryption_key));
        let codex_account = CodexAccountService::new(
            Arc::new(NeverSpawner),
            PathBuf::from("__nonexistent_codex_binary_for_test__"),
            Arc::new(NoopBroadcaster),
            None,
        );
        let tmp = tempfile::tempdir().expect("tempdir");
        let svc = ProviderAccountService::new(
            account_repo,
            provider_repo.clone(),
            provider_service,
            codex_account,
            encryption_key,
            tmp.path().to_path_buf(),
        );
        (svc, provider_repo, tmp)
    }

    #[test]
    fn managed_home_dir_rejects_path_traversal() {
        let root = Path::new("/tmp/workmate/provider-accounts");
        assert!(validate_managed_home_dir(root, "acct_abc123").is_ok());
        assert!(validate_managed_home_dir(root, "../escape").is_err());
        assert!(validate_managed_home_dir(root, "a/b").is_err());
        assert!(validate_managed_home_dir(root, "/etc/passwd").is_err());
        assert!(validate_managed_home_dir(root, "").is_err());
    }

    #[tokio::test]
    async fn empty_db_synthesizes_system_default_accounts() {
        let (svc, _prov_repo, _tmp) = build_test_service().await;
        let res = svc.list("user-1").await.expect("list");

        let group_ids: Vec<&str> = res.groups.iter().map(|g| g.provider.as_str()).collect();
        assert_eq!(
            group_ids,
            vec!["openai", "anthropic", "xai", "google_antigravity", "gemini"]
        );
        assert!(res.priority_notes.iter().any(|n| n.contains("cc-switch")));

        let all_ids: Vec<&str> = res
            .groups
            .iter()
            .flat_map(|g| g.accounts.iter().map(|a| a.id.as_str()))
            .collect();
        assert!(all_ids.contains(&SYS_CODEX_ID));
        assert!(all_ids.contains(&SYS_CLAUDE_ID));
        assert!(all_ids.contains(&SYS_GROK_ID));
        assert!(all_ids.contains(&SYS_ANTIGRAVITY_ID));
    }

    #[tokio::test]
    async fn api_key_is_always_masked_and_syncs_with_providers_table() {
        let (svc, prov_repo, _tmp) = build_test_service().await;
        let secret_key = "sk-proj-ULTRA_SECRET_TOKEN_987654321";
        let encrypted = encrypt_string(secret_key, &[7u8; 32]).unwrap();

        let prov = prov_repo
            .create(CreateProviderParams {
                id: None,
                user_id: "user-1",
                platform: "openai",
                name: "OpenAI Prod Key",
                base_url: "https://api.openai.com/v1",
                api_key_encrypted: &encrypted,
                models: r#"["gpt-4o"]"#,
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
            .unwrap();

        let list = svc.list("user-1").await.unwrap();
        let json = serde_json::to_string(&list).unwrap();
        assert!(
            !json.contains(secret_key),
            "plaintext API key must never appear in JSON"
        );
        assert!(!json.contains("ULTRA_SECRET"), "secret substring must never appear");

        let openai_group = list.groups.iter().find(|g| g.provider == "openai").unwrap();
        let api_acct = openai_group
            .accounts
            .iter()
            .find(|a| a.kind == ProviderAccountKind::ApiKey)
            .expect("synthesized api key account");
        assert_eq!(api_acct.masked_api_key.as_deref(), Some("sk-…4321"));
        assert_eq!(api_acct.provider_ref_id.as_deref(), Some(prov.id.as_str()));

        // Deleting the provider removes the synthesized account row automatically.
        prov_repo.delete("user-1", &prov.id).await.unwrap();
        let list_after = svc.list("user-1").await.unwrap();
        let openai_after = list_after.groups.iter().find(|g| g.provider == "openai").unwrap();
        assert!(
            openai_after
                .accounts
                .iter()
                .all(|a| a.kind != ProviderAccountKind::ApiKey)
        );
    }

    #[tokio::test]
    async fn managed_account_crud_activate_and_system_default_protection() {
        let (svc, _prov_repo, _tmp) = build_test_service().await;

        // Antigravity rejects managed multi-account creation.
        let agy_err = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "antigravity".to_owned(),
                    kind: ProviderAccountKind::CliManaged,
                    backend: None,
                    label: "Agy 2".to_owned(),
                    provider_ref_id: None,
                    api_key_config: None,
                },
            )
            .await;
        assert!(matches!(agy_err, Err(AgentError::BadRequest(_))));

        // System default cannot be renamed or deleted.
        assert!(matches!(
            svc.rename(
                "user-1",
                SYS_CODEX_ID,
                UpdateProviderAccountRequest {
                    label: "Hack".to_owned()
                }
            )
            .await,
            Err(AgentError::BadRequest(_))
        ));
        assert!(matches!(
            svc.delete("user-1", SYS_CODEX_ID, false).await,
            Err(AgentError::BadRequest(_))
        ));

        // Create managed Claude account.
        let created = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "claude".to_owned(),
                    kind: ProviderAccountKind::CliManaged,
                    backend: None,
                    label: "Claude Work".to_owned(),
                    provider_ref_id: None,
                    api_key_config: None,
                },
            )
            .await
            .expect("create managed claude");
        assert_eq!(created.provider, "anthropic");
        assert_eq!(created.backend.as_deref(), Some("claude"));
        let expected_dir = svc.managed_root().join(&created.id);
        assert!(expected_dir.is_dir(), "managed home dir should exist");

        // Activate managed account -> becomes active for claude backend.
        let activated = svc.activate("user-1", &created.id).await.unwrap();
        assert!(activated.account.is_active);
        let list = svc.list("user-1").await.unwrap();
        assert_eq!(
            list.active_selections.get("claude").map(String::as_str),
            Some(created.id.as_str())
        );

        // Switching back to sys:claude clears explicit override.
        let sys_back = svc.activate("user-1", SYS_CLAUDE_ID).await.unwrap();
        assert!(sys_back.account.is_active);
        let list2 = svc.list("user-1").await.unwrap();
        assert_eq!(
            list2.active_selections.get("claude").map(String::as_str),
            Some(SYS_CLAUDE_ID)
        );

        // Rename & delete managed account -> directory cleaned up.
        let renamed = svc
            .rename(
                "user-1",
                &created.id,
                UpdateProviderAccountRequest {
                    label: "Claude Personal".to_owned(),
                },
            )
            .await
            .unwrap();
        assert_eq!(renamed.label, "Claude Personal");

        svc.delete("user-1", &created.id, false).await.unwrap();
        assert!(!expected_dir.exists(), "managed home dir should be removed on delete");
    }

    #[tokio::test]
    async fn api_key_login_returns_coded_unsupported_error() {
        let (svc, _prov_repo, _tmp) = build_test_service().await;
        let created = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "openai".to_owned(),
                    kind: ProviderAccountKind::ApiKey,
                    backend: None,
                    label: "OpenAI Test".to_owned(),
                    provider_ref_id: None,
                    api_key_config: Some(CreateProviderRequest {
                        id: None,
                        platform: "openai".to_owned(),
                        name: "OpenAI Test".to_owned(),
                        base_url: "https://api.openai.com/v1".to_owned(),
                        api_key: "sk-test-1234567890".to_owned(),
                        models: vec!["gpt-4.1".to_owned()],
                        enabled: true,
                        capabilities: Vec::new(),
                        context_limit: None,
                        model_protocols: None,
                        model_enabled: None,
                        model_health: None,
                        model_settings: Default::default(),
                        bedrock_config: None,
                        is_full_url: false,
                    }),
                },
            )
            .await
            .unwrap();
        let err = svc.login_start("user-1", &created.id).await.unwrap_err();
        assert!(matches!(
            err,
            AgentError::Unsupported { ref operation, .. } if operation == "login"
        ));

        let err_logout = svc.logout("user-1", &created.id).await.unwrap_err();
        assert!(matches!(
            err_logout,
            AgentError::Unsupported { ref operation, .. } if operation == "logout"
        ));
    }

    #[tokio::test]
    async fn inline_api_key_creation_masks_key_in_response() {
        let (svc, _prov_repo, _tmp) = build_test_service().await;
        let secret = "xai-very-secret-key-55667788";
        let created = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "grok".to_owned(),
                    kind: ProviderAccountKind::ApiKey,
                    backend: None,
                    label: "Grok Team API".to_owned(),
                    provider_ref_id: None,
                    api_key_config: Some(CreateProviderRequest {
                        id: None,
                        platform: "xai".to_owned(),
                        name: "xAI API".to_owned(),
                        base_url: "https://api.x.ai/v1".to_owned(),
                        api_key: secret.to_owned(),
                        models: vec!["grok-3".to_owned()],
                        enabled: true,
                        capabilities: Vec::new(),
                        context_limit: None,
                        model_protocols: None,
                        model_enabled: None,
                        model_health: None,
                        model_settings: Default::default(),
                        bedrock_config: None,
                        is_full_url: false,
                    }),
                },
            )
            .await
            .expect("create inline api key account");

        assert_eq!(created.provider, "xai");
        assert_eq!(created.masked_api_key.as_deref(), Some("xai…7788"));
        let serialized = serde_json::to_string(&created).unwrap();
        assert!(!serialized.contains(secret));
    }

    #[tokio::test]
    async fn resolve_active_account_env_handles_system_managed_switch_and_tampered_paths() {
        let (svc, _prov_repo, tmp) = build_test_service().await;
        let data_dir = tmp.path();

        let sys_claude = resolve_active_account_env(svc.account_repo.as_ref(), data_dir, "user-1", "claude").await;
        assert!(sys_claude.env_vars.is_empty());
        assert!(!sys_claude.overrides_cc_switch);

        let claude_acct = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "claude".to_owned(),
                    kind: ProviderAccountKind::CliManaged,
                    backend: None,
                    label: "Claude Managed".to_owned(),
                    provider_ref_id: None,
                    api_key_config: None,
                },
            )
            .await
            .unwrap();
        svc.activate("user-1", &claude_acct.id).await.unwrap();

        let resolved_claude = resolve_active_account_env(svc.account_repo.as_ref(), data_dir, "user-1", "claude").await;
        assert_eq!(
            resolved_claude.env_vars,
            vec![(
                "CLAUDE_CONFIG_DIR".to_owned(),
                svc.managed_root().join(&claude_acct.id).to_string_lossy().into_owned()
            )]
        );
        assert!(resolved_claude.overrides_cc_switch);

        svc.activate("user-1", SYS_CLAUDE_ID).await.unwrap();
        let reverted = resolve_active_account_env(svc.account_repo.as_ref(), data_dir, "user-1", "claude").await;
        assert!(reverted.env_vars.is_empty());
        assert!(!reverted.overrides_cc_switch);

        let codex_acct = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "codex".to_owned(),
                    kind: ProviderAccountKind::CliManaged,
                    backend: None,
                    label: "Codex Managed".to_owned(),
                    provider_ref_id: None,
                    api_key_config: None,
                },
            )
            .await
            .unwrap();
        svc.activate("user-1", &codex_acct.id).await.unwrap();
        let resolved_codex = resolve_active_account_env(svc.account_repo.as_ref(), data_dir, "user-1", "codex").await;
        assert_eq!(
            resolved_codex.env_vars,
            vec![(
                "CODEX_HOME".to_owned(),
                svc.managed_root().join(&codex_acct.id).to_string_lossy().into_owned()
            )]
        );
        assert!(!resolved_codex.overrides_cc_switch);

        let grok_acct = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "grok".to_owned(),
                    kind: ProviderAccountKind::CliManaged,
                    backend: None,
                    label: "Grok Managed".to_owned(),
                    provider_ref_id: None,
                    api_key_config: None,
                },
            )
            .await
            .unwrap();
        svc.activate("user-1", &grok_acct.id).await.unwrap();
        let resolved_grok = resolve_active_account_env(svc.account_repo.as_ref(), data_dir, "user-1", "grok").await;
        assert_eq!(
            resolved_grok.env_vars,
            vec![(
                "GROK_HOME".to_owned(),
                svc.managed_root().join(&grok_acct.id).to_string_lossy().into_owned()
            )]
        );
        assert!(!resolved_grok.overrides_cc_switch);
    }

    #[test]
    fn failover_selection_handles_confirmed_exhausted_expired_window_and_no_fallback() {
        let now = 1_700_000_000_000i64; // ms
        let future_reset_sec = (now / 1000) + 3600;
        let past_reset_sec = (now / 1000) - 60;

        let exhausted_quota = Some(ProviderQuotaView {
            availability: Some("limited".to_owned()),
            ordinary_usage_allowed: Some(false),
            windows: vec![ProviderQuotaWindow {
                label: Some("5h".to_owned()),
                used_percent: 100,
                resets_at: Some(future_reset_sec),
                window_duration_mins: Some(300),
            }],
            credits_balance: None,
            credits_unlimited: None,
            fetched_at: Some(now),
        });

        let expired_exhausted_quota = Some(ProviderQuotaView {
            availability: Some("limited".to_owned()),
            ordinary_usage_allowed: Some(false),
            windows: vec![ProviderQuotaWindow {
                label: Some("5h".to_owned()),
                used_percent: 100,
                resets_at: Some(past_reset_sec),
                window_duration_mins: Some(300),
            }],
            credits_balance: None,
            credits_unlimited: None,
            fetched_at: Some(now),
        });

        let healthy_70 = Some(ProviderQuotaView {
            availability: Some("available".to_owned()),
            ordinary_usage_allowed: Some(true),
            windows: vec![ProviderQuotaWindow {
                label: Some("5h".to_owned()),
                used_percent: 70,
                resets_at: Some(future_reset_sec),
                window_duration_mins: Some(300),
            }],
            credits_balance: None,
            credits_unlimited: None,
            fetched_at: Some(now),
        });

        let healthy_20 = Some(ProviderQuotaView {
            availability: Some("available".to_owned()),
            ordinary_usage_allowed: Some(true),
            windows: vec![ProviderQuotaWindow {
                label: Some("5h".to_owned()),
                used_percent: 20,
                resets_at: Some(future_reset_sec),
                window_duration_mins: Some(300),
            }],
            credits_balance: None,
            credits_unlimited: None,
            fetched_at: Some(now),
        });

        // 1. Confirmed 100% exhausted -> picks healthy logged-in account with lowest used_percent.
        let candidates = vec![
            FailoverAccountCandidate {
                id: "acct_active".to_owned(),
                auth_state: ProviderAccountAuthState::SignedIn,
                quota: exhausted_quota.clone(),
            },
            FailoverAccountCandidate {
                id: "acct_signed_out".to_owned(),
                auth_state: ProviderAccountAuthState::SignedOut,
                quota: healthy_20.clone(),
            },
            FailoverAccountCandidate {
                id: "acct_busy".to_owned(),
                auth_state: ProviderAccountAuthState::SignedIn,
                quota: healthy_70.clone(),
            },
            FailoverAccountCandidate {
                id: "acct_best".to_owned(),
                auth_state: ProviderAccountAuthState::SignedIn,
                quota: healthy_20.clone(),
            },
        ];
        let picked = select_failover_candidate("acct_active", &candidates, now).expect("should pick fallback");
        assert_eq!(picked.id, "acct_best");

        // 2. Expired reset window -> does NOT switch.
        let expired_candidates = vec![
            FailoverAccountCandidate {
                id: "acct_active".to_owned(),
                auth_state: ProviderAccountAuthState::SignedIn,
                quota: expired_exhausted_quota,
            },
            FailoverAccountCandidate {
                id: "acct_best".to_owned(),
                auth_state: ProviderAccountAuthState::SignedIn,
                quota: healthy_20.clone(),
            },
        ];
        assert!(select_failover_candidate("acct_active", &expired_candidates, now).is_none());

        // 3. Unavailable quota (None) -> does NOT switch.
        let no_quota_candidates = vec![
            FailoverAccountCandidate {
                id: "acct_active".to_owned(),
                auth_state: ProviderAccountAuthState::SignedIn,
                quota: None,
            },
            FailoverAccountCandidate {
                id: "acct_best".to_owned(),
                auth_state: ProviderAccountAuthState::SignedIn,
                quota: healthy_20,
            },
        ];
        assert!(select_failover_candidate("acct_active", &no_quota_candidates, now).is_none());

        // 4. No healthy fallback (only signed-out or exhausted peers) -> returns None gracefully.
        let no_fallback_candidates = vec![
            FailoverAccountCandidate {
                id: "acct_active".to_owned(),
                auth_state: ProviderAccountAuthState::SignedIn,
                quota: exhausted_quota.clone(),
            },
            FailoverAccountCandidate {
                id: "acct_signed_out".to_owned(),
                auth_state: ProviderAccountAuthState::SignedOut,
                quota: None,
            },
            FailoverAccountCandidate {
                id: "acct_also_exhausted".to_owned(),
                auth_state: ProviderAccountAuthState::SignedIn,
                quota: exhausted_quota,
            },
        ];
        assert!(select_failover_candidate("acct_active", &no_fallback_candidates, now).is_none());
    }

    #[tokio::test]
    async fn policy_crud_rejects_single_account_provider_and_surfaces_in_list() {
        let (svc, _prov_repo, _tmp) = build_test_service().await;

        // Default is false for all providers.
        let list = svc.list("user-1").await.unwrap();
        for g in &list.groups {
            assert!(!g.auto_switch_on_quota_exhausted, "{} should default false", g.provider);
        }

        // Toggle via backend alias ("codex" -> "openai").
        let updated = svc
            .update_policy(
                "user-1",
                "codex",
                UpdateProviderAccountPolicyRequest {
                    auto_switch_on_quota_exhausted: true,
                },
            )
            .await
            .unwrap();
        assert_eq!(updated.provider, "openai");
        assert!(updated.auto_switch_on_quota_exhausted);
        assert!(updated.updated_at.is_some());

        let list2 = svc.list("user-1").await.unwrap();
        let openai = list2.groups.iter().find(|g| g.provider == "openai").unwrap();
        assert!(openai.auto_switch_on_quota_exhausted);
        let anthropic = list2.groups.iter().find(|g| g.provider == "anthropic").unwrap();
        assert!(!anthropic.auto_switch_on_quota_exhausted);

        // Single-account provider (antigravity) is rejected cleanly.
        let err = svc
            .update_policy(
                "user-1",
                "antigravity",
                UpdateProviderAccountPolicyRequest {
                    auto_switch_on_quota_exhausted: true,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(err, AgentError::BadRequest(_)));
    }

    #[tokio::test]
    async fn resolve_active_account_env_respects_opt_in_policy_and_auto_fails_over() {
        let (svc, _prov_repo, tmp) = build_test_service().await;
        let data_dir = tmp.path();

        let acct_a = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "codex".to_owned(),
                    kind: ProviderAccountKind::CliManaged,
                    backend: None,
                    label: "Codex A".to_owned(),
                    provider_ref_id: None,
                    api_key_config: None,
                },
            )
            .await
            .unwrap();
        let acct_b = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "codex".to_owned(),
                    kind: ProviderAccountKind::CliManaged,
                    backend: None,
                    label: "Codex B".to_owned(),
                    provider_ref_id: None,
                    api_key_config: None,
                },
            )
            .await
            .unwrap();

        svc.activate("user-1", &acct_a.id).await.unwrap();

        let future_reset_sec = (now_ms() / 1000) + 7200;
        let exhausted_status = serde_json::json!({
            "auth_state": "signed_in",
            "quota": {
                "availability": "limited",
                "ordinary_usage_allowed": false,
                "windows": [{
                    "label": "5h",
                    "used_percent": 100,
                    "resets_at": future_reset_sec,
                    "window_duration_mins": 300
                }]
            }
        })
        .to_string();
        let healthy_status = serde_json::json!({
            "auth_state": "signed_in",
            "quota": {
                "availability": "available",
                "ordinary_usage_allowed": true,
                "windows": [{
                    "label": "5h",
                    "used_percent": 15,
                    "resets_at": future_reset_sec,
                    "window_duration_mins": 300
                }]
            }
        })
        .to_string();

        svc.account_repo
            .update_cached_status("user-1", &acct_a.id, Some(&exhausted_status), Some(now_ms()))
            .await
            .unwrap();
        svc.account_repo
            .update_cached_status("user-1", &acct_b.id, Some(&healthy_status), Some(now_ms()))
            .await
            .unwrap();

        // With opt-in policy DISABLED (default), resolve_active_account_env keeps acct_a.
        let env_disabled = resolve_active_account_env(svc.account_repo.as_ref(), data_dir, "user-1", "codex").await;
        assert_eq!(env_disabled.account_id.as_deref(), Some(acct_a.id.as_str()));

        // Enable opt-in policy for openai/codex -> auto-fails over to acct_b!
        svc.update_policy(
            "user-1",
            "codex",
            UpdateProviderAccountPolicyRequest {
                auto_switch_on_quota_exhausted: true,
            },
        )
        .await
        .unwrap();

        let env_enabled = resolve_active_account_env(svc.account_repo.as_ref(), data_dir, "user-1", "codex").await;
        assert_eq!(env_enabled.account_id.as_deref(), Some(acct_b.id.as_str()));
        assert_eq!(
            env_enabled.env_vars,
            vec![(
                "CODEX_HOME".to_owned(),
                svc.managed_root().join(&acct_b.id).to_string_lossy().into_owned()
            )]
        );

        // Selection in DB was persisted to acct_b.
        let sel = svc
            .account_repo
            .get_selection("user-1", "codex")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sel.account_id, acct_b.id);
    }

    #[tokio::test]
    async fn activate_reports_running_sessions_for_matching_user_and_backend() {
        struct StubTaskManager {
            entries: Vec<(String, String, String)>, // (user_id, backend, conv_id)
        }

        #[async_trait]
        impl IWorkerTaskManager for StubTaskManager {
            fn get_task(&self, _conversation_id: &str) -> Option<crate::agent_task::AgentInstance> {
                None
            }
            async fn get_or_build_task(
                &self,
                _conversation_id: &str,
                _options: crate::types::BuildTaskOptions,
            ) -> Result<crate::agent_task::AgentInstance, AgentError> {
                Err(AgentError::internal("unused"))
            }
            fn kill(
                &self,
                _conversation_id: &str,
                _reason: Option<aionui_common::AgentKillReason>,
            ) -> Result<(), AgentError> {
                Ok(())
            }
            fn kill_and_wait(
                &self,
                _conversation_id: &str,
                _reason: Option<aionui_common::AgentKillReason>,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
                Box::pin(async {})
            }
            async fn clear(&self) {}
            fn active_count(&self) -> usize {
                self.entries.len()
            }
            fn active_conversation_ids_for_backend(&self, user_id: &str, backend: &str) -> Vec<String> {
                let mut ids: Vec<String> = self
                    .entries
                    .iter()
                    .filter(|(u, b, _)| u == user_id && b.eq_ignore_ascii_case(backend))
                    .map(|(_, _, cid)| cid.clone())
                    .collect();
                ids.sort();
                ids
            }
            fn collect_idle(&self, _idle_threshold_ms: aionui_common::TimestampMs) -> Vec<String> {
                Vec::new()
            }
        }

        let (svc, _prov_repo, _tmp) = build_test_service().await;
        let wtm: Arc<dyn IWorkerTaskManager> = Arc::new(StubTaskManager {
            entries: vec![
                ("user-1".to_owned(), "claude".to_owned(), "conv-z".to_owned()),
                ("user-1".to_owned(), "claude".to_owned(), "conv-a".to_owned()),
                ("user-2".to_owned(), "claude".to_owned(), "conv-other-user".to_owned()),
                ("user-1".to_owned(), "codex".to_owned(), "conv-codex".to_owned()),
            ],
        });
        let svc = svc.with_worker_task_manager(wtm);

        let claude_acct = svc
            .create(
                "user-1",
                CreateProviderAccountRequest {
                    provider: "claude".to_owned(),
                    kind: ProviderAccountKind::CliManaged,
                    backend: None,
                    label: "Claude Work".to_owned(),
                    provider_ref_id: None,
                    api_key_config: None,
                },
            )
            .await
            .unwrap();

        let resp = svc.activate("user-1", &claude_acct.id).await.unwrap();
        assert!(resp.account.is_active);
        assert_eq!(resp.restart_required_session_ids, vec!["conv-a", "conv-z"]);
        assert_eq!(resp.restart_required_session_count, 2);
    }
}
