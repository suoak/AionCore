//! Leader wake resilience: output-cap truncation (`Truncated(MaxTokens)`) empty-turn
//! handling and bounded host-side continuation for non-compactable leader backends
//! (`aionrs` / unknown ACP agents).
//!
//! Design invariants:
//! - `Truncated(MaxTokens)` is an output-token cap, never a context-window overflow.
//!   When a leader wake finishes with `MaxTokens` and produced no actionable reply or
//!   tool calls, emit a clear, honest, actionable warning on the leader timeline
//!   (and linked work-item timeline when bound) and keep the leader slot healthy.
//! - Backends with native compact support (`claude`, `codex`) keep their existing
//!   native compact path unchanged.
//! - Backends without native compact support (`aionrs`, `antigravity`, unknown ACP)
//!   recover from `ContextTooLarge` via bounded host-side continuation: cleanly roll
//!   over the backend session while preserving durable team state outside the LLM
//!   transcript (task board, member roster & statuses, bounded unread digest), then
//!   replay once with strict per-wake, cooldown, and sliding-window caps. Never loop
//!   and never fabricate context usage numbers.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use aionui_api_types::AgentErrorCode;

use crate::ports::AgentTurnOutcome;
use crate::types::{MailboxMessage, TaskStatus, TeamAgent, TeamTask, TeammateRole};

/// Default minimum interval between host-side continuation rollovers for the same leader slot.
pub const DEFAULT_CONTINUATION_COOLDOWN: Duration = Duration::from_secs(60);
/// Default maximum host-side continuation rollovers allowed per wake batch.
pub const DEFAULT_MAX_ROLLOVERS_PER_WAKE: usize = 1;
/// Default sliding window for capping repeated rollovers across consecutive wakes.
pub const DEFAULT_CONTINUATION_WINDOW: Duration = Duration::from_secs(900);
/// Default maximum host-side continuation rollovers within the sliding window.
pub const DEFAULT_MAX_ROLLOVERS_PER_WINDOW: usize = 3;

/// Maximum number of tasks included in a continuation handoff prompt.
pub const MAX_HANDOFF_TASKS: usize = 15;
/// Maximum characters per task subject/description snippet in a handoff prompt.
pub const MAX_HANDOFF_TASK_DESC_CHARS: usize = 160;
/// Maximum number of unread mailbox messages included in a continuation handoff prompt.
pub const MAX_HANDOFF_MESSAGES: usize = 6;
/// Maximum characters per unread message body in a continuation handoff prompt.
pub const MAX_HANDOFF_MESSAGE_CHARS: usize = 600;
/// Hard ceiling on total characters in a continuation handoff prompt.
pub const MAX_HANDOFF_TOTAL_CHARS: usize = 8_000;

/// Returns `true` if the backend declares native `/compact` support and should
/// continue using the native compact recovery path rather than host-side rollover.
pub fn backend_supports_native_compact(backend: &str) -> bool {
    matches!(
        backend.trim().to_ascii_lowercase().as_str(),
        "claude" | "claude-code" | "codex" | "codex-cli"
    )
}

/// Returns `true` when a leader wake turn completed with `Truncated(MaxTokens)`
/// without producing any actionable reply text or tool calls.
///
/// Explicitly returns `false` for:
/// - Non-leader slots (teammates)
/// - Failed turns / `ContextTooLarge` errors (never misclassify overflow as truncation)
/// - Turns that produced actionable text or tool calls before hitting `max_tokens`
pub fn is_leader_max_tokens_empty_turn(role: TeammateRole, outcome: &AgentTurnOutcome) -> bool {
    role == TeammateRole::Lead
        && outcome.status.is_success()
        && outcome.diagnostics.error_code != Some(AgentErrorCode::UserLlmProviderContextTooLarge)
        && outcome.diagnostics.truncated_max_tokens
        && !outcome.diagnostics.produced_actionable_output
}

/// Returns `true` when a leader turn failed with a recoverable context-window overflow
/// (`UserLlmProviderContextTooLarge`) on a backend that does NOT support native compact.
pub fn should_attempt_host_continuation(role: TeammateRole, backend: &str, outcome: &AgentTurnOutcome) -> bool {
    role == TeammateRole::Lead
        && !outcome.status.is_success()
        && outcome.diagnostics.error_code == Some(AgentErrorCode::UserLlmProviderContextTooLarge)
        && !backend_supports_native_compact(backend)
}

/// Clear, honest, actionable warning surfaced when a leader wake hits `max_tokens`
/// without producing an actionable reply or tool call.
pub fn build_max_tokens_empty_turn_notice(leader_name: &str) -> String {
    format!(
        "[Leader Truncation Warning] {leader_name} reached the output token limit (max_tokens) before producing an actionable reply or tool call. This is an output-length cap rather than a context-window overflow; the leader slot remains healthy and ready. Next step: break the request into smaller steps, ask {leader_name} to delegate or summarize concisely, or send a follow-up message."
    )
}

/// Honest notice surfaced when host-side continuation succeeds on a fresh session.
pub fn build_continuation_success_notice(
    leader_name: &str,
    backend: &str,
    active_task_count: usize,
    member_count: usize,
) -> String {
    format!(
        "[Host-Side Continuation] {leader_name} ({backend}) hit a context limit on a non-compactable backend and rolled over to a fresh session. Durable team state was preserved outside the transcript ({active_task_count} active task(s), {member_count} team member(s)) and handed off cleanly."
    )
}

/// Honest notice surfaced when host-side continuation could not recover and failed closed.
pub fn build_continuation_failure_notice(leader_name: &str, backend: &str, reason: &str) -> String {
    format!(
        "[Host-Side Continuation Failed] {leader_name} ({backend}) hit a context limit and could not recover automatically ({reason}). Host-side continuation failed closed to prevent a retry loop. Review the task board and send a shorter follow-up or reset the session."
    )
}

/// Honest notice surfaced when the leader context was proactively compacted
/// before a wake because its persisted occupancy crossed the threshold.
pub fn build_proactive_compact_notice(leader_name: &str, backend: &str, percent: u64) -> String {
    format!(
        "[Leader Context Compacted] {leader_name} ({backend}) proactively compacted context before wake (~{percent}% usage) to prevent overflow."
    )
}

/// Honest notice surfaced when a leader wake hit a context limit, the backend
/// compacted the conversation, and the original wake turn was replayed.
pub fn build_overflow_compact_replay_notice(leader_name: &str, backend: &str) -> String {
    format!(
        "[Leader Context Compacted] {leader_name} ({backend}) hit a context limit, compacted the conversation, and replayed the wake turn."
    )
}

/// Honest notice surfaced when a bounded leader wake deferred excess mailbox
/// messages to the next wake.
pub fn build_mailbox_deferred_notice(leader_name: &str, delivered_count: usize, deferred_count: usize) -> String {
    format!(
        "[Leader Mailbox Deferred] {leader_name} received {delivered_count} message(s) this turn and deferred {deferred_count} older/excess message(s) to the next wake."
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaderContinuationConfig {
    pub cooldown: Duration,
    pub max_rollovers_per_wake: usize,
    pub window: Duration,
    pub max_rollovers_per_window: usize,
}

impl Default for LeaderContinuationConfig {
    fn default() -> Self {
        Self {
            cooldown: DEFAULT_CONTINUATION_COOLDOWN,
            max_rollovers_per_wake: DEFAULT_MAX_ROLLOVERS_PER_WAKE,
            window: DEFAULT_CONTINUATION_WINDOW,
            max_rollovers_per_window: DEFAULT_MAX_ROLLOVERS_PER_WINDOW,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationDenyReason {
    PerWakeCapReached,
    CoolingDown,
    WindowCapReached,
}

impl ContinuationDenyReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerWakeCapReached => "per-wake rollover cap reached",
            Self::CoolingDown => "continuation cooldown active",
            Self::WindowCapReached => "sliding-window rollover cap reached",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationDecision {
    Rollover,
    Deny(ContinuationDenyReason),
}

/// Per-session safety gate enforcing per-wake, cooldown, and sliding-window caps
/// on host-side leader continuation rollovers.
#[derive(Debug)]
pub struct LeaderContinuationGate {
    config: LeaderContinuationConfig,
    history: HashMap<String, VecDeque<Instant>>,
}

impl Default for LeaderContinuationGate {
    fn default() -> Self {
        Self::new(LeaderContinuationConfig::default())
    }
}

impl LeaderContinuationGate {
    pub fn new(config: LeaderContinuationConfig) -> Self {
        Self {
            config,
            history: HashMap::new(),
        }
    }

    pub fn evaluate(&mut self, slot_id: &str, wake_attempt: usize, now: Instant) -> ContinuationDecision {
        if wake_attempt >= self.config.max_rollovers_per_wake {
            return ContinuationDecision::Deny(ContinuationDenyReason::PerWakeCapReached);
        }

        let entries = self.history.entry(slot_id.to_owned()).or_default();
        while let Some(&oldest) = entries.front() {
            if now.saturating_duration_since(oldest) >= self.config.window {
                entries.pop_front();
            } else {
                break;
            }
        }

        if let Some(&last) = entries.back()
            && now.saturating_duration_since(last) < self.config.cooldown
        {
            return ContinuationDecision::Deny(ContinuationDenyReason::CoolingDown);
        }

        if entries.len() >= self.config.max_rollovers_per_window {
            return ContinuationDecision::Deny(ContinuationDenyReason::WindowCapReached);
        }

        entries.push_back(now);
        ContinuationDecision::Rollover
    }
}

/// Build a concise, strictly bounded continuation handoff prompt for a fresh
/// leader session after host-side rollover.
///
/// Includes only durable state held outside the LLM transcript:
/// 1. Member roster & current statuses
/// 2. Active tasks on the task board (prioritizing in-progress and pending)
/// 3. Bounded digest of the current wake's unread mailbox messages
///
/// Never fabricates context usage percentages or token counts.
pub fn build_continuation_handoff_prompt(
    leader_name: &str,
    backend: &str,
    agents: &[TeamAgent],
    tasks: &[TeamTask],
    unread: &[MailboxMessage],
) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "[Host-Side Continuation Handoff]\n\
Your previous {backend} session for team leader \"{leader_name}\" exceeded the model context window and was rolled over to a fresh session.\n\
Durable team state has been preserved outside the LLM transcript below. Continue coordinating from this state without repeating already-completed work.\n\n"
    ));

    // 1. Member roster & statuses
    out.push_str("## Team Roster & Statuses\n");
    if agents.is_empty() {
        out.push_str("- (no members registered)\n");
    } else {
        for agent in agents {
            let status = agent
                .status
                .map(|s| s.to_string())
                .unwrap_or_else(|| "unknown".to_owned());
            out.push_str(&format!(
                "- {} (slot={}, role={}, backend={}, status={})\n",
                truncate_chars(&agent.name, 60),
                agent.slot_id,
                agent.role,
                agent.backend,
                status,
            ));
        }
    }
    out.push('\n');

    // 2. Task board snapshot (prioritize InProgress -> Pending -> Completed; skip Deleted)
    let mut active_tasks: Vec<&TeamTask> = tasks.iter().filter(|t| t.status != TaskStatus::Deleted).collect();
    active_tasks.sort_by_key(|t| match t.status {
        TaskStatus::InProgress => 0,
        TaskStatus::Pending => 1,
        TaskStatus::Completed => 2,
        TaskStatus::Deleted => 3,
    });
    let total_tasks = active_tasks.len();
    out.push_str(&format!("## Task Board ({total_tasks} total)\n"));
    if active_tasks.is_empty() {
        out.push_str("- (no tasks on board)\n");
    } else {
        for task in active_tasks.iter().take(MAX_HANDOFF_TASKS) {
            let owner = task.owner.as_deref().unwrap_or("unassigned");
            let subject = truncate_chars(&task.subject, 100);
            let desc = task
                .description
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| format!(" — {}", truncate_chars(s, MAX_HANDOFF_TASK_DESC_CHARS)))
                .unwrap_or_default();
            out.push_str(&format!(
                "- [{}] #{} (owner={}): {}{}\n",
                task.status, task.id, owner, subject, desc
            ));
        }
        if total_tasks > MAX_HANDOFF_TASKS {
            out.push_str(&format!(
                "- ... and {} more task(s); use team_task_list for full details.\n",
                total_tasks - MAX_HANDOFF_TASKS
            ));
        }
    }
    out.push('\n');

    // 3. Bounded unread mailbox digest for the current wake
    let total_unread = unread.len();
    out.push_str(&format!("## Current Wake Digest ({total_unread} unread message(s))\n"));
    if unread.is_empty() {
        out.push_str("- (no unread messages in this wake)\n");
    } else {
        for msg in unread.iter().take(MAX_HANDOFF_MESSAGES) {
            let body = msg
                .summary
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(msg.content.trim());
            let bounded_body = truncate_chars(body, MAX_HANDOFF_MESSAGE_CHARS);
            out.push_str(&format!(
                "- from={} type={}: {}\n",
                msg.from_agent_id, msg.msg_type, bounded_body
            ));
        }
        if total_unread > MAX_HANDOFF_MESSAGES {
            out.push_str(&format!(
                "- ... and {} more message(s) omitted for brevity; use team_read_messages if needed.\n",
                total_unread - MAX_HANDOFF_MESSAGES
            ));
        }
    }

    out.push_str("\nPlease act on the current wake using the preserved state above.");

    truncate_chars(&out, MAX_HANDOFF_TOTAL_CHARS)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed: String = collected.chars().take(max_chars.saturating_sub(3)).collect();
        format!("{trimmed}...")
    } else {
        collected
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::{AgentTurnDiagnostics, AgentTurnStatus};
    use crate::types::{MailboxMessageType, TeammateStatus};

    fn sample_outcome(status: AgentTurnStatus, diagnostics: AgentTurnDiagnostics) -> AgentTurnOutcome {
        AgentTurnOutcome {
            conversation_id: "conv-lead".to_owned(),
            turn_id: "turn-1".to_owned(),
            status,
            runtime: None,
            diagnostics,
        }
    }

    #[test]
    fn backend_compactability_distinguishes_native_and_non_compactable_backends() {
        assert!(backend_supports_native_compact("claude"));
        assert!(backend_supports_native_compact("Claude-Code"));
        assert!(backend_supports_native_compact("codex"));
        assert!(backend_supports_native_compact("codex-cli"));

        assert!(!backend_supports_native_compact("aionrs"));
        assert!(!backend_supports_native_compact("antigravity"));
        assert!(!backend_supports_native_compact("gemini"));
        assert!(!backend_supports_native_compact("custom-acp"));
        assert!(!backend_supports_native_compact(""));
    }

    #[test]
    fn max_tokens_empty_turn_detection_requires_lead_success_truncation_and_no_actionable_output() {
        let empty_truncated = sample_outcome(
            AgentTurnStatus::Completed,
            AgentTurnDiagnostics {
                truncated_max_tokens: true,
                produced_actionable_output: false,
                ..Default::default()
            },
        );
        assert!(is_leader_max_tokens_empty_turn(TeammateRole::Lead, &empty_truncated));
        assert!(!is_leader_max_tokens_empty_turn(
            TeammateRole::Teammate,
            &empty_truncated
        ));

        // Actionable output produced before hitting max_tokens -> NOT an empty turn.
        let actionable_truncated = sample_outcome(
            AgentTurnStatus::Completed,
            AgentTurnDiagnostics {
                truncated_max_tokens: true,
                produced_actionable_output: true,
                ..Default::default()
            },
        );
        assert!(!is_leader_max_tokens_empty_turn(
            TeammateRole::Lead,
            &actionable_truncated
        ));

        // ContextTooLarge error is NEVER misclassified as MaxTokens empty turn.
        let overflow = sample_outcome(
            AgentTurnStatus::Failed,
            AgentTurnDiagnostics {
                error_code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
                truncated_max_tokens: true,
                produced_actionable_output: false,
                ..Default::default()
            },
        );
        assert!(!is_leader_max_tokens_empty_turn(TeammateRole::Lead, &overflow));
    }

    #[test]
    fn host_continuation_triggers_only_for_non_compactable_lead_context_overflow() {
        let overflow = sample_outcome(
            AgentTurnStatus::Failed,
            AgentTurnDiagnostics {
                error_code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
                ..Default::default()
            },
        );
        assert!(should_attempt_host_continuation(
            TeammateRole::Lead,
            "aionrs",
            &overflow
        ));
        assert!(should_attempt_host_continuation(
            TeammateRole::Lead,
            "unknown-acp",
            &overflow
        ));
        assert!(!should_attempt_host_continuation(
            TeammateRole::Lead,
            "claude",
            &overflow
        ));
        assert!(!should_attempt_host_continuation(
            TeammateRole::Lead,
            "codex",
            &overflow
        ));
        assert!(!should_attempt_host_continuation(
            TeammateRole::Teammate,
            "aionrs",
            &overflow
        ));

        // MaxTokens empty turn never triggers host continuation.
        let truncated = sample_outcome(
            AgentTurnStatus::Completed,
            AgentTurnDiagnostics {
                truncated_max_tokens: true,
                produced_actionable_output: false,
                ..Default::default()
            },
        );
        assert!(!should_attempt_host_continuation(
            TeammateRole::Lead,
            "aionrs",
            &truncated
        ));
    }

    #[test]
    fn continuation_gate_enforces_per_wake_cooldown_and_sliding_window_caps() {
        let mut gate = LeaderContinuationGate::new(LeaderContinuationConfig {
            cooldown: Duration::from_secs(60),
            max_rollovers_per_wake: 1,
            window: Duration::from_secs(300),
            max_rollovers_per_window: 2,
        });
        let t0 = Instant::now();

        // First attempt on wake 1 succeeds.
        assert_eq!(gate.evaluate("lead-1", 0, t0), ContinuationDecision::Rollover);
        // Second attempt on the SAME wake is rejected by per-wake cap.
        assert_eq!(
            gate.evaluate("lead-1", 1, t0 + Duration::from_secs(1)),
            ContinuationDecision::Deny(ContinuationDenyReason::PerWakeCapReached)
        );
        // Immediate next wake within cooldown is rejected.
        assert_eq!(
            gate.evaluate("lead-1", 0, t0 + Duration::from_secs(30)),
            ContinuationDecision::Deny(ContinuationDenyReason::CoolingDown)
        );
        // After cooldown elapses, second rollover succeeds.
        assert_eq!(
            gate.evaluate("lead-1", 0, t0 + Duration::from_secs(65)),
            ContinuationDecision::Rollover
        );
        // Third rollover within sliding window is rejected even after cooldown.
        assert_eq!(
            gate.evaluate("lead-1", 0, t0 + Duration::from_secs(130)),
            ContinuationDecision::Deny(ContinuationDenyReason::WindowCapReached)
        );
        // Once the first rollover falls outside the sliding window, rollover is allowed again.
        assert_eq!(
            gate.evaluate("lead-1", 0, t0 + Duration::from_secs(305)),
            ContinuationDecision::Rollover
        );
    }

    #[test]
    fn continuation_handoff_prompt_preserves_durable_state_and_enforces_bounds() {
        let agents = vec![
            TeamAgent {
                slot_id: "slot-lead".to_owned(),
                name: "Leader".to_owned(),
                role: TeammateRole::Lead,
                conversation_id: "conv-lead".to_owned(),
                backend: "aionrs".to_owned(),
                model: "gpt-5".to_owned(),
                assistant_id: None,
                status: Some(TeammateStatus::Working),
                conversation_type: None,
                cli_path: None,
            },
            TeamAgent {
                slot_id: "slot-w1".to_owned(),
                name: "Worker One".to_owned(),
                role: TeammateRole::Teammate,
                conversation_id: "conv-w1".to_owned(),
                backend: "claude".to_owned(),
                model: "sonnet".to_owned(),
                assistant_id: None,
                status: Some(TeammateStatus::Idle),
                conversation_type: None,
                cli_path: None,
            },
        ];

        let tasks: Vec<TeamTask> = (0..20)
            .map(|i| TeamTask {
                id: format!("task-{i}"),
                team_id: "team-1".to_owned(),
                subject: format!("Task subject {i}"),
                description: Some("x".repeat(300)),
                status: if i % 3 == 0 {
                    TaskStatus::InProgress
                } else {
                    TaskStatus::Pending
                },
                owner: Some("slot-w1".to_owned()),
                blocked_by: Vec::new(),
                blocks: Vec::new(),
                metadata: None,
                created_at: 0,
                updated_at: 0,
            })
            .collect();

        let unread: Vec<MailboxMessage> = (0..10)
            .map(|i| MailboxMessage {
                id: format!("msg-{i}"),
                team_id: "team-1".to_owned(),
                to_agent_id: "slot-lead".to_owned(),
                from_agent_id: "slot-w1".to_owned(),
                msg_type: MailboxMessageType::Message,
                content: "m".repeat(1200),
                summary: None,
                files: None,
                read: false,
                created_at: 0,
            })
            .collect();

        let prompt = build_continuation_handoff_prompt("Leader", "aionrs", &agents, &tasks, &unread);
        assert!(prompt.contains("[Host-Side Continuation Handoff]"));
        assert!(prompt.contains("Worker One"));
        assert!(prompt.contains("Task Board (20 total)"));
        assert!(prompt.contains("and 5 more task(s)"));
        assert!(prompt.contains("Current Wake Digest (10 unread message(s))"));
        assert!(prompt.contains("and 4 more message(s) omitted"));
        assert!(prompt.chars().count() <= MAX_HANDOFF_TOTAL_CHARS);
        // Never fabricates token/usage percentages.
        assert!(!prompt.contains('%'));
    }
}
