//! End-to-end integration tests for team leader resilience:
//! - Item #2: `Truncated(MaxTokens)` empty-turn handling for leader wakes
//! - Item #3: Bounded host-side continuation for non-compactable leaders (`aionrs` / unknown ACP)

mod common;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use aionui_ai_agent::AgentError;
use aionui_ai_agent::agent_task::AgentInstance;
use aionui_ai_agent::types::BuildTaskOptions;
use aionui_api_types::{AgentErrorCode, WebSocketMessage};
use aionui_common::{AgentKillReason, TimestampMs};
use aionui_db::ITeamRepository;
use aionui_db::models::MessageRow;
use aionui_realtime::EventBroadcaster;
use aionui_team::event_loop::AgentLoopContext;
use aionui_team::events::TEAM_CHILD_TURN_COMPLETED_EVENT;
use aionui_team::ports::{
    AgentTurnCancellationPort, AgentTurnDiagnostics, AgentTurnExecutionError, AgentTurnExecutionPort, AgentTurnOutcome,
    AgentTurnRequest, AgentTurnStarted, AgentTurnStatus,
};
use aionui_team::service::TeamSessionService;
use aionui_team::{TeamAgent, TeamError, TeamProjectionMessageStore, TeamSession, TeammateRole, TeammateStatus};
use async_trait::async_trait;
use common::MockTeamRepo;
use serde_json::Value;

#[derive(Default)]
struct RecordingBroadcaster {
    events: Mutex<Vec<WebSocketMessage<Value>>>,
}
impl RecordingBroadcaster {
    fn child_turn_completed_statuses(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.name == TEAM_CHILD_TURN_COMPLETED_EVENT)
            .filter_map(|m| m.data.get("status").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }
}
impl EventBroadcaster for RecordingBroadcaster {
    fn broadcast(&self, msg: WebSocketMessage<Value>) {
        self.events.lock().unwrap().push(msg);
    }
}

struct NoopTaskManager;

#[async_trait]
impl aionui_ai_agent::IWorkerTaskManager for NoopTaskManager {
    fn get_task(&self, _conversation_id: &str) -> Option<AgentInstance> {
        None
    }
    async fn get_or_build_task(
        &self,
        _conversation_id: &str,
        _options: BuildTaskOptions,
    ) -> Result<AgentInstance, AgentError> {
        Err(AgentError::internal("not used in scripted turn port test"))
    }
    fn kill(&self, _conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
        Ok(())
    }
    fn kill_and_wait(
        &self,
        _conversation_id: &str,
        _reason: Option<AgentKillReason>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(std::future::ready(()))
    }
    async fn clear(&self) {}
    fn active_count(&self) -> usize {
        0
    }
    fn collect_idle(&self, _cutoff: TimestampMs) -> Vec<String> {
        Vec::new()
    }
}

struct NoopCancellationPort;

#[async_trait]
impl AgentTurnCancellationPort for NoopCancellationPort {
    async fn cancel_agent_turn(
        &self,
        _user_id: &str,
        _conversation_id: &str,
        _turn_id: &str,
    ) -> Result<(), AgentTurnExecutionError> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingProjectionStore {
    counter: AtomicUsize,
    rows: Mutex<Vec<MessageRow>>,
}

impl RecordingProjectionStore {
    fn projected_contents(&self) -> Vec<String> {
        self.rows.lock().unwrap().iter().map(|r| r.content.clone()).collect()
    }
}

#[async_trait]
impl TeamProjectionMessageStore for RecordingProjectionStore {
    fn mint_message_id(&self) -> String {
        let n = self.counter.fetch_add(1, Ordering::SeqCst);
        format!("proj-msg-{n}")
    }

    async fn find_projected_message(
        &self,
        conversation_id: &str,
        msg_id: &str,
        msg_type: &str,
    ) -> Result<Option<MessageRow>, TeamError> {
        let rows = self.rows.lock().unwrap();
        Ok(rows
            .iter()
            .find(|r| {
                r.conversation_id == conversation_id && r.msg_id.as_deref() == Some(msg_id) && r.r#type == msg_type
            })
            .cloned())
    }

    async fn insert_projected_message(&self, row: &MessageRow) -> Result<(), TeamError> {
        self.rows.lock().unwrap().push(row.clone());
        Ok(())
    }
}

#[derive(Clone)]
struct ScriptedStep {
    status: AgentTurnStatus,
    diagnostics: AgentTurnDiagnostics,
}

struct ScriptedTurnPort {
    steps: Mutex<VecDeque<ScriptedStep>>,
    fallback: ScriptedStep,
    requests: Mutex<Vec<AgentTurnRequest>>,
    reset_calls: Mutex<Vec<String>>,
    reset_returns: bool,
}

impl ScriptedTurnPort {
    fn new(steps: Vec<ScriptedStep>) -> Self {
        Self::with_fallback(
            steps,
            ScriptedStep {
                status: AgentTurnStatus::Completed,
                diagnostics: AgentTurnDiagnostics::default(),
            },
        )
    }

    fn with_fallback(steps: Vec<ScriptedStep>, fallback: ScriptedStep) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            fallback,
            requests: Mutex::new(Vec::new()),
            reset_calls: Mutex::new(Vec::new()),
            reset_returns: true,
        }
    }

    fn requests(&self) -> Vec<AgentTurnRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn reset_calls(&self) -> Vec<String> {
        self.reset_calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl AgentTurnExecutionPort for ScriptedTurnPort {
    async fn run_agent_turn(&self, request: AgentTurnRequest) -> Result<AgentTurnOutcome, AgentTurnExecutionError> {
        let turn_idx = {
            let mut reqs = self.requests.lock().unwrap();
            reqs.push(request.clone());
            reqs.len()
        };
        let turn_id = format!("turn-scripted-{turn_idx}");
        if let Some(on_started) = request.on_started.as_ref() {
            on_started(AgentTurnStarted {
                team_run_id: request.team_run_id.clone(),
                slot_id: request.slot_id.clone(),
                role: request.role.clone(),
                conversation_id: request.conversation_id.clone(),
                turn_id: turn_id.clone(),
            })
            .await;
        }
        let step = self
            .steps
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.fallback.clone());
        Ok(AgentTurnOutcome {
            conversation_id: request.conversation_id,
            turn_id,
            status: step.status,
            runtime: None,
            diagnostics: step.diagnostics,
        })
    }

    async fn reset_session_context(
        &self,
        _user_id: &str,
        conversation_id: &str,
    ) -> Result<bool, AgentTurnExecutionError> {
        self.reset_calls.lock().unwrap().push(conversation_id.to_owned());
        Ok(self.reset_returns)
    }
}

async fn build_session(
    lead_backend: &str,
    turn_port: Arc<ScriptedTurnPort>,
) -> (
    Arc<TeamSession>,
    Arc<RecordingProjectionStore>,
    Arc<RecordingBroadcaster>,
) {
    let repo = Arc::new(MockTeamRepo::new());
    let repo_dyn: Arc<dyn ITeamRepository> = repo;
    let recording_broadcaster = Arc::new(RecordingBroadcaster::default());
    let broadcaster: Arc<dyn EventBroadcaster> = recording_broadcaster.clone();
    let task_manager: Arc<dyn aionui_ai_agent::IWorkerTaskManager> = Arc::new(NoopTaskManager);
    let cancellation_port: Arc<dyn AgentTurnCancellationPort> = Arc::new(NoopCancellationPort);
    let projection_store = Arc::new(RecordingProjectionStore::default());

    let agents = vec![
        TeamAgent {
            slot_id: "lead-1".into(),
            name: "LeadAgent".into(),
            role: TeammateRole::Lead,
            conversation_id: "conv-lead".into(),
            backend: lead_backend.into(),
            model: "test-model".into(),
            assistant_id: None,
            status: Some(TeammateStatus::Idle),
            conversation_type: None,
            cli_path: None,
        },
        TeamAgent {
            slot_id: "worker-1".into(),
            name: "WorkerOne".into(),
            role: TeammateRole::Teammate,
            conversation_id: "conv-worker".into(),
            backend: "claude".into(),
            model: "sonnet".into(),
            assistant_id: None,
            status: Some(TeammateStatus::Idle),
            conversation_type: None,
            cli_path: None,
        },
    ];

    let team = aionui_team::types::Team {
        id: "team-resilience".into(),
        name: "Resilience Team".into(),
        workspace: "/tmp/team-resilience".into(),
        agents,
        lead_agent_id: Some("lead-1".into()),
        created_at: 1000,
        updated_at: 1000,
    };

    let session = TeamSession::start(
        team,
        repo_dyn,
        broadcaster,
        Arc::new(PathBuf::from("/bin/true")),
        task_manager,
        turn_port,
        cancellation_port,
        projection_store.clone(),
        "user-1".into(),
        Weak::<TeamSessionService>::new(),
    )
    .await
    .expect("TeamSession::start failed");

    let session = Arc::new(session);
    for agent in session.scheduler().list_agents().await {
        let ctx = AgentLoopContext {
            team_id: session.team_id().to_owned(),
            slot_id: agent.slot_id.clone(),
            user_id: session.user_id().to_owned(),
            session: session.clone(),
            scheduler: session.scheduler().clone(),
            mailbox: session.mailbox().clone(),
            turn_port: session.turn_port().clone(),
            registry: session.event_loops().clone(),
        };
        session
            .event_loops()
            .spawn(&agent.slot_id, ctx)
            .expect("spawn event loop");
    }

    (session, projection_store, recording_broadcaster)
}

async fn wait_for_turn_count(turn_port: &ScriptedTurnPort, expected: usize) {
    for _ in 0..100 {
        if turn_port.requests().len() >= expected {
            // Give the event loop a brief moment to finish post-turn settlement.
            tokio::time::sleep(Duration::from_millis(40)).await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "timed out waiting for {expected} turns; observed {}",
        turn_port.requests().len()
    );
}

#[tokio::test]
async fn leader_max_tokens_empty_turn_emits_actionable_warning_without_overflow_and_keeps_slot_healthy() {
    let turn_port = Arc::new(ScriptedTurnPort::new(vec![ScriptedStep {
        status: AgentTurnStatus::Completed,
        diagnostics: AgentTurnDiagnostics {
            truncated_max_tokens: true,
            produced_actionable_output: false,
            ..Default::default()
        },
    }]));
    let (session, projection_store, _broadcaster) = build_session("aionrs", turn_port.clone()).await;

    session
        .send_message("Coordinate the architecture review", None)
        .await
        .expect("send_message");
    wait_for_turn_count(&turn_port, 1).await;

    // Must NOT misclassify as context overflow (zero resets, zero replays).
    assert!(turn_port.reset_calls().is_empty());
    assert_eq!(turn_port.requests().len(), 1);

    // Must surface a clear, honest, actionable warning on the leader timeline.
    let notices = projection_store.projected_contents();
    assert!(
        notices
            .iter()
            .any(|c| c.contains("[Leader Truncation Warning]") && c.contains("max_tokens")),
        "expected MaxTokens truncation warning in projected notices, got: {notices:?}"
    );

    // Leader slot must remain healthy (Idle, NOT Error).
    let lead = session.scheduler().get_agent("lead-1").await.unwrap();
    assert_eq!(lead.status, Some(TeammateStatus::Idle));

    session.event_loops().shutdown();
}

#[tokio::test]
async fn leader_max_tokens_with_actionable_output_behaves_normally_without_spurious_warning() {
    let turn_port = Arc::new(ScriptedTurnPort::new(vec![ScriptedStep {
        status: AgentTurnStatus::Completed,
        diagnostics: AgentTurnDiagnostics {
            truncated_max_tokens: true,
            produced_actionable_output: true,
            ..Default::default()
        },
    }]));
    let (session, projection_store, _broadcaster) = build_session("claude", turn_port.clone()).await;

    session.send_message("Summarize current progress", None).await.unwrap();
    wait_for_turn_count(&turn_port, 1).await;

    assert!(turn_port.reset_calls().is_empty());
    let notices = projection_store.projected_contents();
    assert!(
        !notices.iter().any(|c| c.contains("[Leader Truncation Warning]")),
        "actionable MaxTokens turn must not emit empty-turn warning: {notices:?}"
    );

    let lead = session.scheduler().get_agent("lead-1").await.unwrap();
    assert_eq!(lead.status, Some(TeammateStatus::Idle));

    session.event_loops().shutdown();
}

#[tokio::test]
async fn non_compactable_aionrs_leader_context_overflow_rolls_over_with_durable_state_and_recovers() {
    let turn_port = Arc::new(ScriptedTurnPort::new(vec![
        // Attempt 1: hits context overflow on aionrs
        ScriptedStep {
            status: AgentTurnStatus::Failed,
            diagnostics: AgentTurnDiagnostics {
                error_code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
                error_message: Some("prompt exceeded context window".into()),
                ..Default::default()
            },
        },
        // Attempt 2: fresh continuation succeeds cleanly
        ScriptedStep {
            status: AgentTurnStatus::Completed,
            diagnostics: AgentTurnDiagnostics {
                produced_actionable_output: true,
                ..Default::default()
            },
        },
    ]));
    let (session, projection_store, broadcaster) = build_session("aionrs", turn_port.clone()).await;

    // Seed durable task-board state outside the LLM transcript.
    let task = session
        .task_board()
        .create_task(
            session.team_id(),
            "Implement resilience tests",
            Some("Cover MaxTokens and continuation"),
            Some("worker-1"),
            &[],
        )
        .await
        .unwrap();
    assert!(!task.id.is_empty());

    session
        .send_message("Check worker-1 status and advance the task board", None)
        .await
        .unwrap();
    wait_for_turn_count(&turn_port, 2).await;

    // Session rollover happened once on the leader conversation.
    assert_eq!(turn_port.reset_calls(), vec!["conv-lead".to_owned()]);

    // Replay prompt contains bounded durable state: roster, task board, and wake digest.
    let requests = turn_port.requests();
    assert_eq!(requests.len(), 2);
    let handoff = &requests[1].content;
    assert!(handoff.contains("[Host-Side Continuation Handoff]"));
    assert!(handoff.contains("WorkerOne"));
    assert!(handoff.contains("Implement resilience tests"));
    assert!(handoff.contains("Check worker-1 status and advance the task board"));

    // Continuation success notice projected to leader timeline, and leader slot is healthy (Idle).
    let notices = projection_store.projected_contents();
    assert!(
        notices.iter().any(|c| c.contains("[Host-Side Continuation]")),
        "expected continuation notice, got: {notices:?}"
    );
    let lead = session.scheduler().get_agent("lead-1").await.unwrap();
    assert_eq!(lead.status, Some(TeammateStatus::Idle));
    assert!(
        broadcaster
            .child_turn_completed_statuses()
            .iter()
            .any(|s| s == "completed")
    );

    session.event_loops().shutdown();
}

#[tokio::test]
async fn unknown_acp_leader_context_overflow_recovers_and_respects_cooldown_cap() {
    let overflow_step = ScriptedStep {
        status: AgentTurnStatus::Failed,
        diagnostics: AgentTurnDiagnostics {
            error_code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
            ..Default::default()
        },
    };
    let turn_port = Arc::new(ScriptedTurnPort::with_fallback(
        vec![
            // Wake 1, attempt 1: overflow
            overflow_step.clone(),
            // Wake 1, attempt 2 (continuation): succeeds
            ScriptedStep {
                status: AgentTurnStatus::Completed,
                diagnostics: AgentTurnDiagnostics {
                    produced_actionable_output: true,
                    ..Default::default()
                },
            },
        ],
        // Wake 2 (and any coordinator delivery retries) keep returning overflow
        overflow_step,
    ));
    let (session, projection_store, broadcaster) = build_session("unknown-acp", turn_port.clone()).await;

    // Wake 1 recovers via host-side continuation.
    session.send_message("Wake 1", None).await.unwrap();
    wait_for_turn_count(&turn_port, 2).await;
    assert_eq!(turn_port.reset_calls().len(), 1);
    assert_eq!(
        session.scheduler().get_agent("lead-1").await.unwrap().status,
        Some(TeammateStatus::Idle)
    );

    // Wake 2 hits overflow immediately within cooldown -> must NOT loop; must fail closed.
    session.send_message("Wake 2", None).await.unwrap();
    wait_for_turn_count(&turn_port, 3).await;
    assert_eq!(
        turn_port.reset_calls().len(),
        1,
        "cooldown must prevent second rollover"
    );

    let notices = projection_store.projected_contents();
    assert!(
        notices
            .iter()
            .any(|c| c.contains("[Host-Side Continuation Failed]") && c.contains("cooldown")),
        "expected cooldown denial notice, got: {notices:?}"
    );
    assert!(
        broadcaster
            .child_turn_completed_statuses()
            .iter()
            .any(|s| s == "failed"),
        "cooldown-denied wake must fail closed"
    );

    session.event_loops().shutdown();
}

#[tokio::test]
async fn non_compactable_leader_fails_closed_when_fresh_continuation_also_fails() {
    let persistent_overflow = ScriptedStep {
        status: AgentTurnStatus::Failed,
        diagnostics: AgentTurnDiagnostics {
            error_code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
            error_message: Some("still too large".into()),
            ..Default::default()
        },
    };
    let turn_port = Arc::new(ScriptedTurnPort::with_fallback(
        vec![persistent_overflow.clone(), persistent_overflow.clone()],
        persistent_overflow,
    ));
    let (session, projection_store, broadcaster) = build_session("aionrs", turn_port.clone()).await;

    session.send_message("Huge wake", None).await.unwrap();
    wait_for_turn_count(&turn_port, 2).await;

    // Even if WorkCoordinator retries delivery, per-wake + cooldown caps ensure
    // host-side rollover happens at most once (never infinite-loops).
    assert_eq!(turn_port.reset_calls().len(), 1);

    let notices = projection_store.projected_contents();
    assert!(
        notices
            .iter()
            .any(|c| c.contains("[Host-Side Continuation Failed]") && c.contains("still too large")),
        "expected continuation failure notice, got: {notices:?}"
    );
    assert!(
        broadcaster
            .child_turn_completed_statuses()
            .iter()
            .any(|s| s == "failed"),
        "double-failure continuation must fail closed"
    );

    session.event_loops().shutdown();
}

#[tokio::test]
async fn compactable_claude_and_codex_leaders_do_not_trigger_host_side_rollover() {
    for backend in ["claude", "codex"] {
        let overflow = ScriptedStep {
            status: AgentTurnStatus::Failed,
            diagnostics: AgentTurnDiagnostics {
                error_code: Some(AgentErrorCode::UserLlmProviderContextTooLarge),
                ..Default::default()
            },
        };
        let turn_port = Arc::new(ScriptedTurnPort::with_fallback(vec![overflow.clone()], overflow));
        let (session, _projection_store, _broadcaster) = build_session(backend, turn_port.clone()).await;

        session.send_message("Trigger overflow", None).await.unwrap();
        wait_for_turn_count(&turn_port, 1).await;

        assert!(
            turn_port.reset_calls().is_empty(),
            "compactable backend {backend} must not trigger host-side rollover"
        );
        assert!(!turn_port.requests().is_empty());

        session.event_loops().shutdown();
    }
}

fn unwrap_projected(content: &str) -> String {
    serde_json::from_str::<Value>(content)
        .ok()
        .and_then(|v| v.get("content").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| content.to_owned())
}

#[tokio::test]
async fn leader_overflow_compact_then_replay_emits_exact_context_compacted_notice() {
    let turn_port = Arc::new(ScriptedTurnPort::new(vec![ScriptedStep {
        status: AgentTurnStatus::Completed,
        diagnostics: AgentTurnDiagnostics {
            compacted_and_replayed: true,
            produced_actionable_output: true,
            ..Default::default()
        },
    }]));
    let (session, projection_store, _broadcaster) = build_session("claude", turn_port.clone()).await;

    session.send_message("Coordinate the release", None).await.unwrap();
    wait_for_turn_count(&turn_port, 1).await;

    let notices: Vec<String> = projection_store
        .projected_contents()
        .iter()
        .map(|c| unwrap_projected(c))
        .filter(|c| c.contains("[Leader Context Compacted]"))
        .collect();
    assert_eq!(
        notices,
        vec![
            "[Leader Context Compacted] LeadAgent (claude) hit a context limit, compacted the conversation, and replayed the wake turn."
                .to_owned()
        ]
    );
    assert!(turn_port.reset_calls().is_empty());
    let lead = session.scheduler().get_agent("lead-1").await.unwrap();
    assert_eq!(lead.status, Some(TeammateStatus::Idle));
    session.event_loops().shutdown();
}

#[tokio::test]
async fn leader_turn_without_compact_then_replay_emits_no_context_compacted_notice() {
    let turn_port = Arc::new(ScriptedTurnPort::new(vec![ScriptedStep {
        status: AgentTurnStatus::Completed,
        diagnostics: AgentTurnDiagnostics {
            produced_actionable_output: true,
            ..Default::default()
        },
    }]));
    let (session, projection_store, _broadcaster) = build_session("codex", turn_port.clone()).await;

    session.send_message("Coordinate the release", None).await.unwrap();
    wait_for_turn_count(&turn_port, 1).await;

    let notices = projection_store.projected_contents();
    assert!(
        !notices.iter().any(|c| c.contains("[Leader Context Compacted]")),
        "{notices:?}"
    );
    session.event_loops().shutdown();
}

#[tokio::test]
async fn teammate_compact_then_replay_does_not_emit_leader_notice() {
    let turn_port = Arc::new(ScriptedTurnPort::new(vec![ScriptedStep {
        status: AgentTurnStatus::Completed,
        diagnostics: AgentTurnDiagnostics {
            compacted_and_replayed: true,
            ..Default::default()
        },
    }]));
    let (session, projection_store, _broadcaster) = build_session("claude", turn_port.clone()).await;

    session
        .send_message_to_agent("worker-1", "do work", None)
        .await
        .unwrap();
    wait_for_turn_count(&turn_port, 1).await;

    let notices = projection_store.projected_contents();
    assert!(
        !notices.iter().any(|c| c.contains("[Leader Context Compacted]")),
        "{notices:?}"
    );
    session.event_loops().shutdown();
}
