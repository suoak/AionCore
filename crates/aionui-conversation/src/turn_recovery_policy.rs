use aionui_api_types::{AgentErrorCode, AgentErrorOwnership, SessionLifetime};
use aionui_common::{AgentKillReason, AgentType};
use tracing::info;

use crate::runtime_state::RuntimeLifecycleState;
use crate::stream_relay::RelayOutcome;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionRecoverySignal {
    CompactFailed,
    ResumeFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnRecoveryDecision {
    None,
    AutoReplayOnce {
        reason: AgentKillReason,
        safe_to_auto_replay: bool,
        session_recovery_signal: Option<SessionRecoverySignal>,
    },
    /// Provider rejected the turn because the prompt exceeded the model context
    /// window. Compact the session once, then replay the original user content.
    /// Distinct from `AutoReplayOnce`: context overflow is not retryable by
    /// itself, and replaying without compacting would fail again immediately.
    CompactThenReplayOnce {
        reason: AgentKillReason,
    },
}

pub struct TurnRecoveryPolicy;

impl TurnRecoveryPolicy {
    pub fn decide(
        agent_type: AgentType,
        backend: Option<&str>,
        session_lifetime: SessionLifetime,
        outcome: &RelayOutcome,
        lifecycle: RuntimeLifecycleState,
        already_replayed: bool,
    ) -> TurnRecoveryDecision {
        let error_code = outcome.terminal.code();
        let retryable = outcome.terminal.retryable();
        let safe_to_auto_replay = outcome.attempt.safe_to_auto_replay();
        let session_recovery_signal = classify_session_recovery_signal(outcome);

        let decision = if lifecycle == RuntimeLifecycleState::Active
            && outcome.terminal.is_error()
            && !already_replayed
            && error_code == Some(AgentErrorCode::UserLlmProviderContextTooLarge)
            && backend_supports_slash_compact(agent_type, backend)
        {
            // Context overflow cannot be fixed by replaying the same prompt.
            // Only backends with a real compact mechanism get CompactThenReplayOnce:
            // Codex thread/compact/start, Claude CLI /compact → compact_boundary,
            // and aionrs, which runs "/compact" locally as real summarization.
            // Antigravity and unknown ACP agents are not known to compact on
            // "/compact" and could treat it as ordinary text, "succeed", then
            // replay the same overflowing prompt.
            TurnRecoveryDecision::CompactThenReplayOnce {
                reason: AgentKillReason::AgentErrorRecovery,
            }
        } else if lifecycle == RuntimeLifecycleState::Active
            && agent_type == AgentType::Acp
            // A Codex turn may already have performed a mutation before its
            // app-server connection fails, even when no visible output or tool
            // event reached WorkMate. Re-attaching the thread is safe; replaying
            // the interrupted turn is not. Keep Codex fail-closed and require a
            // new user turn after recovery.
            && backend != Some("codex")
            && session_lifetime != SessionLifetime::ConnectionScoped
            && outcome.terminal.is_error()
            && retryable == Some(true)
            && error_code != Some(AgentErrorCode::UserLlmProviderModelNotFound)
            && (session_recovery_signal.is_some() || !is_provider_turn_error(error_code, outcome))
            && safe_to_auto_replay
            && !already_replayed
        {
            TurnRecoveryDecision::AutoReplayOnce {
                reason: AgentKillReason::AgentErrorRecovery,
                safe_to_auto_replay,
                session_recovery_signal: session_recovery_signal.clone(),
            }
        } else {
            TurnRecoveryDecision::None
        };

        info!(
            ?agent_type,
            backend = backend.unwrap_or("unknown"),
            ?session_lifetime,
            error_code = ?error_code,
            retryable = ?retryable,
            lifecycle = ?lifecycle,
            already_replayed,
            safe_to_auto_replay,
            session_recovery_signal = ?session_recovery_signal,
            saw_visible_output = outcome.attempt.saw_visible_output,
            saw_tool_or_side_effect = outcome.attempt.saw_tool_or_side_effect,
            persisted_assistant_output = outcome.attempt.persisted_assistant_output,
            decision = ?decision,
            "conversation turn recovery decision"
        );

        decision
    }
}

fn is_provider_turn_error(error_code: Option<AgentErrorCode>, outcome: &RelayOutcome) -> bool {
    if matches!(
        outcome
            .attempt
            .terminal_error
            .as_ref()
            .and_then(|error| error.ownership),
        Some(AgentErrorOwnership::UserLlmProvider)
    ) {
        return true;
    }

    matches!(
        error_code,
        Some(
            AgentErrorCode::UserLlmProviderAuthFailed
                | AgentErrorCode::UserLlmProviderAwsSsoExpired
                | AgentErrorCode::UserLlmProviderPermissionDenied
                | AgentErrorCode::UserLlmProviderBillingRequired
                | AgentErrorCode::UserLlmProviderConfigError
                | AgentErrorCode::UserLlmProviderModelNotFound
                | AgentErrorCode::UserLlmProviderUnsupportedModel
                | AgentErrorCode::UserLlmProviderEndpointNotFound
                | AgentErrorCode::UserLlmProviderInvalidRequest
                | AgentErrorCode::UserLlmProviderInvalidToolSchema
                | AgentErrorCode::UserLlmProviderContextTooLarge
                | AgentErrorCode::UserLlmProviderRateLimited
                | AgentErrorCode::UserLlmProviderTimeout
                | AgentErrorCode::UserLlmProviderNetworkError
                | AgentErrorCode::UserLlmProviderEmptyResponse
                | AgentErrorCode::UserLlmProviderGatewayError
        )
    )
}

/// Backends where sending the literal text `/compact` actually shrinks context.
/// Codex routes it to `thread/compact/start`; Claude's CLI runs a manual
/// compaction (`compact_boundary` with `trigger: manual`); aionrs executes
/// `compact` locally. Other ACP agents and Antigravity are not known to.
pub(crate) fn backend_supports_slash_compact(agent_type: AgentType, backend: Option<&str>) -> bool {
    // aionrs handles a single text block that is a recognized slash command
    // locally (AgentEngine::run_with_blocks -> handle_command), and its
    // compact command runs real summarization (auto::autocompact) and
    // persists the compacted session. The internal recovery send is the bare
    // text "/compact" with no files, so it arrives as exactly that one block.
    if agent_type == AgentType::Aionrs {
        return true;
    }
    if agent_type != AgentType::Acp {
        return false;
    }
    // Codex routes /compact to thread/compact/start; Claude's CLI runs a
    // manual compaction (compact_boundary with trigger: manual). Other ACP
    // agents and Antigravity are not known to treat it as compaction.
    matches!(
        backend.map(str::to_ascii_lowercase).as_deref(),
        Some("codex" | "claude" | "claude-code" | "claude_code")
    )
}

fn classify_session_recovery_signal(outcome: &RelayOutcome) -> Option<SessionRecoverySignal> {
    let data = outcome.attempt.terminal_error.as_ref()?;
    let haystack = format!("{}\n{}", data.message, data.detail.as_deref().unwrap_or_default()).to_ascii_lowercase();

    if haystack.contains("/responses/compact") || haystack.contains("remote compact failed") {
        return Some(SessionRecoverySignal::CompactFailed);
    }
    if haystack.contains("session/load") || haystack.contains("resume") {
        return Some(SessionRecoverySignal::ResumeFailed);
    }
    None
}

#[cfg(test)]
mod tests {
    use aionui_api_types::{AgentErrorCode, AgentErrorOwnership, AgentStreamErrorData, SessionLifetime};
    use aionui_common::{AgentKillReason, AgentType};

    use super::*;
    use crate::runtime_state::RuntimeLifecycleState;
    use crate::stream_relay::{RelayOutcome, RelayTerminal, TurnAttemptSummary};

    fn retryable_clean_error() -> RelayOutcome {
        RelayOutcome {
            terminal: RelayTerminal::Error {
                code: Some(AgentErrorCode::UnknownUpstreamError),
                retryable: Some(true),
            },
            attempt: TurnAttemptSummary::default(),
            ..RelayOutcome::default()
        }
    }

    #[test]
    fn retryable_clean_non_codex_acp_error_auto_replays_once() {
        let outcome = retryable_clean_error();

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("claude"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(
            decision,
            TurnRecoveryDecision::AutoReplayOnce {
                reason: AgentKillReason::AgentErrorRecovery,
                safe_to_auto_replay: true,
                session_recovery_signal: None,
            }
        );
    }

    #[test]
    fn codex_error_never_auto_replays_a_turn() {
        let outcome = retryable_clean_error();

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn connection_scoped_session_never_auto_replays_a_sent_prompt() {
        let outcome = retryable_clean_error();

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("deepseek-harness"),
            SessionLifetime::ConnectionScoped,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn persistent_session_can_auto_replay_even_if_backend_name_is_deepseek() {
        let outcome = retryable_clean_error();

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("deepseek-harness"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(
            decision,
            TurnRecoveryDecision::AutoReplayOnce {
                reason: AgentKillReason::AgentErrorRecovery,
                safe_to_auto_replay: true,
                session_recovery_signal: None,
            }
        );
    }

    #[test]
    fn compact_error_records_session_recovery_signal_without_fresh_session() {
        let mut outcome = retryable_clean_error();
        outcome.attempt.terminal_error = Some(AgentStreamErrorData::classified(
            "The model provider could not be reached",
            AgentErrorCode::UserLlmProviderNetworkError,
            AgentErrorOwnership::UserLlmProvider,
            Some("remote compact failed: error sending request for url (https://chatgpt.com/backend-api/codex/responses/compact)".into()),
            true,
            false,
            None,
        ));

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn provider_turn_network_error_does_not_auto_replay() {
        let mut outcome = retryable_clean_error();
        outcome.terminal = RelayTerminal::Error {
            code: Some(AgentErrorCode::UserLlmProviderNetworkError),
            retryable: Some(true),
        };
        outcome.attempt.terminal_error = Some(AgentStreamErrorData::classified(
            "The model provider could not be reached",
            AgentErrorCode::UserLlmProviderNetworkError,
            AgentErrorOwnership::UserLlmProvider,
            Some(
                "Agent internal error (code -32603): reqwest error stream: error sending request for url (https://cli-chat-proxy.grok.com/v1/responses)"
                    .into(),
            ),
            true,
            false,
            None,
        ));

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("grok"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn session_load_error_records_resume_failed_signal() {
        let mut outcome = retryable_clean_error();
        outcome.attempt.terminal_error = Some(AgentStreamErrorData::classified(
            "The Agent session could not be resumed",
            AgentErrorCode::UserAgentSessionNotFound,
            AgentErrorOwnership::UserAgent,
            Some("session/load failed while resuming previous ACP session".into()),
            true,
            false,
            None,
        ));

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn already_replayed_error_does_not_replay_again() {
        let outcome = retryable_clean_error();

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            true,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn visible_output_blocks_auto_replay() {
        let mut outcome = retryable_clean_error();
        outcome.attempt.saw_visible_output = true;

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn tool_side_effect_blocks_auto_replay() {
        let mut outcome = retryable_clean_error();
        outcome.attempt.saw_tool_or_side_effect = true;

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn non_retryable_error_does_not_auto_replay() {
        let outcome = RelayOutcome {
            terminal: RelayTerminal::Error {
                code: Some(AgentErrorCode::UserLlmProviderAuthFailed),
                retryable: Some(false),
            },
            attempt: TurnAttemptSummary::default(),
            ..RelayOutcome::default()
        };

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn model_not_found_does_not_auto_replay_even_if_retryable() {
        let outcome = RelayOutcome {
            terminal: RelayTerminal::Error {
                code: Some(AgentErrorCode::UserLlmProviderModelNotFound),
                retryable: Some(true),
            },
            attempt: TurnAttemptSummary::default(),
            ..RelayOutcome::default()
        };

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn non_active_lifecycle_does_not_auto_replay() {
        let outcome = retryable_clean_error();

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Deleting,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn non_acp_agent_does_not_auto_replay() {
        let outcome = retryable_clean_error();

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Aionrs,
            None,
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn context_too_large_requests_compact_then_replay_even_when_not_retryable() {
        let outcome = RelayOutcome {
            terminal: RelayTerminal::Error {
                code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
                retryable: Some(false),
            },
            attempt: TurnAttemptSummary::default(),
            ..RelayOutcome::default()
        };

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("codex"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(
            decision,
            TurnRecoveryDecision::CompactThenReplayOnce {
                reason: AgentKillReason::AgentErrorRecovery,
            }
        );
    }

    #[test]
    fn context_too_large_does_not_compact_twice() {
        let outcome = RelayOutcome {
            terminal: RelayTerminal::Error {
                code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
                retryable: Some(false),
            },
            attempt: TurnAttemptSummary::default(),
            ..RelayOutcome::default()
        };

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("claude"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            true,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }
    #[test]
    fn context_too_large_requests_compact_for_aionrs() {
        let outcome = RelayOutcome {
            terminal: RelayTerminal::Error {
                code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
                retryable: Some(false),
            },
            attempt: TurnAttemptSummary::default(),
            ..RelayOutcome::default()
        };

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Aionrs,
            None,
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(
            decision,
            TurnRecoveryDecision::CompactThenReplayOnce {
                reason: AgentKillReason::AgentErrorRecovery,
            }
        );
    }

    #[test]
    fn context_too_large_does_not_compact_for_unknown_acp_backend() {
        let outcome = RelayOutcome {
            terminal: RelayTerminal::Error {
                code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
                retryable: Some(false),
            },
            attempt: TurnAttemptSummary::default(),
            ..RelayOutcome::default()
        };

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("mystery-agent"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(decision, TurnRecoveryDecision::None);
    }

    #[test]
    fn context_too_large_requests_compact_for_claude() {
        let outcome = RelayOutcome {
            terminal: RelayTerminal::Error {
                code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
                retryable: Some(false),
            },
            attempt: TurnAttemptSummary::default(),
            ..RelayOutcome::default()
        };

        let decision = TurnRecoveryPolicy::decide(
            AgentType::Acp,
            Some("claude"),
            SessionLifetime::Persistent,
            &outcome,
            RuntimeLifecycleState::Active,
            false,
        );

        assert_eq!(
            decision,
            TurnRecoveryDecision::CompactThenReplayOnce {
                reason: AgentKillReason::AgentErrorRecovery,
            }
        );
    }
}
