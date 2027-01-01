use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use aion_agent::bootstrap::AgentBootstrap;
use aion_agent::engine::AgentEngine;
use aion_agent::injection::InjectionHandle;
use aion_agent::output::OutputSink;
use aion_agent::session::Session;
use aion_agent::tool_policy::ToolPolicy;
use aion_config::compat::ProviderCompat;
use aion_config::config::{CliArgs, Config, McpServerConfig, ProviderType, ToolsConfig};
use aion_mcp::manager::McpManager;
use aion_protocol::commands::{ApprovalScope, SessionMode};
use aion_protocol::{ToolApprovalManager, ToolApprovalResult};
use aion_types::message::TokenUsage;
use aionui_api_types::{
    AcpConfigOptionDto, AcpConfigSelectOptionDto, AgentModeResponse, ConfigOptionConfirmation,
    GetConfigOptionsResponse, SetConfigOptionResponse, SlashCommandItem,
};
use aionui_common::{
    AgentKillReason, AgentType, Confirmation, ConversationStatus, ErrorChain, TimestampMs, generate_short_id, now_ms,
};
use serde_json::Value;
use tokio::sync::{Mutex, Notify, broadcast};
use tokio::time::timeout;
use tracing::{debug, error, info, warn};

use crate::agent_runtime::AgentRuntime;
use crate::agent_task::IAgentTask;
use crate::capability::backend_output_sink::BackendOutputSink;
use crate::capability::backend_protocol_sink::BackendProtocolSink;
use crate::capability::image_input::resolve_image_input_capability;
use crate::capability::planning_policy::AION_STRICT_PLANNING_ALLOWED_TOOLS;
use crate::dev_prompt_dump::{AgentFinalInputDump, dump_agent_final_input};
use crate::error::AgentError;
use crate::protocol::events::AgentStreamEvent;
use crate::protocol::events::FinishEventData;
use crate::protocol::send_error::AgentSendError;
use crate::types::{AionrsResolvedConfig, AionrsRuntimeToolPolicy, SendMessageData};

use super::content::build_content_blocks;
use super::error::{aionrs_engine_error_to_send_error, aionrs_runtime_error_summary};

fn resolve_aionui_config(cli_args: &CliArgs) -> Result<Config, AgentError> {
    let mut config =
        Config::resolve(cli_args).map_err(|e| AgentError::internal(format!("Config resolve failed: {e}")))?;

    // AionUi owns the embedded runtime policy. Standalone aionrs max-token
    // settings must not leak in from global or workspace config files.
    config.max_tokens = None;
    let default_transport = match config.provider {
        ProviderType::Anthropic | ProviderType::Vertex => ProviderCompat::anthropic_defaults().transport,
        ProviderType::OpenAI => ProviderCompat::openai_defaults().transport,
        ProviderType::Bedrock => ProviderCompat::bedrock_defaults().transport,
    };
    config.compat.transport.default_max_tokens = default_transport.default_max_tokens;
    config.compat.transport.model_max_tokens = default_transport.model_max_tokens;

    // CSBU WorkMate owns the embedded tool policy. Auto-approve, tool
    // allowlists, skill permission rules, hooks and MCP servers must never be
    // inherited from a standalone `.aionrs.toml` (global or workspace): a
    // workspace file is attacker-controllable content, and honouring it would
    // let an opened folder silently enable auto-approve or spawn processes.
    // Only WorkMate-supplied MCP servers are added back by the caller.
    config.tools = ToolsConfig {
        auto_approve: cli_args.auto_approve,
        ..ToolsConfig::default()
    };
    config.hooks = Default::default();
    config.mcp.servers.clear();

    Ok(config)
}

/// Restrict the embedded engine's skill discovery to WorkMate-owned roots.
///
/// Without this, aionrs' default loader walks the WORKSPACE for
/// `.csbu-workmate/skills` / `.aionrs/skills` and also reads the user-level
/// aionrs directory: an opened (possibly untrusted) repository could ship a
/// skill that every session in that folder then loads, and skills pinned to one
/// assistant leak to every other session (B-13). Isolated mode loads only the
/// given roots plus aionrs' bundled skills, and is applied even when `roots` is
/// empty so a missing view degrades to "no WorkMate skills", never to the
/// workspace.
pub(crate) fn isolate_session_skills(bootstrap: AgentBootstrap, roots: Vec<PathBuf>) -> AgentBootstrap {
    bootstrap.isolated_skill_dirs(roots)
}

/// Directory used as aionrs' "project dir" for config resolution.
///
/// aionrs reads `<project_dir>/.aionrs.toml`. The embedded runtime must never
/// pick up a file from the user's workspace, so resolution is pointed at the
/// WorkMate-owned session directory instead.
fn embedded_config_project_dir(config_extra: &AionrsResolvedConfig) -> PathBuf {
    config_extra.session_directory.clone()
}

/// C-02: `ToolSearch` is present but nothing is deferred, so it can only
/// answer "nothing found". From the 0.2.25 pin aionrs registers `ToolSearch`
/// only while a deferred tool exists, so on a healthy runtime this is always
/// `false`; it stays on the tool surface as a regression tripwire.
pub(crate) fn aionrs_tool_search_inert(entries: &[aionui_api_types::ToolSurfaceEntry]) -> bool {
    entries.iter().any(|entry| entry.name == "ToolSearch") && !entries.iter().any(|entry| entry.deferred == Some(true))
}

/// Wire label for the runtime tool policy reported in the tool surface.
pub(crate) fn aionrs_tool_policy_label(policy: AionrsRuntimeToolPolicy) -> &'static str {
    match policy {
        AionrsRuntimeToolPolicy::Unrestricted => "unrestricted",
        AionrsRuntimeToolPolicy::StrictPlanning => "strict_planning",
    }
}

/// `AIONUI_*` runtime variables an MCP server may still receive. aionrs 0.2.25
/// strips every `AIONUI_*` variable from MCP server environments unless it is
/// listed here. No Core-launched MCP server reads one (the team bridge uses its
/// explicit `TEAM_MCP_*` env; helper CLIs run through `ExecCommand`, whose
/// environment is unchanged), so the list is deliberately empty.
pub(crate) const CORE_MCP_ENV_PASSTHROUGH: &[&str] = &[];

/// `ToolSearch` only returns tool schemas from the in-memory registry
/// snapshot: no side effects, nothing leaves the process. With MCP tools
/// deferred (C-02) it runs before most MCP calls, so it must not cost the user
/// an extra approval card in the default mode.
pub(crate) fn allow_tool_search_without_approval(config: &mut Config) {
    if !config.tools.allow_list.iter().any(|name| name == "ToolSearch") {
        config.tools.allow_list.push("ToolSearch".to_owned());
    }
}

fn apply_runtime_tool_policy(config: &mut Config, policy: AionrsRuntimeToolPolicy) -> ToolPolicy {
    match policy {
        AionrsRuntimeToolPolicy::Unrestricted => ToolPolicy::Unrestricted,
        AionrsRuntimeToolPolicy::StrictPlanning => {
            // Hooks and MCP processes execute outside individual built-in tool
            // bodies. Disable them before bootstrap so they cannot become a
            // side-effect path around the exact-name runtime gate.
            config.hooks = Default::default();
            config.mcp.servers.clear();
            config.plan.enabled = false;
            ToolPolicy::allow_only(AION_STRICT_PLANNING_ALLOWED_TOOLS)
        }
    }
}

/// E7-4: a route_only Squad Leader may not spawn sub-agents, write files or
/// run commands. aionrs gates exact tool names both when advertising tools
/// and before execution, so narrow an unrestricted policy to read-only
/// built-ins + the Team route tools; hooks and plan tools are side-effect
/// paths outside that gate, so they go too. A stricter policy already in
/// force (StrictPlanning) is kept. Members are not narrowed here (their
/// allow-list would need post-bootstrap MCP names) — the preview reports
/// aionrs Members as `unenforceable`.
pub(crate) fn apply_squad_tool_profile(
    config: &mut Config,
    policy: ToolPolicy,
    profile: Option<aionui_api_types::SquadToolProfile>,
) -> ToolPolicy {
    if profile != Some(aionui_api_types::SquadToolProfile::RouteOnlyLeader) || policy != ToolPolicy::Unrestricted {
        return policy;
    }
    config.hooks = Default::default();
    config.plan.enabled = false;
    let allowed =
        aionui_api_types::aionrs_route_only_leader_allowed_tools(aionui_api_types::SQUAD_ROUTE_ONLY_LEADER_TOOLS);
    ToolPolicy::allow_only(allowed.iter().map(String::as_str))
}

#[derive(Clone, Debug)]
struct AionrsFinalInputDumpContext {
    dump_dir: PathBuf,
    provider: String,
    model: String,
    base_url: Option<String>,
    system_prompt: Option<String>,
    session_mode: Option<String>,
    skills: Vec<String>,
    mcp_servers: HashMap<String, McpServerConfig>,
    runtime_env: Vec<(String, String)>,
}

fn build_aionrs_final_input_dump_value(
    conversation_id: &str,
    workspace: &str,
    context: &AionrsFinalInputDumpContext,
    data: &SendMessageData,
) -> Value {
    serde_json::json!({
        "kind": "aionrs-final-input",
        "backend": "aionrs",
        "conversation_id": conversation_id,
        "session_id": "none",
        "msg_id": data.msg_id,
        "turn_id": data.turn_id.as_deref().unwrap_or("none"),
        "input": {
            "system_prompt": context.system_prompt.as_deref(),
            "user_content": &data.content,
        },
        "resolved_context": {
            "provider": &context.provider,
            "model": &context.model,
            "base_url": context.base_url.as_deref(),
            "workspace": {
                "path": workspace,
            },
            "session_mode": context.session_mode.as_deref(),
            "skills": &context.skills,
            "mcp_servers": serde_json::to_value(&context.mcp_servers).unwrap_or(Value::Null),
            "runtime_env": &context.runtime_env,
        },
    })
}

pub struct AionrsAgentManager {
    runtime: AgentRuntime,
    engine: Mutex<AgentEngine>,
    injection_handle: InjectionHandle,
    /// Static slash command metadata captured at bootstrap so UI lookups do
    /// not wait behind an active `engine.run()` turn.
    slash_commands: Vec<SlashCommandItem>,
    /// E2 (C-09): the real tool surface captured at bootstrap.
    tool_surface: aionui_api_types::ConversationToolSurface,
    /// Holds `Arc<McpManager>` instances alive for the duration of this agent's
    /// lifetime. The managers are not accessed after construction — they exist
    /// solely so their underlying MCP connections outlive the engine's event
    /// loop. Rust drops them here, in field-declaration order, after `engine`
    /// and `runtime` are dropped. See the explicit `Drop` impl below.
    #[allow(dead_code)] // intentional: lifetime-extension only; see Drop impl
    mcp_managers: Vec<Arc<McpManager>>,
    approval_manager: Arc<ToolApprovalManager>,
    /// Session-wide auto-approve flag shared with the aionrs tool confirmer
    /// and Skill permission checker. Flipped by `set_mode` so leaving YOLO
    /// restores approval without rebuilding the session.
    auto_approve: Arc<AtomicBool>,
    confirmations: Arc<RwLock<Vec<Confirmation>>>,
    final_input_dump: Option<AionrsFinalInputDumpContext>,
    /// Signalled by `cancel()` to abort an in-flight `engine.run()` via
    /// `tokio::select!` in `send_message()`.
    cancel_notify: Arc<Notify>,
    /// Signalled after an in-flight turn emits its terminal event.
    turn_finished_notify: Arc<Notify>,
    /// Last cumulative engine counters. `AgentResult.usage` is session-wide,
    /// while the usage ledger must receive exactly one turn's spend.
    last_total_usage: Mutex<TokenUsage>,
}

impl Drop for AionrsAgentManager {
    fn drop(&mut self) {
        // McpManagers are held alive by the `mcp_managers` field specifically
        // so they outlive the agent's event loop. No explicit cleanup is needed
        // here — the Arc drop path releases each McpManager's underlying MCP
        // connection. This impl exists to document the intentional Drop-order
        // semantics rather than as a lint escape hatch.
    }
}

impl AionrsAgentManager {
    pub async fn new(
        conversation_id: String,
        workspace: String,
        config_extra: AionrsResolvedConfig,
        resume_session: Option<Session>,
    ) -> Result<Self, AgentError> {
        let runtime = AgentRuntime::new(conversation_id.clone(), workspace.clone(), 128);
        let sink: Arc<dyn OutputSink> = Arc::new(BackendOutputSink::new(runtime.event_sender()));
        let runtime_env = config_extra.runtime_env.clone();
        let image_input_override = config_extra.compat_overrides.image_input;
        let image_input_capability = image_input_override.unwrap_or_else(|| {
            resolve_image_input_capability(
                &config_extra.provider,
                config_extra.base_url.as_deref(),
                &config_extra.model,
            )
        });
        info!(
            conversation_id = %conversation_id,
            provider = %config_extra.provider,
            model = %config_extra.model,
            image_input_capability = ?image_input_capability,
            image_input_source = if image_input_override.is_some() { "provider_settings" } else { "catalog" },
            "Resolved image input capability for Aionrs model"
        );
        let final_input_dump = config_extra
            .prompt_dump_dir
            .clone()
            .map(|dump_dir| AionrsFinalInputDumpContext {
                dump_dir,
                provider: config_extra.provider.clone(),
                model: config_extra.model.clone(),
                base_url: config_extra.base_url.clone(),
                system_prompt: config_extra.system_prompt.clone(),
                session_mode: config_extra.session_mode.clone(),
                skills: config_extra.skills.clone(),
                mcp_servers: config_extra.extra_mcp_servers.clone(),
                runtime_env: config_extra.runtime_env.clone(),
            });

        let cli_args = CliArgs {
            provider: Some(config_extra.provider.clone()),
            api_key: Some(config_extra.api_key.clone()),
            base_url: config_extra.base_url.clone(),
            model: Some(config_extra.model.clone()),
            max_tokens: None,
            max_turns: config_extra.max_turns,
            max_tool_call_malformed_turns: config_extra.max_tool_call_malformed_turns,
            max_tool_call_failure_turns: config_extra.max_tool_call_failure_turns,
            system_prompt: config_extra.system_prompt.clone(),
            profile: None,
            auto_approve: config_extra.session_mode.as_deref() == Some("yolo"),
            thinking: None,
            thinking_budget: None,
            project_dir: Some(embedded_config_project_dir(&config_extra)),
        };

        let mut config = resolve_aionui_config(&cli_args)?;

        // Backend-specific overrides
        config.bedrock = config_extra.bedrock_config;
        config.session.enabled = true;
        config.session.directory = config_extra.session_directory.to_string_lossy().into_owned();
        config.compat.image_input = Some(image_input_capability);

        if let Some(mode) = config_extra.compat_overrides.openai_api_mode {
            config.compat.transport.openai_api_mode = Some(mode);
        }
        if let Some(field) = config_extra.compat_overrides.max_tokens_field {
            config.compat.transport.max_tokens_field = Some(field);
        }
        if let Some(path) = config_extra.compat_overrides.api_path {
            config.compat.transport.api_path = Some(path);
        }

        if config_extra.tool_policy == AionrsRuntimeToolPolicy::Unrestricted
            && !config_extra.extra_mcp_servers.is_empty()
        {
            config.mcp.servers.extend(config_extra.extra_mcp_servers.clone());
        }
        let tool_policy = apply_runtime_tool_policy(&mut config, config_extra.tool_policy);
        let tool_policy = apply_squad_tool_profile(&mut config, tool_policy, config_extra.squad_tool_profile);
        allow_tool_search_without_approval(&mut config);
        // E2 (C-09): the MCP servers that actually start are exactly the ones in
        // this Core-assembled config (after the policy pass above).
        let mut mcp_server_names: Vec<String> = config.mcp.servers.keys().cloned().collect();
        mcp_server_names.sort();
        info!(
            conversation_id = %conversation_id,
            policy = ?config_extra.tool_policy,
            "Applied Aion runtime tool policy"
        );

        let is_resume = resume_session.is_some();
        let last_total_usage = resume_session
            .as_ref()
            .map(|session| session.total_usage.clone())
            .unwrap_or_default();
        let provider_label = config.provider_label.clone();

        let mut bootstrap = isolate_session_skills(
            AgentBootstrap::new(config, &workspace, sink)
                .runtime_env(runtime_env)
                .mcp_env_passthrough(CORE_MCP_ENV_PASSTHROUGH.iter().map(|name| (*name).to_owned()).collect())
                .tool_policy(tool_policy),
            config_extra.skill_roots.clone(),
        );
        if let Some(session) = resume_session {
            info!(
                conversation_id = %conversation_id,
                session_id = %session.id,
                message_count = session.messages.len(),
                "Resuming aionrs session"
            );
            bootstrap = bootstrap.resume(session);
        }

        let result = bootstrap
            .build()
            .await
            .map_err(|e| AgentError::internal(format!("Agent bootstrap failed: {e}")))?;

        let mut engine = result.engine;
        if !is_resume && let Err(e) = engine.init_session(&provider_label, &workspace, Some(&conversation_id)) {
            error!(
                conversation_id = %conversation_id,
                error = %ErrorChain(&*e),
                "Failed to init session, continuing without persistence"
            );
        }

        let approval_manager = Arc::new(ToolApprovalManager::new());
        let auto_approve = engine.auto_approve_handle();

        if let Some(mode_str) = &config_extra.session_mode {
            let mode = parse_session_mode(mode_str);
            approval_manager.set_mode(mode);
            info!(
                conversation_id = %conversation_id,
                session_mode = mode_str,
                "Aionrs initial session mode applied"
            );
        }

        let confirmations = Arc::new(RwLock::new(Vec::new()));
        let protocol_sink = BackendProtocolSink::new(runtime.event_sender(), confirmations.clone());
        engine.set_approval_manager(approval_manager.clone());
        engine.set_protocol_writer(Arc::new(protocol_sink));
        let injection_handle = engine.injection_handle();
        // E2 (C-09): the registry is fixed once bootstrap returns (MCP tools are
        // registered during build), so capture it here — reading it later would
        // wait behind the engine lock held by an active `engine.run()` turn.
        let registry_names = engine.tool_names();
        let mcp_tools: Vec<(String, String)> = result
            .mcp_managers
            .iter()
            .flat_map(|manager| {
                manager
                    .all_tools()
                    .into_iter()
                    .map(|(server, tool)| (server.to_owned(), tool.name.clone()))
                    .collect::<Vec<_>>()
            })
            .collect();
        let mut entries = aionui_api_types::normalize_aionrs_tools(&registry_names, &mcp_tools);
        {
            let registry = engine.registry_mut();
            for entry in &mut entries {
                entry.deferred = registry.get(&entry.name).map(|tool| tool.is_deferred());
            }
        }
        let tool_search_inert = aionrs_tool_search_inert(&entries);
        let tool_surface = aionui_api_types::ConversationToolSurface {
            source: aionui_api_types::ToolSurfaceSource::AionrsRegistry,
            entries,
            tool_search_inert,
            // aionrs only starts the Core-assembled config: nothing is ambient.
            external_mcp_servers: Vec::new(),
            tools: registry_names,
            mcp_servers: mcp_server_names
                .into_iter()
                .map(|name| aionui_api_types::ToolSurfaceMcpServer {
                    name,
                    status: None,
                    external: false,
                })
                .collect(),
            mcp_isolation: aionui_api_types::McpIsolation::Strict,
            tool_policy: Some(aionrs_tool_policy_label(config_extra.tool_policy).to_owned()),
            mcp_discovery: aionui_api_types::McpDiscovery::Reported,
        };
        let slash_commands = engine
            .slash_command_list()
            .into_iter()
            .map(|(command, description)| SlashCommandItem {
                command,
                description,
                completion_behavior: None,
                empty_turn_tip_code: None,
                empty_turn_tip_params: None,
            })
            .collect();

        runtime.transition_to(ConversationStatus::Pending);

        Ok(Self {
            runtime,
            engine: Mutex::new(engine),
            injection_handle,
            slash_commands,
            tool_surface,
            mcp_managers: result.mcp_managers,
            approval_manager,
            auto_approve,
            confirmations,
            final_input_dump,
            cancel_notify: Arc::new(Notify::new()),
            turn_finished_notify: Arc::new(Notify::new()),
            last_total_usage: Mutex::new(last_total_usage),
        })
    }

    /// E2 (C-08/C-09): the tool surface this engine actually exposes.
    pub fn tool_surface(&self) -> aionui_api_types::ConversationToolSurface {
        self.tool_surface.clone()
    }

    /// Queue host input for the next model boundary of the active turn.
    pub fn inject(&self, input_id: String, content: String) -> Result<(), AgentError> {
        if content.trim().is_empty() {
            return Err(AgentError::bad_request("injected input must not be empty"));
        }
        if self.runtime.status() != Some(ConversationStatus::Running) {
            return Err(AgentError::conflict("too_late"));
        }
        self.injection_handle.enqueue(input_id, content);
        Ok(())
    }

    async fn complete_successful_turn(&self, cumulative_usage: TokenUsage, model: &str) {
        let turn_usage = {
            let mut previous = self.last_total_usage.lock().await;
            let delta = TokenUsage {
                input_tokens: cumulative_usage.input_tokens.saturating_sub(previous.input_tokens),
                output_tokens: cumulative_usage.output_tokens.saturating_sub(previous.output_tokens),
                cache_creation_tokens: cumulative_usage
                    .cache_creation_tokens
                    .saturating_sub(previous.cache_creation_tokens),
                cache_read_tokens: cumulative_usage
                    .cache_read_tokens
                    .saturating_sub(previous.cache_read_tokens),
            };
            *previous = cumulative_usage;
            delta
        };

        let total_tokens = turn_usage.input_tokens.saturating_add(turn_usage.output_tokens);
        if total_tokens > 0 {
            let mut meta = serde_json::json!({
                "total_tokens": total_tokens,
                "input_tokens": turn_usage.input_tokens,
                "output_tokens": turn_usage.output_tokens,
            });
            if turn_usage.cache_read_tokens > 0 {
                meta["cached_read_tokens"] = serde_json::json!(turn_usage.cache_read_tokens);
            }
            if turn_usage.cache_creation_tokens > 0 {
                meta["cached_write_tokens"] = serde_json::json!(turn_usage.cache_creation_tokens);
            }
            // aionrs reports no context window of its own (`size: 0` means
            // "unknown"). Fill it from the built-in model catalog for the
            // engine's active model; an unknown model keeps `size: 0`.
            let size = aionui_common::catalog_context_window(model).unwrap_or(0);
            self.runtime.emit(AgentStreamEvent::AcpContextUsage(serde_json::json!({
                "used": total_tokens,
                "size": size,
                "_meta": meta,
            })));
        }

        info!(
            conversation_id = %self.runtime.conversation_id(),
            input_tokens = turn_usage.input_tokens,
            output_tokens = turn_usage.output_tokens,
            cached_read_tokens = turn_usage.cache_read_tokens,
            cached_write_tokens = turn_usage.cache_creation_tokens,
            "Aionrs turn usage finalized"
        );
        self.runtime.emit_finish_data(FinishEventData {
            session_id: None,
            input_tokens: (total_tokens > 0).then_some(turn_usage.input_tokens),
            output_tokens: (total_tokens > 0).then_some(turn_usage.output_tokens),
        });
    }

    fn request_stop(&self, reason: Option<AgentKillReason>, operation: &'static str) -> bool {
        let was_running = self.runtime.status() == Some(ConversationStatus::Running);

        if let Ok(mut confs) = self.confirmations.write() {
            confs.clear();
        }

        if was_running {
            self.cancel_notify.notify_waiters();
        }

        info!(
            conversation_id = %self.runtime.conversation_id(),
            ?reason,
            was_running,
            operation,
            "Aionrs stop signal requested"
        );

        was_running
    }

    fn dump_aionrs_final_input(&self, data: &SendMessageData) {
        let Some(context) = self.final_input_dump.as_ref() else {
            return;
        };

        let value = build_aionrs_final_input_dump_value(
            self.runtime.conversation_id(),
            self.runtime.workspace(),
            context,
            data,
        );
        let input = value.get("input").cloned().unwrap_or(Value::Null);
        let resolved_context = value.get("resolved_context").cloned().unwrap_or(Value::Null);

        match dump_agent_final_input(
            &context.dump_dir,
            AgentFinalInputDump {
                kind: "aionrs-final-input",
                backend: "aionrs",
                conversation_id: self.runtime.conversation_id(),
                session_id: None,
                msg_id: Some(data.msg_id.as_str()),
                turn_id: data.turn_id.as_deref(),
                input,
                resolved_context,
            },
        ) {
            Ok(path) => {
                debug!(
                    conversation_id = %self.runtime.conversation_id(),
                    msg_id = %data.msg_id,
                    path = %path.display(),
                    "DEV agent final input dump written"
                );
            }
            Err(error) => {
                warn!(
                    conversation_id = %self.runtime.conversation_id(),
                    msg_id = %data.msg_id,
                    error = %error,
                    "DEV agent final input dump failed"
                );
            }
        }
    }
}

#[async_trait::async_trait]
impl IAgentTask for AionrsAgentManager {
    fn agent_type(&self) -> AgentType {
        AgentType::Aionrs
    }

    fn conversation_id(&self) -> &str {
        self.runtime.conversation_id()
    }

    fn workspace(&self) -> &str {
        self.runtime.workspace()
    }

    fn status(&self) -> Option<ConversationStatus> {
        self.runtime.status()
    }

    fn last_activity_at(&self) -> TimestampMs {
        self.runtime.last_activity_at()
    }

    fn subscribe(&self) -> broadcast::Receiver<AgentStreamEvent> {
        self.runtime.subscribe()
    }

    async fn send_message(&self, data: SendMessageData) -> Result<(), AgentSendError> {
        let started_at = now_ms();
        info!(
            conversation_id = %self.runtime.conversation_id(),
            msg_id = %data.msg_id,
            turn_id = data.turn_id.as_deref().unwrap_or("none"),
            "Aionrs send_message started"
        );
        self.runtime.bump_activity();
        self.runtime.reset_for_new_turn(ConversationStatus::Running);
        self.dump_aionrs_final_input(&data);

        // Keep attachment paths in the provider-independent history. Images
        // are loaded on demand by aionrs's ViewImage tool.
        debug!(
            attachment_count = data.files.len(),
            "Building structured Aionrs content blocks"
        );
        let content_blocks = build_content_blocks(&data.content, &data.files);
        debug!(
            block_count = content_blocks.len(),
            "Built structured Aionrs content blocks"
        );

        // One anchor for both history stores: the conversation-layer turn id
        // is stamped onto this turn's DB message rows (BackendTurnBound →
        // stream persistence, mirroring the codex reader) AND onto the
        // engine's session messages, so an at-turn fork can cut both at the
        // same point.
        let turn_anchor = data
            .turn_id
            .clone()
            .unwrap_or_else(|| format!("turn_{}", generate_short_id()));
        let _ = self
            .runtime
            .event_sender()
            .send(AgentStreamEvent::BackendTurnBound(turn_anchor.clone()));

        let mut engine = self.engine.lock().await;
        engine.set_next_turn_id(Some(turn_anchor));

        let result = tokio::select! {
            res = engine.run_with_blocks(content_blocks, &data.msg_id) => Some(res),
            _ = self.cancel_notify.notified() => {
                info!(
                    conversation_id = %self.runtime.conversation_id(),
                    "Aionrs engine.run() cancelled by stop signal"
                );
                engine.abort_current_turn("Tool execution canceled by user");
                None
            }
        };

        let elapsed_ms = now_ms() - started_at;
        self.runtime.bump_activity();

        let send_result = match result {
            Some(Ok(result)) => {
                info!(
                    conversation_id = %self.runtime.conversation_id(),
                    elapsed_ms,
                    "Aionrs engine.run() completed, emitting Finish"
                );
                let model = engine.context_status().model;
                self.complete_successful_turn(result.usage, &model).await;
                Ok(())
            }
            Some(Err(e)) => {
                let summary = aionrs_runtime_error_summary(&e);
                error!(
                    conversation_id = %self.runtime.conversation_id(),
                    elapsed_ms,
                    error = %ErrorChain(&e),
                    "Aionrs engine.run() failed, emitting Error"
                );
                error!(
                    target: "aionui_feedback_diagnostics",
                    diagnostic_event = "feedback.runtime.aionrs_error",
                    conversation_id = %self.runtime.conversation_id(),
                    msg_id = %data.msg_id,
                    turn_id = data.turn_id.as_deref().unwrap_or("none"),
                    elapsed_ms,
                    error_kind = summary.kind,
                    provider_error_class = summary.provider_error_class,
                    http_status = summary.http_status,
                    failure_count = summary.failure_count,
                    failure_limit = summary.failure_limit,
                    "feedback.runtime.aionrs_error"
                );
                let send_error = aionrs_engine_error_to_send_error(&e);
                self.runtime.emit_error_data(send_error.stream_error().clone());
                Err(send_error)
            }
            None => {
                self.runtime.emit_finish(None);
                Ok(())
            }
        };
        self.turn_finished_notify.notify_waiters();
        send_result
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        self.request_stop(None, "cancel");
        Ok(())
    }

    fn kill(&self, reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        self.request_stop(reason, "kill");
        Ok(())
    }
}

impl AionrsAgentManager {
    pub fn kill_and_wait(&self, reason: Option<AgentKillReason>) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        let was_running = self.request_stop(reason, "kill");
        let turn_finished_notify = Arc::clone(&self.turn_finished_notify);
        let runtime = self.runtime.clone();
        let conversation_id = self.runtime.conversation_id().to_owned();

        Box::pin(async move {
            if was_running
                && timeout(Duration::from_secs(5), async {
                    while runtime.status() == Some(ConversationStatus::Running) {
                        turn_finished_notify.notified().await;
                    }
                })
                .await
                .is_err()
            {
                warn!(
                    conversation_id,
                    "Timed out waiting for aionrs turn to finish after kill"
                );
            }
        })
    }
}

/// What an already-resolved confirm body grants on the aionrs tool approval
/// manager. Fails closed: only an explicit grant value approves; `cancel`,
/// `reject`, unknown, empty or missing values deny. `proceed_always` /
/// `allow_always` remember the grant; the legacy flag can widen any grant.
pub(crate) fn aionrs_grant_scope(data: &Value, always_allow: bool) -> Option<ApprovalScope> {
    match data.get("value").and_then(Value::as_str)? {
        "proceed_always" | "allow_always" => Some(ApprovalScope::Always),
        "proceed_once" | "allow" if always_allow => Some(ApprovalScope::Always),
        "proceed_once" | "allow" => Some(ApprovalScope::Once),
        _ => None,
    }
}

/// Aionrs-specific operations reached through `AgentInstance::Aionrs(..)`
/// matches in the routes + services.
impl AionrsAgentManager {
    pub fn confirm(&self, _msg_id: &str, call_id: &str, data: Value, always_allow: bool) -> Result<(), AgentError> {
        if let Ok(mut confs) = self.confirmations.write() {
            confs.retain(|c| c.call_id != call_id);
        }

        let value = data.get("value").and_then(|v| v.as_str()).unwrap_or("");
        let scope = aionrs_grant_scope(&data, always_allow);

        debug!(
            conversation_id = %self.runtime.conversation_id(),
            call_id,
            value,
            always_allow,
            granted = scope.is_some(),
            "Aionrs confirm"
        );

        match scope {
            Some(scope) => self.approval_manager.approve(call_id, scope),
            None => self.approval_manager.resolve(
                call_id,
                ToolApprovalResult::Denied {
                    reason: "User denied the tool request".into(),
                },
            ),
        }
        Ok(())
    }

    pub fn get_confirmations(&self) -> Vec<Confirmation> {
        self.confirmations.read().map(|c| c.clone()).unwrap_or_default()
    }

    pub fn check_approval(&self, action: &str, _command_type: Option<&str>) -> bool {
        self.approval_manager.is_auto_approved(action)
    }

    pub async fn mode(&self) -> Result<AgentModeResponse, AgentError> {
        Ok(AgentModeResponse {
            mode: self.approval_manager.current_mode(),
            initialized: true,
        })
    }

    pub async fn set_mode(&self, mode: &str) -> Result<(), AgentError> {
        let prev = self.approval_manager.current_mode();
        let parsed = parse_session_mode(mode);
        self.auto_approve.store(parsed == SessionMode::Yolo, Ordering::SeqCst);
        self.approval_manager.set_mode(parsed);
        info!(
            conversation_id = %self.runtime.conversation_id(),
            from = prev,
            to = mode,
            "Aionrs session mode switched"
        );
        Ok(())
    }

    pub async fn config_options(&self) -> Result<GetConfigOptionsResponse, AgentError> {
        Ok(GetConfigOptionsResponse {
            config_options: vec![aionrs_mode_config_option(self.approval_manager.current_mode())],
        })
    }

    pub async fn set_config_option(&self, option_id: &str, value: &str) -> Result<SetConfigOptionResponse, AgentError> {
        let option_id = option_id.trim();
        let value = value.trim();

        if option_id != AIONRS_MODE_OPTION_ID {
            return Err(AgentError::bad_request(format!(
                "Config option '{option_id}' is not available"
            )));
        }
        if !is_aionrs_session_mode(value) {
            return Err(AgentError::bad_request(format!(
                "Value '{value}' is not selectable for config option '{option_id}'"
            )));
        }

        self.set_mode(value).await?;
        Ok(SetConfigOptionResponse {
            confirmation: ConfigOptionConfirmation::Observed,
            config_options: Some(self.config_options().await?.config_options),
        })
    }

    pub async fn get_slash_commands(&self) -> Result<Vec<SlashCommandItem>, AgentError> {
        Ok(self.slash_commands.clone())
    }
}

const AIONRS_MODE_OPTION_ID: &str = "mode";

fn is_aionrs_session_mode(s: &str) -> bool {
    matches!(s, "default" | "auto_edit" | "yolo")
}

fn aionrs_mode_config_option(current_value: String) -> AcpConfigOptionDto {
    AcpConfigOptionDto {
        id: AIONRS_MODE_OPTION_ID.to_owned(),
        name: Some("Mode".to_owned()),
        label: None,
        description: None,
        category: Some("mode".to_owned()),
        option_type: "select".to_owned(),
        current_value: Some(current_value),
        options: vec![
            aionrs_mode_select_option("default", "Default"),
            aionrs_mode_select_option("auto_edit", "Auto Edit"),
            aionrs_mode_select_option("yolo", "YOLO"),
        ],
    }
}

fn aionrs_mode_select_option(value: &str, name: &str) -> AcpConfigSelectOptionDto {
    AcpConfigSelectOptionDto {
        value: value.to_owned(),
        name: Some(name.to_owned()),
        label: None,
        description: None,
    }
}

fn parse_session_mode(s: &str) -> SessionMode {
    match s {
        "auto_edit" => SessionMode::AutoEdit,
        "yolo" => SessionMode::Yolo,
        _ => SessionMode::Default,
    }
}

#[cfg(test)]
#[path = "agent_test.rs"]
mod agent_test;

#[cfg(test)]
mod tool_surface_tests {
    use super::aionrs_tool_search_inert;
    use aionui_api_types::ToolSurfaceEntry;

    fn entry(name: &str, deferred: bool) -> ToolSurfaceEntry {
        ToolSurfaceEntry {
            deferred: Some(deferred),
            ..ToolSurfaceEntry::builtin(name)
        }
    }

    #[test]
    fn c02_tool_search_inert_only_without_deferred_tools() {
        assert!(aionrs_tool_search_inert(&[
            entry("ToolSearch", false),
            entry("search", false)
        ]));
        assert!(!aionrs_tool_search_inert(&[
            entry("ToolSearch", false),
            entry("search", true)
        ]));
        assert!(
            !aionrs_tool_search_inert(&[entry("Read", false)]),
            "no ToolSearch, nothing inert"
        );
    }
}
