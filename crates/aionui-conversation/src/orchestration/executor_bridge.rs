//! Bridge between the pure orchestration stack and any async LLM/agent text
//! completion backend.
//!
//! [`PromptDrivenStepRunner`] turns an [`OrchestrationTextCompletionClient`]
//! into an [`OrchestrationStepRunner`] by building the step execution prompt,
//! calling the backend under a timeout and parsing the reply.
//! [`LlmOrchestrationPlanner`] asks the same kind of backend for an initial
//! plan (falling back deterministically to a safe single-step plan) or for a
//! replan proposal (never silently fabricated).
//!
//! No migration, route or persistence lives here.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::coordinator::{OrchestrationStepRunner, StepExecutionContext, StepExecutionOutcome};
use super::plan_schema::OrchestrationPlan;
use super::planner::{OrchestrationPlanParseError, build_fallback_single_step_plan, parse_orchestration_plan_json};
use super::prompt::{
    OrchestrationPromptContext, OrchestrationPromptMessages, OrchestrationReplanPromptContext, build_planning_messages,
    build_replan_messages,
};
use super::step_execution::{build_step_execution_messages, parse_step_execution_outcome};

/// Default timeout for one step execution completion.
pub const DEFAULT_STEP_COMPLETION_TIMEOUT: Duration = Duration::from_secs(120);
/// Default timeout for one planning or replan completion.
pub const DEFAULT_PLAN_COMPLETION_TIMEOUT: Duration = Duration::from_secs(60);

/// Goal used for the fallback plan when the user's goal itself is empty.
const PLACEHOLDER_FALLBACK_GOAL: &str = "Untitled goal";

/// A system + user prompt pair sent to a text completion backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionRequest {
    pub system_prompt: String,
    pub user_prompt: String,
    /// Role assigned to the step, when the request executes a step.
    pub role_hint: Option<String>,
    /// Step being executed, when the request executes a step.
    pub step_id: Option<String>,
}

impl CompletionRequest {
    /// Request built from prompt messages, without step metadata.
    pub fn from_messages(messages: OrchestrationPromptMessages) -> Self {
        Self {
            system_prompt: messages.system,
            user_prompt: messages.user,
            role_hint: None,
            step_id: None,
        }
    }
}

/// Why a text completion backend could not produce a reply.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CompletionClientError {
    /// The provider or transport failed.
    #[error("completion provider error: {0}")]
    Provider(String),
    /// The backend itself reported a timeout.
    #[error("completion client timed out")]
    Timeout,
    /// The backend returned no usable text.
    #[error("completion client returned an empty response")]
    EmptyResponse,
    /// The request was canceled before a reply arrived.
    #[error("completion was canceled")]
    Canceled,
}

/// Async text completion backend used by the orchestration bridge.
#[async_trait]
pub trait OrchestrationTextCompletionClient: Send + Sync {
    async fn complete(&self, request: CompletionRequest) -> Result<String, CompletionClientError>;
}

#[async_trait]
impl<T: OrchestrationTextCompletionClient + ?Sized> OrchestrationTextCompletionClient for Arc<T> {
    async fn complete(&self, request: CompletionRequest) -> Result<String, CompletionClientError> {
        (**self).complete(request).await
    }
}

/// Outcome of one completion call after applying the bridge timeout.
enum CompletionCall {
    Text(String),
    Failed(String),
}

async fn call_with_timeout<C: OrchestrationTextCompletionClient + ?Sized>(
    client: &C,
    request: CompletionRequest,
    timeout: Duration,
) -> CompletionCall {
    match tokio::time::timeout(timeout, client.complete(request)).await {
        Err(_elapsed) => CompletionCall::Failed(format!("completion timed out after {} ms", timeout.as_millis())),
        Ok(Err(err)) => CompletionCall::Failed(err.to_string()),
        Ok(Ok(text)) if text.trim().is_empty() => {
            CompletionCall::Failed(CompletionClientError::EmptyResponse.to_string())
        }
        Ok(Ok(text)) => CompletionCall::Text(text),
    }
}

/// [`OrchestrationStepRunner`] that executes each step through a text
/// completion backend using the step execution prompt and outcome parser.
pub struct PromptDrivenStepRunner<C> {
    client: C,
    step_timeout: Duration,
}

impl<C> PromptDrivenStepRunner<C> {
    /// Runner with [`DEFAULT_STEP_COMPLETION_TIMEOUT`].
    pub fn new(client: C) -> Self {
        Self {
            client,
            step_timeout: DEFAULT_STEP_COMPLETION_TIMEOUT,
        }
    }

    /// Runner with a custom per-step timeout.
    pub fn with_step_timeout(client: C, step_timeout: Duration) -> Self {
        Self { client, step_timeout }
    }

    pub fn step_timeout(&self) -> Duration {
        self.step_timeout
    }

    pub fn client(&self) -> &C {
        &self.client
    }
}

impl<C: std::fmt::Debug> std::fmt::Debug for PromptDrivenStepRunner<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PromptDrivenStepRunner")
            .field("client", &self.client)
            .field("step_timeout", &self.step_timeout)
            .finish()
    }
}

#[async_trait]
impl<C: OrchestrationTextCompletionClient> OrchestrationStepRunner for PromptDrivenStepRunner<C> {
    async fn run_step(&self, ctx: StepExecutionContext) -> StepExecutionOutcome {
        let messages = build_step_execution_messages(&ctx);
        let request = CompletionRequest {
            system_prompt: messages.system,
            user_prompt: messages.user,
            role_hint: ctx.step.role.clone(),
            step_id: Some(ctx.step.id.clone()),
        };
        match call_with_timeout(&self.client, request, self.step_timeout).await {
            CompletionCall::Text(text) => parse_step_execution_outcome(&text),
            CompletionCall::Failed(error) => StepExecutionOutcome::Failed {
                error: format!("step {} could not be executed: {error}", ctx.step.id),
            },
        }
    }
}

/// Result of initial planning through an LLM backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedOrchestration {
    pub plan: OrchestrationPlan,
    /// `true` when the deterministic single-step fallback plan was used.
    pub used_fallback: bool,
    /// Why the fallback was used, when it was.
    pub fallback_reason: Option<String>,
}

/// Why a replan proposal could not be produced. No fallback is fabricated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReplanProposalError {
    /// The backend failed or returned an empty reply.
    #[error("replan completion failed: {0}")]
    Client(CompletionClientError),
    /// The backend did not reply within the planning timeout.
    #[error("replan completion timed out after {} ms", .0.as_millis())]
    Timeout(Duration),
    /// The reply was not a valid orchestration plan.
    #[error("replan proposal is invalid: {0}")]
    InvalidPlan(OrchestrationPlanParseError),
}

/// Planner and replan proposer backed by a text completion backend.
pub struct LlmOrchestrationPlanner<C> {
    client: C,
    plan_timeout: Duration,
}

impl<C> LlmOrchestrationPlanner<C> {
    /// Planner with [`DEFAULT_PLAN_COMPLETION_TIMEOUT`].
    pub fn new(client: C) -> Self {
        Self {
            client,
            plan_timeout: DEFAULT_PLAN_COMPLETION_TIMEOUT,
        }
    }

    /// Planner with a custom planning timeout.
    pub fn with_plan_timeout(client: C, plan_timeout: Duration) -> Self {
        Self { client, plan_timeout }
    }

    pub fn plan_timeout(&self) -> Duration {
        self.plan_timeout
    }

    pub fn client(&self) -> &C {
        &self.client
    }
}

impl<C: std::fmt::Debug> std::fmt::Debug for LlmOrchestrationPlanner<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LlmOrchestrationPlanner")
            .field("client", &self.client)
            .field("plan_timeout", &self.plan_timeout)
            .finish()
    }
}

fn fallback(goal: &str, reason: String) -> PlannedOrchestration {
    let plan = build_fallback_single_step_plan(goal)
        .or_else(|_| build_fallback_single_step_plan(PLACEHOLDER_FALLBACK_GOAL))
        .expect("placeholder fallback goal is non-empty and yields a valid plan");
    PlannedOrchestration {
        plan,
        used_fallback: true,
        fallback_reason: Some(reason),
    }
}

impl<C: OrchestrationTextCompletionClient> LlmOrchestrationPlanner<C> {
    /// Ask the backend for an initial plan for `request.goal`.
    ///
    /// Any backend error, timeout, empty reply, or unparseable / invalid plan
    /// deterministically falls back to the safe single-step plan for the goal.
    pub async fn plan_goal(&self, request: &OrchestrationPromptContext) -> PlannedOrchestration {
        let completion_request = CompletionRequest::from_messages(build_planning_messages(request));
        match call_with_timeout(&self.client, completion_request, self.plan_timeout).await {
            CompletionCall::Failed(reason) => fallback(&request.goal, format!("planner {reason}")),
            CompletionCall::Text(text) => match parse_orchestration_plan_json(&text, &request.goal) {
                Ok(plan) => PlannedOrchestration {
                    plan,
                    used_fallback: false,
                    fallback_reason: None,
                },
                Err(err) => fallback(&request.goal, format!("planner output rejected: {err}")),
            },
        }
    }

    /// Ask the backend for a replacement plan for a running orchestration.
    ///
    /// Unlike [`Self::plan_goal`], failures are returned to the caller so it
    /// can decide whether to fail the run or keep the current plan.
    pub async fn propose_replan(
        &self,
        request: &OrchestrationReplanPromptContext<'_>,
    ) -> Result<OrchestrationPlan, ReplanProposalError> {
        let completion_request = CompletionRequest::from_messages(build_replan_messages(request));
        let text = match tokio::time::timeout(self.plan_timeout, self.client.complete(completion_request)).await {
            Err(_elapsed) => return Err(ReplanProposalError::Timeout(self.plan_timeout)),
            Ok(Err(err)) => return Err(ReplanProposalError::Client(err)),
            Ok(Ok(text)) if text.trim().is_empty() => {
                return Err(ReplanProposalError::Client(CompletionClientError::EmptyResponse));
            }
            Ok(Ok(text)) => text,
        };
        parse_orchestration_plan_json(&text, &request.run_state.plan.goal).map_err(ReplanProposalError::InvalidPlan)
    }
}
