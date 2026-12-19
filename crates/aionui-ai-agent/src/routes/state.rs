use std::sync::Arc;

use crate::{AgentRegistry, AgentService, CodexAccountService, ProviderAccountService, RemoteAgentService};

/// Router state for remote agent routes.
#[derive(Clone)]
pub struct RemoteAgentRouterState {
    pub service: Arc<RemoteAgentService>,
}

#[derive(Clone)]
pub struct AgentRouterState {
    pub agent_registry: Arc<AgentRegistry>,
    pub service: Arc<AgentService>,
    pub codex_account: Arc<CodexAccountService>,
}

/// Router state for unified AI provider account routes.
#[derive(Clone)]
pub struct ProviderAccountsRouterState {
    pub service: Arc<ProviderAccountService>,
}
