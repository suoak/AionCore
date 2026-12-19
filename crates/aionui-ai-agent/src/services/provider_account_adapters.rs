//! Concrete AI provider account adapters for Codex, Claude, Antigravity, and Grok.
//!
//! Security & honesty invariants:
//! - Never read, copy, or rewrite any CLI credential store or system keychain.
//! - Only use official CLI subcommands and official isolated home/config env vars
//!   (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, `GROK_HOME`).
//! - Managed directories are strictly validated inside `<data_dir>/provider-accounts/`
//!   before any env var is constructed.
//! - Never fabricate `SignedIn` or zeroed quota when a provider cannot be probed
//!   non-interactively.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aionui_api_types::{
    ProviderAccountAuthState, ProviderAccountKind, ProviderAccountLoginResponse, ProviderAccountView,
    TestProviderAccountResponse, mask_email,
};
use aionui_common::now_ms;
use async_trait::async_trait;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify, RwLock, oneshot};

use crate::error::AgentError;
use crate::services::codex_account::CodexAccountService;
use crate::services::provider_account::{
    ProviderAccountAdapter, ProviderAccountContext, project_codex_unavailable, project_codex_view,
    validate_managed_home_dir,
};

const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_LOGIN_INITIAL_WAIT: Duration = Duration::from_millis(1500);

/// Result of running a single non-interactive CLI probe/command.
#[derive(Debug, Clone)]
pub struct CliExecOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

async fn run_cli_command(
    program: &Path,
    args: &[&str],
    env: &[(String, String)],
    timeout: Duration,
) -> Result<CliExecOutput, AgentError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in env {
        cmd.env(k, v);
    }

    let output = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| AgentError::timeout(format!("Command '{}' timed out", program.display())))?
        .map_err(|err| {
            AgentError::bad_gateway(format!(
                "RUNTIME_UNAVAILABLE: failed to execute '{}': {err}",
                program.display()
            ))
        })?;

    Ok(CliExecOutput {
        exit_code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Validates that a `cli_managed` account's directory is strictly contained inside `managed_root`
/// (and if it exists on disk, its canonical path stays a direct child of canonical `managed_root`).
pub(crate) fn validate_managed_dir_for_env(
    managed_root: &Path,
    ctx: &ProviderAccountContext,
) -> Result<Option<PathBuf>, AgentError> {
    if ctx.kind != ProviderAccountKind::CliManaged {
        return Ok(None);
    }
    let expected = validate_managed_home_dir(managed_root, &ctx.id)?;
    if let Some(stored) = ctx.home_dir.as_ref()
        && stored != &expected
    {
        return Err(AgentError::bad_request(
            "Managed account home directory does not match expected isolated path.",
        ));
    }
    if expected.exists() && managed_root.exists() {
        let canonical_root = std::fs::canonicalize(managed_root)
            .map_err(|e| AgentError::internal(format!("Failed to canonicalize managed root: {e}")))?;
        let canonical_dir = std::fs::canonicalize(&expected)
            .map_err(|e| AgentError::internal(format!("Failed to canonicalize managed dir: {e}")))?;
        if canonical_dir.parent() != Some(canonical_root.as_path()) {
            return Err(AgentError::bad_request(
                "Managed account directory escapes managed root via symlink.",
            ));
        }
    }
    Ok(Some(expected))
}

/// Extracts the first http/https URL from CLI output text.
pub fn extract_auth_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned =
            token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | ',' | ';'));
        if cleaned.starts_with("https://") || cleaned.starts_with("http://") {
            let trimmed = cleaned.trim_end_matches('.');
            if trimmed.len() > "https://".len() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

/// Extracts an OAuth device verification code (e.g. `ABCD-1234`) when printed by a CLI.
pub fn extract_device_code(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("code") && !lower.contains("device") && !lower.contains("enter") {
        return None;
    }
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
        if let Some((left, right)) = cleaned.split_once('-')
            && (3..=6).contains(&left.len())
            && (3..=6).contains(&right.len())
            && left.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && right.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
            && (left.chars().any(|c| c.is_ascii_alphabetic()) || right.chars().any(|c| c.is_ascii_alphabetic()))
        {
            return Some(cleaned.to_owned());
        }
    }
    None
}

/// Finds the first email address in CLI output and returns its masked form.
pub fn extract_masked_email_from_text(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let cleaned = token.trim_matches(|c: char| {
            matches!(
                c,
                '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | ',' | ';' | ':' | '.'
            )
        });
        if let Some((local, domain)) = cleaned.split_once('@')
            && !local.is_empty()
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
            && !cleaned.contains("://")
        {
            return mask_email(cleaned);
        }
    }
    None
}

fn sanitize_cli_message(stdout: &str, stderr: &str) -> String {
    let raw = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("CLI command failed");
    let mut sanitized = raw.to_owned();
    for secret_prefix in ["Bearer ", "sk-", "xai-", "token=", "access_token=", "refresh_token="] {
        if let Some(idx) = sanitized.find(secret_prefix) {
            sanitized.truncate(idx + secret_prefix.len());
            sanitized.push_str("[REDACTED]");
        }
    }
    if sanitized.len() > 240 {
        sanitized.truncate(240);
        sanitized.push('…');
    }
    sanitized
}

struct ActiveCliLogin {
    cancel_tx: Option<oneshot::Sender<()>>,
    finished: Arc<AtomicBool>,
}

/// Manages long-lived interactive CLI login child processes (e.g. `claude auth login`,
/// `agy login`, `grok login`) so they can emit auth URLs and be cancelled cleanly.
#[derive(Default)]
pub struct CliLoginManager {
    active: Mutex<HashMap<String, ActiveCliLogin>>,
}

impl CliLoginManager {
    pub async fn is_active(&self, account_id: &str) -> bool {
        let mut guard = self.active.lock().await;
        if let Some(entry) = guard.get(account_id) {
            if entry.finished.load(Ordering::Relaxed) {
                guard.remove(account_id);
                return false;
            }
            return true;
        }
        false
    }

    pub async fn cancel(&self, account_id: &str) -> bool {
        let mut guard = self.active.lock().await;
        if let Some(mut entry) = guard.remove(account_id) {
            if let Some(tx) = entry.cancel_tx.take() {
                let _ = tx.send(());
            }
            return true;
        }
        false
    }

    pub async fn start(
        &self,
        account_id: &str,
        program: &Path,
        args: &[&str],
        env: &[(String, String)],
        initial_wait: Duration,
    ) -> Result<ProviderAccountLoginResponse, AgentError> {
        let _ = self.cancel(account_id).await;

        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (k, v) in env {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|err| {
            AgentError::bad_gateway(format!(
                "RUNTIME_UNAVAILABLE: failed to start '{}': {err}",
                program.display()
            ))
        })?;

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let login_id = uuid::Uuid::new_v4().to_string();
        let finished = Arc::new(AtomicBool::new(false));
        let exit_code_slot: Arc<RwLock<Option<i32>>> = Arc::new(RwLock::new(None));
        let auth_url_slot: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
        let device_code_slot: Arc<RwLock<Option<String>>> = Arc::new(RwLock::new(None));
        let last_output_slot: Arc<RwLock<String>> = Arc::new(RwLock::new(String::new()));
        let notify = Arc::new(Notify::new());

        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();

        if let Some(out) = stdout {
            let url_slot = auth_url_slot.clone();
            let code_slot = device_code_slot.clone();
            let out_slot = last_output_slot.clone();
            let n = notify.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(out).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(url) = extract_auth_url(&line) {
                        let mut guard = url_slot.write().await;
                        if guard.is_none() {
                            *guard = Some(url);
                            n.notify_waiters();
                        }
                    }
                    if let Some(code) = extract_device_code(&line) {
                        let mut guard = code_slot.write().await;
                        if guard.is_none() {
                            *guard = Some(code);
                            n.notify_waiters();
                        }
                    }
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        *out_slot.write().await = trimmed.to_owned();
                    }
                }
            });
        }

        if let Some(err_stream) = stderr {
            let url_slot = auth_url_slot.clone();
            let code_slot = device_code_slot.clone();
            let out_slot = last_output_slot.clone();
            let n = notify.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(err_stream).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    if let Some(url) = extract_auth_url(&line) {
                        let mut guard = url_slot.write().await;
                        if guard.is_none() {
                            *guard = Some(url);
                            n.notify_waiters();
                        }
                    }
                    if let Some(code) = extract_device_code(&line) {
                        let mut guard = code_slot.write().await;
                        if guard.is_none() {
                            *guard = Some(code);
                            n.notify_waiters();
                        }
                    }
                    let trimmed = line.trim();
                    if !trimmed.is_empty() {
                        *out_slot.write().await = trimmed.to_owned();
                    }
                }
            });
        }

        let finished_bg = finished.clone();
        let exit_bg = exit_code_slot.clone();
        let notify_bg = notify.clone();
        tokio::spawn(async move {
            tokio::select! {
                status = child.wait() => {
                    if let Ok(st) = status {
                        *exit_bg.write().await = st.code();
                    }
                    finished_bg.store(true, Ordering::Relaxed);
                    notify_bg.notify_waiters();
                }
                _ = &mut cancel_rx => {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    finished_bg.store(true, Ordering::Relaxed);
                    notify_bg.notify_waiters();
                }
            }
        });

        // Wait briefly for either an auth URL / device code to appear or quick exit.
        let deadline = tokio::time::Instant::now() + initial_wait;
        loop {
            let done = finished.load(Ordering::Relaxed);
            let has_url = auth_url_slot.read().await.is_some();
            let has_code = device_code_slot.read().await.is_some();
            if done || has_url || has_code {
                break;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let _ = tokio::time::timeout(remaining, notify.notified()).await;
        }

        let auth_url = auth_url_slot.read().await.clone();
        let device_code = device_code_slot.read().await.clone();

        if finished.load(Ordering::Relaxed) {
            let exit_code = *exit_code_slot.read().await;
            if exit_code == Some(0) {
                return Ok(ProviderAccountLoginResponse {
                    account_id: account_id.to_owned(),
                    login_id: Some(login_id),
                    auth_url,
                    device_code,
                    status: "completed".to_owned(),
                });
            }
            let detail = last_output_slot.read().await.clone();
            return Err(AgentError::bad_gateway(format!(
                "LOGIN_FAILED: {}",
                sanitize_cli_message("", &detail)
            )));
        }

        self.active.lock().await.insert(
            account_id.to_owned(),
            ActiveCliLogin {
                cancel_tx: Some(cancel_tx),
                finished,
            },
        );

        Ok(ProviderAccountLoginResponse {
            account_id: account_id.to_owned(),
            login_id: Some(login_id),
            auth_url,
            device_code,
            status: "pending".to_owned(),
        })
    }
}

// ============================================================================
// 1. ChatGPT / Codex adapter (cli_system + cli_managed via isolated CODEX_HOME)
// ============================================================================

pub struct CodexAdapter {
    system_service: Arc<CodexAccountService>,
    managed_services: Mutex<HashMap<String, Arc<CodexAccountService>>>,
    managed_root: PathBuf,
}

impl CodexAdapter {
    pub fn new(system_service: Arc<CodexAccountService>, managed_root: PathBuf) -> Self {
        Self {
            system_service,
            managed_services: Mutex::new(HashMap::new()),
            managed_root,
        }
    }

    pub async fn evict_managed(&self, account_id: &str) {
        self.managed_services.lock().await.remove(account_id);
    }

    async fn service_for(&self, ctx: &ProviderAccountContext) -> Result<Arc<CodexAccountService>, AgentError> {
        match ctx.kind {
            ProviderAccountKind::CliSystem => Ok(self.system_service.clone()),
            ProviderAccountKind::CliManaged => {
                let dir = validate_managed_dir_for_env(&self.managed_root, ctx)?
                    .ok_or_else(|| AgentError::bad_request("Managed Codex account missing isolated home directory."))?;
                let mut map = self.managed_services.lock().await;
                if let Some(existing) = map.get(&ctx.id) {
                    return Ok(existing.clone());
                }
                let svc = self.system_service.for_codex_home(dir);
                map.insert(ctx.id.clone(), svc.clone());
                Ok(svc)
            }
            ProviderAccountKind::ApiKey => Err(AgentError::bad_request(
                "CodexAdapter does not handle API-key accounts.",
            )),
        }
    }
}

#[async_trait]
impl ProviderAccountAdapter for CodexAdapter {
    async fn view(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let svc = self.service_for(ctx).await?;
        match svc.view().await {
            Ok(codex) => Ok(project_codex_view(ctx, codex)),
            Err(err) => Ok(project_codex_unavailable(ctx, &err)),
        }
    }

    async fn refresh(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let svc = self.service_for(ctx).await?;
        match svc.refresh().await {
            Ok(codex) => Ok(project_codex_view(ctx, codex)),
            Err(err) => Ok(project_codex_unavailable(ctx, &err)),
        }
    }

    async fn login_start(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountLoginResponse, AgentError> {
        let svc = self.service_for(ctx).await?;
        let started = svc.start_chatgpt_login().await?;
        let login_id = started.account.active_login.map(|a| a.login_id);
        Ok(ProviderAccountLoginResponse {
            account_id: ctx.id.clone(),
            login_id,
            auth_url: Some(started.authorization_url),
            device_code: None,
            status: "pending".to_owned(),
        })
    }

    async fn login_cancel(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let svc = self.service_for(ctx).await?;
        let codex = svc.cancel_login().await?;
        Ok(project_codex_view(ctx, codex))
    }

    async fn logout(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let svc = self.service_for(ctx).await?;
        let codex = svc.logout().await?;
        Ok(project_codex_view(ctx, codex))
    }

    async fn test_connection(
        &self,
        ctx: &ProviderAccountContext,
        _model: Option<&str>,
    ) -> Result<TestProviderAccountResponse, AgentError> {
        let started = Instant::now();
        let view = self.refresh(ctx).await?;
        let ok = view.auth_state == ProviderAccountAuthState::SignedIn;
        let status = match view.auth_state {
            ProviderAccountAuthState::SignedIn => "signed_in",
            ProviderAccountAuthState::SignedOut => "signed_out",
            ProviderAccountAuthState::CliNotInstalled => "cli_not_installed",
            ProviderAccountAuthState::Authenticating => "authenticating",
            _ => "error",
        }
        .to_owned();
        let message = if ok {
            "Codex account is signed in and reachable.".to_owned()
        } else {
            view.warnings
                .first()
                .cloned()
                .unwrap_or_else(|| "Codex account is not signed in.".to_owned())
        };
        Ok(TestProviderAccountResponse {
            account_id: ctx.id.clone(),
            ok,
            status,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            message,
            model: None,
        })
    }
}

// ============================================================================
// 2. Claude Code adapter (cli_system + cli_managed via CLAUDE_CONFIG_DIR)
// ============================================================================

#[derive(Debug, Deserialize)]
struct ClaudeAuthStatusJson {
    #[serde(default, alias = "loggedIn", alias = "logged_in", alias = "authenticated")]
    logged_in: Option<bool>,
    #[serde(default, alias = "authMethod", alias = "auth_method")]
    auth_method: Option<String>,
    #[serde(default, alias = "apiProvider", alias = "api_provider")]
    api_provider: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default, alias = "orgName", alias = "org_name")]
    org_name: Option<String>,
    #[serde(
        default,
        alias = "subscriptionType",
        alias = "subscription_type",
        alias = "plan",
        alias = "billingType"
    )]
    subscription_type: Option<String>,
}

fn claude_supported_actions() -> Vec<String> {
    vec![
        "refresh".to_owned(),
        "activate".to_owned(),
        "login".to_owned(),
        "login_cancel".to_owned(),
        "logout".to_owned(),
        "test".to_owned(),
    ]
}

fn parse_claude_json(stdout: &str) -> Option<ClaudeAuthStatusJson> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = serde_json::from_str::<ClaudeAuthStatusJson>(trimmed) {
        return Some(parsed);
    }
    // Fallback: extract first JSON object if CLI printed a banner line before JSON.
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<ClaudeAuthStatusJson>(&trimmed[start..=end]).ok()
}

/// Pure parser for `claude auth status` CLI output.
pub fn parse_claude_auth_status(
    output: &CliExecOutput,
    ctx: &ProviderAccountContext,
    is_authenticating: bool,
) -> ProviderAccountView {
    let now = now_ms();
    if let Some(parsed) = parse_claude_json(&output.stdout) {
        let method = parsed
            .auth_method
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let signed_in = match parsed.logged_in {
            Some(v) => v,
            None => method
                .as_deref()
                .map(|m| !m.eq_ignore_ascii_case("none"))
                .unwrap_or(false),
        };
        let auth_state = if signed_in {
            ProviderAccountAuthState::SignedIn
        } else if is_authenticating {
            ProviderAccountAuthState::Authenticating
        } else {
            ProviderAccountAuthState::SignedOut
        };
        let identity_hint = parsed.email.as_deref().and_then(mask_email);
        let plan = match (
            parsed
                .subscription_type
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            parsed.org_name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
        ) {
            (Some(sub), Some(org)) => Some(format!("{sub} ({org})")),
            (Some(sub), None) => Some(sub.to_owned()),
            (None, Some(org)) => Some(org.to_owned()),
            (None, None) => None,
        };
        let auth_method = method.or(parsed.api_provider);

        return ProviderAccountView {
            id: ctx.id.clone(),
            provider: ctx.provider.clone(),
            kind: ctx.kind,
            backend: ctx.backend.clone(),
            label: ctx.label.clone(),
            auth_state,
            auth_method,
            identity_hint,
            masked_api_key: None,
            provider_ref_id: None,
            base_url: None,
            plan,
            cli_installed: Some(true),
            cli_version: None,
            models_available: Vec::new(),
            quota: None,
            health: None,
            is_active: ctx.is_active,
            checked_at: Some(now),
            warnings: Vec::new(),
            supported_actions: claude_supported_actions(),
        };
    }

    let auth_state = if is_authenticating {
        ProviderAccountAuthState::Authenticating
    } else {
        ProviderAccountAuthState::Error
    };
    let detail = sanitize_cli_message(&output.stdout, &output.stderr);
    ProviderAccountView {
        id: ctx.id.clone(),
        provider: ctx.provider.clone(),
        kind: ctx.kind,
        backend: ctx.backend.clone(),
        label: ctx.label.clone(),
        auth_state,
        auth_method: None,
        identity_hint: None,
        masked_api_key: None,
        provider_ref_id: None,
        base_url: None,
        plan: None,
        cli_installed: Some(true),
        cli_version: None,
        models_available: Vec::new(),
        quota: None,
        health: None,
        is_active: ctx.is_active,
        checked_at: Some(now),
        warnings: vec![format!("Failed to parse 'claude auth status' output: {detail}")],
        supported_actions: claude_supported_actions(),
    }
}

pub struct ClaudeCliAdapter {
    managed_root: PathBuf,
    binary_override: Option<PathBuf>,
    probe_timeout: Duration,
    login_initial_wait: Duration,
    login_manager: CliLoginManager,
    cache: RwLock<HashMap<String, ProviderAccountView>>,
}

impl ClaudeCliAdapter {
    pub fn new(managed_root: PathBuf) -> Self {
        Self {
            managed_root,
            binary_override: None,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            login_initial_wait: DEFAULT_LOGIN_INITIAL_WAIT,
            login_manager: CliLoginManager::default(),
            cache: RwLock::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub fn with_binary_override(managed_root: PathBuf, binary: PathBuf) -> Self {
        Self {
            managed_root,
            binary_override: Some(binary),
            probe_timeout: Duration::from_secs(5),
            login_initial_wait: Duration::from_millis(500),
            login_manager: CliLoginManager::default(),
            cache: RwLock::new(HashMap::new()),
        }
    }

    fn resolve_binary(&self) -> Option<PathBuf> {
        if let Some(over) = self.binary_override.as_ref() {
            return over.exists().then(|| over.clone());
        }
        aionui_runtime::resolve_command_path("claude")
    }

    fn env_for(&self, ctx: &ProviderAccountContext) -> Result<Vec<(String, String)>, AgentError> {
        match validate_managed_dir_for_env(&self.managed_root, ctx)? {
            Some(dir) => Ok(vec![(
                "CLAUDE_CONFIG_DIR".to_owned(),
                dir.to_string_lossy().into_owned(),
            )]),
            None => Ok(Vec::new()),
        }
    }

    fn cli_missing_view(&self, ctx: &ProviderAccountContext) -> ProviderAccountView {
        ProviderAccountView {
            id: ctx.id.clone(),
            provider: ctx.provider.clone(),
            kind: ctx.kind,
            backend: ctx.backend.clone(),
            label: ctx.label.clone(),
            auth_state: ProviderAccountAuthState::CliNotInstalled,
            auth_method: None,
            identity_hint: None,
            masked_api_key: None,
            provider_ref_id: None,
            base_url: None,
            plan: None,
            cli_installed: Some(false),
            cli_version: None,
            models_available: Vec::new(),
            quota: None,
            health: None,
            is_active: ctx.is_active,
            checked_at: Some(now_ms()),
            warnings: vec!["CLI binary 'claude' is not installed on PATH.".to_owned()],
            supported_actions: claude_supported_actions(),
        }
    }

    async fn probe(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let Some(program) = self.resolve_binary() else {
            let v = self.cli_missing_view(ctx);
            self.cache.write().await.insert(ctx.id.clone(), v.clone());
            return Ok(v);
        };
        let env = self.env_for(ctx)?;
        let is_auth = self.login_manager.is_active(&ctx.id).await;
        let view = match run_cli_command(&program, &["auth", "status"], &env, self.probe_timeout).await {
            Ok(out) => parse_claude_auth_status(&out, ctx, is_auth),
            Err(err) => ProviderAccountView {
                id: ctx.id.clone(),
                provider: ctx.provider.clone(),
                kind: ctx.kind,
                backend: ctx.backend.clone(),
                label: ctx.label.clone(),
                auth_state: if is_auth {
                    ProviderAccountAuthState::Authenticating
                } else {
                    ProviderAccountAuthState::Error
                },
                auth_method: None,
                identity_hint: None,
                masked_api_key: None,
                provider_ref_id: None,
                base_url: None,
                plan: None,
                cli_installed: Some(true),
                cli_version: None,
                models_available: Vec::new(),
                quota: None,
                health: None,
                is_active: ctx.is_active,
                checked_at: Some(now_ms()),
                warnings: vec![err.public_message()],
                supported_actions: claude_supported_actions(),
            },
        };
        self.cache.write().await.insert(ctx.id.clone(), view.clone());
        Ok(view)
    }
}

#[async_trait]
impl ProviderAccountAdapter for ClaudeCliAdapter {
    async fn view(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        if let Some(mut cached) = self.cache.read().await.get(&ctx.id).cloned() {
            cached.is_active = ctx.is_active;
            cached.label = ctx.label.clone();
            return Ok(cached);
        }
        self.probe(ctx).await
    }

    async fn refresh(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        self.probe(ctx).await
    }

    async fn login_start(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountLoginResponse, AgentError> {
        let Some(program) = self.resolve_binary() else {
            return Err(AgentError::bad_gateway(
                "RUNTIME_UNAVAILABLE: Claude CLI ('claude') is not installed.",
            ));
        };
        let env = self.env_for(ctx)?;
        let resp = self
            .login_manager
            .start(&ctx.id, &program, &["auth", "login"], &env, self.login_initial_wait)
            .await?;
        self.cache.write().await.remove(&ctx.id);
        Ok(resp)
    }

    async fn login_cancel(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let _ = self.login_manager.cancel(&ctx.id).await;
        self.probe(ctx).await
    }

    async fn logout(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let _ = self.login_manager.cancel(&ctx.id).await;
        let Some(program) = self.resolve_binary() else {
            return Err(AgentError::bad_gateway(
                "RUNTIME_UNAVAILABLE: Claude CLI ('claude') is not installed.",
            ));
        };
        let env = self.env_for(ctx)?;
        let out = run_cli_command(&program, &["auth", "logout"], &env, self.probe_timeout).await?;
        if out.exit_code != Some(0) {
            return Err(AgentError::bad_gateway(format!(
                "LOGOUT_FAILED: {}",
                sanitize_cli_message(&out.stdout, &out.stderr)
            )));
        }
        self.probe(ctx).await
    }

    async fn test_connection(
        &self,
        ctx: &ProviderAccountContext,
        _model: Option<&str>,
    ) -> Result<TestProviderAccountResponse, AgentError> {
        let started = Instant::now();
        let view = self.probe(ctx).await?;
        let ok = view.auth_state == ProviderAccountAuthState::SignedIn;
        let status = match view.auth_state {
            ProviderAccountAuthState::SignedIn => "signed_in",
            ProviderAccountAuthState::SignedOut => "signed_out",
            ProviderAccountAuthState::CliNotInstalled => "cli_not_installed",
            ProviderAccountAuthState::Authenticating => "authenticating",
            _ => "error",
        }
        .to_owned();
        let message = if ok {
            "Claude CLI account is signed in.".to_owned()
        } else {
            view.warnings
                .first()
                .cloned()
                .unwrap_or_else(|| "Claude CLI account is not signed in.".to_owned())
        };
        Ok(TestProviderAccountResponse {
            account_id: ctx.id.clone(),
            ok,
            status,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            message,
            model: None,
        })
    }
}

// ============================================================================
// 3. Antigravity (`agy`) adapter (system default only; never modifies keychain)
// ============================================================================

#[derive(Debug, Deserialize)]
struct AgyStatusJson {
    #[serde(default, alias = "loggedIn", alias = "logged_in", alias = "authenticated")]
    logged_in: Option<bool>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default, alias = "account")]
    account: Option<String>,
    #[serde(default)]
    plan: Option<String>,
}

fn agy_supported_actions() -> Vec<String> {
    vec![
        "refresh".to_owned(),
        "login".to_owned(),
        "login_cancel".to_owned(),
        "logout".to_owned(),
        "test".to_owned(),
    ]
}

/// Pure parser for `agy login --status` output and exit code.
pub fn parse_antigravity_login_status(
    output: &CliExecOutput,
    ctx: &ProviderAccountContext,
    is_authenticating: bool,
) -> ProviderAccountView {
    let now = now_ms();
    let trimmed = output.stdout.trim();
    if let Ok(parsed) = serde_json::from_str::<AgyStatusJson>(trimmed) {
        let signed_in = parsed.logged_in.unwrap_or(output.exit_code == Some(0));
        let auth_state = if signed_in {
            ProviderAccountAuthState::SignedIn
        } else if is_authenticating {
            ProviderAccountAuthState::Authenticating
        } else {
            ProviderAccountAuthState::SignedOut
        };
        let identity_hint = parsed
            .email
            .as_deref()
            .or(parsed.account.as_deref())
            .and_then(mask_email);
        return ProviderAccountView {
            id: ctx.id.clone(),
            provider: ctx.provider.clone(),
            kind: ctx.kind,
            backend: ctx.backend.clone(),
            label: ctx.label.clone(),
            auth_state,
            auth_method: Some("antigravity_cli".to_owned()),
            identity_hint,
            masked_api_key: None,
            provider_ref_id: None,
            base_url: None,
            plan: parsed.plan,
            cli_installed: Some(true),
            cli_version: None,
            models_available: Vec::new(),
            quota: None,
            health: None,
            is_active: ctx.is_active,
            checked_at: Some(now),
            warnings: Vec::new(),
            supported_actions: agy_supported_actions(),
        };
    }

    let combined = format!("{}\n{}", output.stdout, output.stderr);
    let lower = combined.to_ascii_lowercase();

    let keychain_error =
        lower.contains("keychain") && (lower.contains("locked") || lower.contains("denied") || lower.contains("error"));
    let explicitly_logged_out = lower.contains("not logged in")
        || lower.contains("logged out")
        || lower.contains("not signed in")
        || lower.contains("signed out")
        || lower.contains("unauthenticated")
        || lower.contains("no active login")
        || lower.contains("login required");

    let mut warnings = Vec::new();
    let auth_state = if keychain_error {
        warnings.push(format!(
            "Antigravity status check failed: {}",
            sanitize_cli_message(&output.stdout, &output.stderr)
        ));
        ProviderAccountAuthState::Error
    } else if explicitly_logged_out {
        if is_authenticating {
            ProviderAccountAuthState::Authenticating
        } else {
            ProviderAccountAuthState::SignedOut
        }
    } else if output.exit_code == Some(0) {
        ProviderAccountAuthState::SignedIn
    } else if is_authenticating {
        ProviderAccountAuthState::Authenticating
    } else {
        ProviderAccountAuthState::SignedOut
    };

    let identity_hint = if auth_state == ProviderAccountAuthState::SignedIn {
        extract_masked_email_from_text(&combined)
    } else {
        None
    };

    ProviderAccountView {
        id: ctx.id.clone(),
        provider: ctx.provider.clone(),
        kind: ctx.kind,
        backend: ctx.backend.clone(),
        label: ctx.label.clone(),
        auth_state,
        auth_method: Some("antigravity_cli".to_owned()),
        identity_hint,
        masked_api_key: None,
        provider_ref_id: None,
        base_url: None,
        plan: None,
        cli_installed: Some(true),
        cli_version: None,
        models_available: Vec::new(),
        quota: None,
        health: None,
        is_active: ctx.is_active,
        checked_at: Some(now),
        warnings,
        supported_actions: agy_supported_actions(),
    }
}

pub struct AntigravityCliAdapter {
    binary_override: Option<PathBuf>,
    probe_timeout: Duration,
    login_initial_wait: Duration,
    login_manager: CliLoginManager,
    cache: RwLock<HashMap<String, ProviderAccountView>>,
}

impl Default for AntigravityCliAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AntigravityCliAdapter {
    pub fn new() -> Self {
        Self {
            binary_override: None,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            login_initial_wait: DEFAULT_LOGIN_INITIAL_WAIT,
            login_manager: CliLoginManager::default(),
            cache: RwLock::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub fn with_binary_override(binary: PathBuf) -> Self {
        Self {
            binary_override: Some(binary),
            probe_timeout: Duration::from_secs(5),
            login_initial_wait: Duration::from_millis(500),
            login_manager: CliLoginManager::default(),
            cache: RwLock::new(HashMap::new()),
        }
    }

    fn resolve_binary(&self) -> Option<PathBuf> {
        if let Some(over) = self.binary_override.as_ref() {
            return over.exists().then(|| over.clone());
        }
        aionui_runtime::resolve_command_path("agy")
    }

    fn ensure_system_only(ctx: &ProviderAccountContext) -> Result<(), AgentError> {
        if ctx.kind != ProviderAccountKind::CliSystem {
            return Err(AgentError::bad_request(
                "Antigravity supports a single machine-wide CLI login only.",
            ));
        }
        Ok(())
    }

    fn cli_missing_view(&self, ctx: &ProviderAccountContext) -> ProviderAccountView {
        ProviderAccountView {
            id: ctx.id.clone(),
            provider: ctx.provider.clone(),
            kind: ctx.kind,
            backend: ctx.backend.clone(),
            label: ctx.label.clone(),
            auth_state: ProviderAccountAuthState::CliNotInstalled,
            auth_method: Some("antigravity_cli".to_owned()),
            identity_hint: None,
            masked_api_key: None,
            provider_ref_id: None,
            base_url: None,
            plan: None,
            cli_installed: Some(false),
            cli_version: None,
            models_available: Vec::new(),
            quota: None,
            health: None,
            is_active: ctx.is_active,
            checked_at: Some(now_ms()),
            warnings: vec!["CLI binary 'agy' is not installed on PATH.".to_owned()],
            supported_actions: agy_supported_actions(),
        }
    }

    async fn probe(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        Self::ensure_system_only(ctx)?;
        let Some(program) = self.resolve_binary() else {
            let v = self.cli_missing_view(ctx);
            self.cache.write().await.insert(ctx.id.clone(), v.clone());
            return Ok(v);
        };
        let is_auth = self.login_manager.is_active(&ctx.id).await;
        let view = match run_cli_command(&program, &["login", "--status"], &[], self.probe_timeout).await {
            Ok(out) => parse_antigravity_login_status(&out, ctx, is_auth),
            Err(err) => ProviderAccountView {
                id: ctx.id.clone(),
                provider: ctx.provider.clone(),
                kind: ctx.kind,
                backend: ctx.backend.clone(),
                label: ctx.label.clone(),
                auth_state: if is_auth {
                    ProviderAccountAuthState::Authenticating
                } else {
                    ProviderAccountAuthState::Error
                },
                auth_method: Some("antigravity_cli".to_owned()),
                identity_hint: None,
                masked_api_key: None,
                provider_ref_id: None,
                base_url: None,
                plan: None,
                cli_installed: Some(true),
                cli_version: None,
                models_available: Vec::new(),
                quota: None,
                health: None,
                is_active: ctx.is_active,
                checked_at: Some(now_ms()),
                warnings: vec![err.public_message()],
                supported_actions: agy_supported_actions(),
            },
        };
        self.cache.write().await.insert(ctx.id.clone(), view.clone());
        Ok(view)
    }
}

#[async_trait]
impl ProviderAccountAdapter for AntigravityCliAdapter {
    async fn view(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        Self::ensure_system_only(ctx)?;
        if let Some(mut cached) = self.cache.read().await.get(&ctx.id).cloned() {
            cached.is_active = ctx.is_active;
            cached.label = ctx.label.clone();
            return Ok(cached);
        }
        self.probe(ctx).await
    }

    async fn refresh(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        self.probe(ctx).await
    }

    async fn login_start(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountLoginResponse, AgentError> {
        Self::ensure_system_only(ctx)?;
        let Some(program) = self.resolve_binary() else {
            return Err(AgentError::bad_gateway(
                "RUNTIME_UNAVAILABLE: Antigravity CLI ('agy') is not installed.",
            ));
        };
        let resp = self
            .login_manager
            .start(&ctx.id, &program, &["login"], &[], self.login_initial_wait)
            .await?;
        self.cache.write().await.remove(&ctx.id);
        Ok(resp)
    }

    async fn login_cancel(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        Self::ensure_system_only(ctx)?;
        let _ = self.login_manager.cancel(&ctx.id).await;
        self.probe(ctx).await
    }

    async fn logout(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        Self::ensure_system_only(ctx)?;
        let _ = self.login_manager.cancel(&ctx.id).await;
        let Some(program) = self.resolve_binary() else {
            return Err(AgentError::bad_gateway(
                "RUNTIME_UNAVAILABLE: Antigravity CLI ('agy') is not installed.",
            ));
        };
        let out = run_cli_command(&program, &["logout"], &[], self.probe_timeout).await?;
        if out.exit_code != Some(0) {
            return Err(AgentError::bad_gateway(format!(
                "LOGOUT_FAILED: {}",
                sanitize_cli_message(&out.stdout, &out.stderr)
            )));
        }
        self.probe(ctx).await
    }

    async fn test_connection(
        &self,
        ctx: &ProviderAccountContext,
        _model: Option<&str>,
    ) -> Result<TestProviderAccountResponse, AgentError> {
        let started = Instant::now();
        let view = self.probe(ctx).await?;
        let ok = view.auth_state == ProviderAccountAuthState::SignedIn;
        let status = match view.auth_state {
            ProviderAccountAuthState::SignedIn => "signed_in",
            ProviderAccountAuthState::SignedOut => "signed_out",
            ProviderAccountAuthState::CliNotInstalled => "cli_not_installed",
            ProviderAccountAuthState::Authenticating => "authenticating",
            _ => "error",
        }
        .to_owned();
        let message = if ok {
            "Antigravity CLI is signed in.".to_owned()
        } else {
            view.warnings
                .first()
                .cloned()
                .unwrap_or_else(|| "Antigravity CLI is not signed in.".to_owned())
        };
        Ok(TestProviderAccountResponse {
            account_id: ctx.id.clone(),
            ok,
            status,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            message,
            model: None,
        })
    }
}

// ============================================================================
// 4. Grok (`grok`) adapter (cli_system + cli_managed via GROK_HOME)
// ============================================================================

fn grok_supported_actions() -> Vec<String> {
    vec![
        "refresh".to_owned(),
        "activate".to_owned(),
        "login".to_owned(),
        "login_cancel".to_owned(),
        "logout".to_owned(),
        "test".to_owned(),
    ]
}

pub struct GrokCliAdapter {
    managed_root: PathBuf,
    binary_override: Option<PathBuf>,
    probe_timeout: Duration,
    login_initial_wait: Duration,
    login_manager: CliLoginManager,
    cache: RwLock<HashMap<String, ProviderAccountView>>,
}

impl GrokCliAdapter {
    pub fn new(managed_root: PathBuf) -> Self {
        Self {
            managed_root,
            binary_override: None,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            login_initial_wait: DEFAULT_LOGIN_INITIAL_WAIT,
            login_manager: CliLoginManager::default(),
            cache: RwLock::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub fn with_binary_override(managed_root: PathBuf, binary: PathBuf) -> Self {
        Self {
            managed_root,
            binary_override: Some(binary),
            probe_timeout: Duration::from_secs(5),
            login_initial_wait: Duration::from_millis(500),
            login_manager: CliLoginManager::default(),
            cache: RwLock::new(HashMap::new()),
        }
    }

    fn resolve_binary(&self) -> Option<PathBuf> {
        if let Some(over) = self.binary_override.as_ref() {
            return over.exists().then(|| over.clone());
        }
        aionui_runtime::resolve_command_path("grok")
    }

    fn env_for(&self, ctx: &ProviderAccountContext) -> Result<Vec<(String, String)>, AgentError> {
        match validate_managed_dir_for_env(&self.managed_root, ctx)? {
            Some(dir) => Ok(vec![("GROK_HOME".to_owned(), dir.to_string_lossy().into_owned())]),
            None => Ok(Vec::new()),
        }
    }

    async fn probe(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let now = now_ms();
        let Some(program) = self.resolve_binary() else {
            let v = ProviderAccountView {
                id: ctx.id.clone(),
                provider: ctx.provider.clone(),
                kind: ctx.kind,
                backend: ctx.backend.clone(),
                label: ctx.label.clone(),
                auth_state: ProviderAccountAuthState::CliNotInstalled,
                auth_method: Some("grok_cli".to_owned()),
                identity_hint: None,
                masked_api_key: None,
                provider_ref_id: None,
                base_url: None,
                plan: None,
                cli_installed: Some(false),
                cli_version: None,
                models_available: Vec::new(),
                quota: None,
                health: None,
                is_active: ctx.is_active,
                checked_at: Some(now),
                warnings: vec!["CLI binary 'grok' is not installed on PATH.".to_owned()],
                supported_actions: grok_supported_actions(),
            };
            self.cache.write().await.insert(ctx.id.clone(), v.clone());
            return Ok(v);
        };

        let env = self.env_for(ctx)?;
        let cli_version = run_cli_command(&program, &["--version"], &env, Duration::from_secs(5))
            .await
            .ok()
            .filter(|out| out.exit_code == Some(0))
            .and_then(|out| {
                out.stdout
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(str::to_owned)
            });

        let is_auth = self.login_manager.is_active(&ctx.id).await;
        // Grok CLI does not expose a guaranteed non-interactive auth status command.
        // Report Unknown honestly instead of fabricating SignedIn or zeroed quota.
        let (auth_state, warnings) = if is_auth {
            (ProviderAccountAuthState::Authenticating, Vec::new())
        } else {
            (
                ProviderAccountAuthState::Unknown,
                vec!["Grok CLI does not expose a non-interactive login status check; sign-in status is unknown until verified.".to_owned()],
            )
        };

        let view = ProviderAccountView {
            id: ctx.id.clone(),
            provider: ctx.provider.clone(),
            kind: ctx.kind,
            backend: ctx.backend.clone(),
            label: ctx.label.clone(),
            auth_state,
            auth_method: Some("grok_cli".to_owned()),
            identity_hint: None,
            masked_api_key: None,
            provider_ref_id: None,
            base_url: None,
            plan: None,
            cli_installed: Some(true),
            cli_version,
            models_available: Vec::new(),
            quota: None,
            health: None,
            is_active: ctx.is_active,
            checked_at: Some(now),
            warnings,
            supported_actions: grok_supported_actions(),
        };
        self.cache.write().await.insert(ctx.id.clone(), view.clone());
        Ok(view)
    }
}

#[async_trait]
impl ProviderAccountAdapter for GrokCliAdapter {
    async fn view(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        if let Some(mut cached) = self.cache.read().await.get(&ctx.id).cloned() {
            cached.is_active = ctx.is_active;
            cached.label = ctx.label.clone();
            return Ok(cached);
        }
        self.probe(ctx).await
    }

    async fn refresh(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        self.probe(ctx).await
    }

    async fn login_start(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountLoginResponse, AgentError> {
        let Some(program) = self.resolve_binary() else {
            return Err(AgentError::bad_gateway(
                "RUNTIME_UNAVAILABLE: Grok CLI ('grok') is not installed.",
            ));
        };
        let env = self.env_for(ctx)?;
        let resp = self
            .login_manager
            .start(&ctx.id, &program, &["login"], &env, self.login_initial_wait)
            .await?;
        self.cache.write().await.remove(&ctx.id);
        Ok(resp)
    }

    async fn login_cancel(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let _ = self.login_manager.cancel(&ctx.id).await;
        self.probe(ctx).await
    }

    async fn logout(&self, ctx: &ProviderAccountContext) -> Result<ProviderAccountView, AgentError> {
        let _ = self.login_manager.cancel(&ctx.id).await;
        let Some(program) = self.resolve_binary() else {
            return Err(AgentError::bad_gateway(
                "RUNTIME_UNAVAILABLE: Grok CLI ('grok') is not installed.",
            ));
        };
        let env = self.env_for(ctx)?;
        let out = run_cli_command(&program, &["logout"], &env, self.probe_timeout).await?;
        if out.exit_code != Some(0) {
            return Err(AgentError::bad_gateway(format!(
                "LOGOUT_FAILED: {}",
                sanitize_cli_message(&out.stdout, &out.stderr)
            )));
        }
        let mut view = self.probe(ctx).await?;
        view.auth_state = ProviderAccountAuthState::SignedOut;
        view.warnings.clear();
        self.cache.write().await.insert(ctx.id.clone(), view.clone());
        Ok(view)
    }

    async fn test_connection(
        &self,
        ctx: &ProviderAccountContext,
        _model: Option<&str>,
    ) -> Result<TestProviderAccountResponse, AgentError> {
        let started = Instant::now();
        let view = self.probe(ctx).await?;
        let status = match view.auth_state {
            ProviderAccountAuthState::CliNotInstalled => "cli_not_installed",
            ProviderAccountAuthState::Authenticating => "authenticating",
            _ => "unknown",
        }
        .to_owned();
        let message = view
            .warnings
            .first()
            .cloned()
            .unwrap_or_else(|| "Grok CLI status is unknown.".to_owned());
        Ok(TestProviderAccountResponse {
            account_id: ctx.id.clone(),
            ok: false,
            status,
            latency_ms: Some(started.elapsed().as_millis() as u64),
            message,
            model: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aionui_api_types::WebSocketMessage;
    use aionui_common::CommandSpec;
    use aionui_process::{ManagedProcess, ProcessError, Spawner};
    use aionui_realtime::EventBroadcaster;
    use serde_json::Value;

    fn make_ctx(
        id: &str,
        provider: &str,
        kind: ProviderAccountKind,
        backend: &str,
        home_dir: Option<PathBuf>,
    ) -> ProviderAccountContext {
        ProviderAccountContext {
            id: id.to_owned(),
            user_id: "user-1".to_owned(),
            provider: provider.to_owned(),
            kind,
            backend: Some(backend.to_owned()),
            label: format!("Test {id}"),
            home_dir,
            provider_row: None,
            is_active: true,
        }
    }

    #[test]
    fn claude_auth_status_parses_logged_in_logged_out_and_invalid_json() {
        let ctx = make_ctx(
            "sys:claude",
            "anthropic",
            ProviderAccountKind::CliSystem,
            "claude",
            None,
        );

        // Logged in with email + plan + org
        let out_in = CliExecOutput {
            exit_code: Some(0),
            stdout: r#"{"loggedIn":true,"authMethod":"claude.ai","email":"alice@example.com","subscriptionType":"max","orgName":"Acme"}"#.to_owned(),
            stderr: String::new(),
        };
        let view_in = parse_claude_auth_status(&out_in, &ctx, false);
        assert_eq!(view_in.auth_state, ProviderAccountAuthState::SignedIn);
        assert_eq!(view_in.auth_method.as_deref(), Some("claude.ai"));
        assert_eq!(view_in.identity_hint.as_deref(), Some("a***@example.com"));
        assert_eq!(view_in.plan.as_deref(), Some("max (Acme)"));
        assert_eq!(view_in.cli_installed, Some(true));
        assert!(view_in.warnings.is_empty());

        // Logged out (even with non-zero exit code)
        let out_out = CliExecOutput {
            exit_code: Some(1),
            stdout: r#"{"loggedIn":false,"authMethod":"none"}"#.to_owned(),
            stderr: String::new(),
        };
        let view_out = parse_claude_auth_status(&out_out, &ctx, false);
        assert_eq!(view_out.auth_state, ProviderAccountAuthState::SignedOut);
        assert_eq!(view_out.identity_hint, None);

        // Invalid JSON never fabricates SignedIn
        let out_bad = CliExecOutput {
            exit_code: Some(0),
            stdout: "not-json-at-all".to_owned(),
            stderr: String::new(),
        };
        let view_bad = parse_claude_auth_status(&out_bad, &ctx, false);
        assert_eq!(view_bad.auth_state, ProviderAccountAuthState::Error);
        assert!(!view_bad.warnings.is_empty());
    }

    #[test]
    fn antigravity_login_status_parses_logged_in_logged_out_and_keychain_error() {
        let ctx = make_ctx(
            "sys:antigravity",
            "google_antigravity",
            ProviderAccountKind::CliSystem,
            "antigravity",
            None,
        );

        let out_in = CliExecOutput {
            exit_code: Some(0),
            stdout: "Logged in as bob@company.io\n".to_owned(),
            stderr: String::new(),
        };
        let view_in = parse_antigravity_login_status(&out_in, &ctx, false);
        assert_eq!(view_in.auth_state, ProviderAccountAuthState::SignedIn);
        assert_eq!(view_in.identity_hint.as_deref(), Some("b***@company.io"));

        let out_out = CliExecOutput {
            exit_code: Some(1),
            stdout: "Not logged in\n".to_owned(),
            stderr: String::new(),
        };
        let view_out = parse_antigravity_login_status(&out_out, &ctx, false);
        assert_eq!(view_out.auth_state, ProviderAccountAuthState::SignedOut);
        assert_eq!(view_out.identity_hint, None);

        let out_kc = CliExecOutput {
            exit_code: Some(1),
            stdout: String::new(),
            stderr: "Error: system keychain locked\n".to_owned(),
        };
        let view_kc = parse_antigravity_login_status(&out_kc, &ctx, false);
        assert_eq!(view_kc.auth_state, ProviderAccountAuthState::Error);
        assert!(!view_kc.warnings.is_empty());
    }

    #[test]
    fn url_and_device_code_extraction_helpers() {
        assert_eq!(
            extract_auth_url("Open https://claude.ai/oauth/authorize?code=123 to continue.").as_deref(),
            Some("https://claude.ai/oauth/authorize?code=123")
        );
        assert_eq!(
            extract_device_code("Enter device code: WXYZ-9876 in your browser").as_deref(),
            Some("WXYZ-9876")
        );
        assert_eq!(extract_device_code("regular-hyphenated-words"), None);
    }

    #[cfg(unix)]
    fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_mock_cli_propagates_claude_config_dir_and_supports_login_cancel_logout() {
        let tmp = tempfile::tempdir().unwrap();
        let managed_root = tmp.path().join("provider-accounts");
        let managed_dir = managed_root.join("acct-claude-1");
        std::fs::create_dir_all(&managed_dir).unwrap();

        let mock_claude = write_executable_script(
            tmp.path(),
            "mock-claude",
            r#"#!/bin/sh
if [ "$1" = "auth" ] && [ "$2" = "status" ]; then
  if [ -n "$CLAUDE_CONFIG_DIR" ]; then
    if [ -f "$CLAUDE_CONFIG_DIR/.logged_out" ]; then
      echo '{"loggedIn":false,"authMethod":"none"}'
    else
      echo "{\"loggedIn\":true,\"authMethod\":\"claude.ai\",\"email\":\"managed@example.com\",\"subscriptionType\":\"pro\"}"
    fi
  else
    echo '{"loggedIn":false,"authMethod":"none"}'
  fi
  exit 0
fi
if [ "$1" = "auth" ] && [ "$2" = "login" ]; then
  echo "Please visit https://claude.ai/oauth/test-login to authenticate."
  sleep 30
  exit 0
fi
if [ "$1" = "auth" ] && [ "$2" = "logout" ]; then
  if [ -n "$CLAUDE_CONFIG_DIR" ]; then
    touch "$CLAUDE_CONFIG_DIR/.logged_out"
  fi
  exit 0
fi
exit 1
"#,
        );

        let adapter = ClaudeCliAdapter::with_binary_override(managed_root.clone(), mock_claude);

        // System default has no CLAUDE_CONFIG_DIR -> signed out
        let sys_ctx = make_ctx(
            "sys:claude",
            "anthropic",
            ProviderAccountKind::CliSystem,
            "claude",
            None,
        );
        let sys_view = adapter.refresh(&sys_ctx).await.unwrap();
        assert_eq!(sys_view.auth_state, ProviderAccountAuthState::SignedOut);

        // Managed account propagates CLAUDE_CONFIG_DIR -> signed in
        let mgr_ctx = make_ctx(
            "acct-claude-1",
            "anthropic",
            ProviderAccountKind::CliManaged,
            "claude",
            Some(managed_dir.clone()),
        );
        let mgr_view = adapter.refresh(&mgr_ctx).await.unwrap();
        assert_eq!(mgr_view.auth_state, ProviderAccountAuthState::SignedIn);
        assert_eq!(mgr_view.identity_hint.as_deref(), Some("m***@example.com"));
        assert_eq!(mgr_view.plan.as_deref(), Some("pro"));

        let test_ok = adapter.test_connection(&mgr_ctx, None).await.unwrap();
        assert!(test_ok.ok);
        assert_eq!(test_ok.status, "signed_in");

        // Login starts, captures URL, and cancel terminates it cleanly
        let login_resp = adapter.login_start(&sys_ctx).await.unwrap();
        assert_eq!(login_resp.status, "pending");
        assert_eq!(
            login_resp.auth_url.as_deref(),
            Some("https://claude.ai/oauth/test-login")
        );
        let cancelled = adapter.login_cancel(&sys_ctx).await.unwrap();
        assert_eq!(cancelled.auth_state, ProviderAccountAuthState::SignedOut);

        // Logout writes marker inside CLAUDE_CONFIG_DIR -> flips managed account to SignedOut
        let after_logout = adapter.logout(&mgr_ctx).await.unwrap();
        assert_eq!(after_logout.auth_state, ProviderAccountAuthState::SignedOut);
        assert!(managed_dir.join(".logged_out").exists());

        // Missing binary -> CliNotInstalled
        let missing = ClaudeCliAdapter::with_binary_override(managed_root, tmp.path().join("no-such-claude"));
        let missing_view = missing.refresh(&sys_ctx).await.unwrap();
        assert_eq!(missing_view.auth_state, ProviderAccountAuthState::CliNotInstalled);
        assert_eq!(missing_view.cli_installed, Some(false));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn antigravity_mock_cli_status_login_cancel_and_logout() {
        let tmp = tempfile::tempdir().unwrap();
        let state_file = tmp.path().join("agy-logged-in");
        std::fs::write(&state_file, "1").unwrap();

        let mock_agy = write_executable_script(
            tmp.path(),
            "mock-agy",
            &format!(
                r#"#!/bin/sh
STATE="{}"
if [ "$1" = "login" ] && [ "$2" = "--status" ]; then
  if [ -f "$STATE" ]; then
    echo "Signed in as user@antigravity.dev"
    exit 0
  else
    echo "Not logged in"
    exit 1
  fi
fi
if [ "$1" = "login" ]; then
  echo "Authorize at https://antigravity.google/auth/session-1"
  sleep 30
  exit 0
fi
if [ "$1" = "logout" ]; then
  rm -f "$STATE"
  exit 0
fi
exit 1
"#,
                state_file.display()
            ),
        );

        let adapter = AntigravityCliAdapter::with_binary_override(mock_agy);
        let ctx = make_ctx(
            "sys:antigravity",
            "google_antigravity",
            ProviderAccountKind::CliSystem,
            "antigravity",
            None,
        );

        let v1 = adapter.refresh(&ctx).await.unwrap();
        assert_eq!(v1.auth_state, ProviderAccountAuthState::SignedIn);
        assert_eq!(v1.identity_hint.as_deref(), Some("u***@antigravity.dev"));

        let t1 = adapter.test_connection(&ctx, None).await.unwrap();
        assert!(t1.ok);

        let after_logout = adapter.logout(&ctx).await.unwrap();
        assert_eq!(after_logout.auth_state, ProviderAccountAuthState::SignedOut);

        let login = adapter.login_start(&ctx).await.unwrap();
        assert_eq!(login.status, "pending");
        assert_eq!(
            login.auth_url.as_deref(),
            Some("https://antigravity.google/auth/session-1")
        );
        let cancelled = adapter.login_cancel(&ctx).await.unwrap();
        assert_eq!(cancelled.auth_state, ProviderAccountAuthState::SignedOut);

        // Managed Antigravity is always rejected
        let bad_ctx = make_ctx(
            "acct-agy-1",
            "google_antigravity",
            ProviderAccountKind::CliManaged,
            "antigravity",
            Some(tmp.path().join("acct-agy-1")),
        );
        assert!(adapter.refresh(&bad_ctx).await.is_err());

        // Missing binary -> CliNotInstalled
        let missing = AntigravityCliAdapter::with_binary_override(tmp.path().join("no-such-agy"));
        let mv = missing.refresh(&ctx).await.unwrap();
        assert_eq!(mv.auth_state, ProviderAccountAuthState::CliNotInstalled);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grok_mock_cli_reports_unknown_honestly_and_propagates_grok_home() {
        let tmp = tempfile::tempdir().unwrap();
        let managed_root = tmp.path().join("provider-accounts");
        let managed_dir = managed_root.join("acct-grok-1");
        std::fs::create_dir_all(&managed_dir).unwrap();

        let mock_grok = write_executable_script(
            tmp.path(),
            "mock-grok",
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  echo "grok 1.2.3"
  exit 0
fi
if [ "$1" = "login" ]; then
  echo "Visit https://accounts.x.ai/device and enter code: GROK-4242"
  sleep 30
  exit 0
fi
if [ "$1" = "logout" ]; then
  if [ -n "$GROK_HOME" ]; then
    touch "$GROK_HOME/.grok_logged_out"
  fi
  exit 0
fi
exit 1
"#,
        );

        let adapter = GrokCliAdapter::with_binary_override(managed_root.clone(), mock_grok);
        let mgr_ctx = make_ctx(
            "acct-grok-1",
            "xai",
            ProviderAccountKind::CliManaged,
            "grok",
            Some(managed_dir.clone()),
        );

        // Honest Unknown status (never fabricates SignedIn or 0 quota)
        let v = adapter.refresh(&mgr_ctx).await.unwrap();
        assert_eq!(v.auth_state, ProviderAccountAuthState::Unknown);
        assert_eq!(v.cli_installed, Some(true));
        assert_eq!(v.cli_version.as_deref(), Some("grok 1.2.3"));
        assert!(v.quota.is_none());

        let t = adapter.test_connection(&mgr_ctx, None).await.unwrap();
        assert!(!t.ok);
        assert_eq!(t.status, "unknown");

        // Login captures URL + device code and cancels cleanly
        let login = adapter.login_start(&mgr_ctx).await.unwrap();
        assert_eq!(login.status, "pending");
        assert_eq!(login.auth_url.as_deref(), Some("https://accounts.x.ai/device"));
        assert_eq!(login.device_code.as_deref(), Some("GROK-4242"));
        let _ = adapter.login_cancel(&mgr_ctx).await.unwrap();

        // Logout propagates GROK_HOME
        let logged_out = adapter.logout(&mgr_ctx).await.unwrap();
        assert_eq!(logged_out.auth_state, ProviderAccountAuthState::SignedOut);
        assert!(managed_dir.join(".grok_logged_out").exists());

        // Missing binary -> CliNotInstalled
        let missing = GrokCliAdapter::with_binary_override(managed_root, tmp.path().join("no-such-grok"));
        let mv = missing.refresh(&mgr_ctx).await.unwrap();
        assert_eq!(mv.auth_state, ProviderAccountAuthState::CliNotInstalled);
    }

    #[derive(Default)]
    struct RecordingFailSpawner {
        recorded: std::sync::Mutex<Vec<CommandSpec>>,
    }

    #[async_trait]
    impl Spawner for RecordingFailSpawner {
        async fn spawn(
            &self,
            spec: CommandSpec,
            _extra_env: &[(String, String)],
            _label: &str,
        ) -> Result<Arc<ManagedProcess>, ProcessError> {
            self.recorded.lock().unwrap().push(spec);
            Err(ProcessError::internal("recorded-mock-codex"))
        }
    }

    struct NoopBroadcaster;
    impl EventBroadcaster for NoopBroadcaster {
        fn broadcast(&self, _event: WebSocketMessage<Value>) {}
    }

    #[tokio::test]
    async fn codex_managed_adapter_isolates_codex_home_and_system_does_not() {
        let tmp = tempfile::tempdir().unwrap();
        let managed_root = tmp.path().join("provider-accounts");
        let managed_dir = managed_root.join("acct-codex-1");
        std::fs::create_dir_all(&managed_dir).unwrap();

        let spawner = Arc::new(RecordingFailSpawner::default());
        let sys_svc =
            CodexAccountService::new(spawner.clone(), PathBuf::from("codex"), Arc::new(NoopBroadcaster), None);
        let adapter = CodexAdapter::new(sys_svc, managed_root.clone());

        // 1. System default spawns with NO CODEX_HOME override.
        let sys_ctx = make_ctx("sys:codex", "openai", ProviderAccountKind::CliSystem, "codex", None);
        let _ = adapter.refresh(&sys_ctx).await.unwrap();

        // 2. Managed Codex spawns with CODEX_HOME=<managed_dir>.
        let mgr_ctx = make_ctx(
            "acct-codex-1",
            "openai",
            ProviderAccountKind::CliManaged,
            "codex",
            Some(managed_dir.clone()),
        );
        let _ = adapter.refresh(&mgr_ctx).await.unwrap();

        let specs = spawner.recorded.lock().unwrap();
        assert_eq!(specs.len(), 2);
        assert!(
            specs[0].env.iter().all(|e| e.name != "CODEX_HOME"),
            "system default codex must not set CODEX_HOME"
        );
        assert!(
            specs[1]
                .env
                .iter()
                .any(|e| e.name == "CODEX_HOME" && e.value == managed_dir.to_string_lossy()),
            "managed codex must isolate CODEX_HOME to managed_dir, got {:?}",
            specs[1].env
        );

        // 3. Tampered / escaped managed_dir is rejected before spawning.
        let bad_ctx = make_ctx(
            "acct-codex-1",
            "openai",
            ProviderAccountKind::CliManaged,
            "codex",
            Some(tmp.path().join("outside-root")),
        );
        assert!(adapter.refresh(&bad_ctx).await.is_err());
    }
}
