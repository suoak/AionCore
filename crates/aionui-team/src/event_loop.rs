use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use aionui_api_types::{TeamChildTurnPayload, TeamRunStatus};

use crate::events::{TEAM_CHILD_TURN_CANCELLED_EVENT, TEAM_CHILD_TURN_COMPLETED_EVENT, TEAM_CHILD_TURN_STARTED_EVENT};
use crate::leader_resilience::{
    ContinuationDecision, build_continuation_failure_notice, build_continuation_success_notice,
    build_max_tokens_empty_turn_notice, is_leader_max_tokens_empty_turn, should_attempt_host_continuation,
};
use crate::mailbox::Mailbox;
use crate::ports::{
    AgentTurnExecutionError, AgentTurnExecutionPort, AgentTurnRequest, AgentTurnSource, AgentTurnStarted,
    AgentTurnStartedCallback,
};
use crate::scheduler::TeammateManager;
use crate::session::{PrepareBatchResult, TeamSession, WakeInput};
use crate::team_run::target_role_for;
use crate::types::TeammateStatus;
use crate::work_coordinator::{BatchFailureResult, CommitResult, StartCommitResult, WorkBatch};
use crate::work_source::WorkSource;

pub struct EventLoopRegistry {
    notifiers: DashMap<String, Arc<Notify>>,
    handles: DashMap<String, JoinHandle<()>>,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    shutdown_rx: tokio::sync::watch::Receiver<bool>,
    lifecycle: Mutex<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventLoopRegistrationError {
    Duplicate,
    Stopped,
}

impl Default for EventLoopRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl EventLoopRegistry {
    pub fn new() -> Self {
        let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
        Self {
            notifiers: DashMap::new(),
            handles: DashMap::new(),
            shutdown_tx,
            shutdown_rx,
            lifecycle: Mutex::new(false),
        }
    }

    pub fn has(&self, slot_id: &str) -> bool {
        self.notifiers.contains_key(slot_id)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.notifiers.len()
    }

    pub fn notify(&self, slot_id: &str) {
        if let Some(notify) = self.notifiers.get(slot_id) {
            notify.notify_one();
        }
    }

    pub fn spawn(&self, slot_id: &str, ctx: AgentLoopContext) -> Result<(), EventLoopRegistrationError> {
        let stopped = self.lock_lifecycle();
        if *stopped {
            return Err(EventLoopRegistrationError::Stopped);
        }
        let notify = Arc::new(Notify::new());
        match self.notifiers.entry(slot_id.to_owned()) {
            Entry::Occupied(_) => {
                debug!(
                    team_id = %ctx.team_id,
                    slot_id,
                    "agent event loop registration ignored because slot is already registered"
                );
                return Err(EventLoopRegistrationError::Duplicate);
            }
            Entry::Vacant(entry) => {
                entry.insert(notify.clone());
            }
        }
        let handle = tokio::spawn(run_event_loop(notify, self.shutdown_rx.clone(), ctx));
        self.handles.insert(slot_id.to_owned(), handle);
        Ok(())
    }

    pub fn remove(&self, slot_id: &str) {
        let _lifecycle = self.lock_lifecycle();
        self.notifiers.remove(slot_id);
        if let Some((_, handle)) = self.handles.remove(slot_id) {
            handle.abort();
        }
    }

    pub fn shutdown(&self) {
        let mut stopped = self.lock_lifecycle();
        if *stopped {
            return;
        }
        *stopped = true;
        let _ = self.shutdown_tx.send(true);
        for entry in self.handles.iter() {
            entry.value().abort();
        }
        self.handles.clear();
        self.notifiers.clear();
    }

    fn lock_lifecycle(&self) -> MutexGuard<'_, bool> {
        self.lifecycle.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

pub struct AgentLoopContext {
    pub team_id: String,
    pub slot_id: String,
    pub user_id: String,
    pub session: Arc<TeamSession>,
    pub scheduler: Arc<TeammateManager>,
    pub mailbox: Arc<Mailbox>,
    pub turn_port: Arc<dyn AgentTurnExecutionPort>,
    pub registry: Arc<EventLoopRegistry>,
}

fn is_retryable_start_skip(error: &AgentTurnExecutionError) -> bool {
    matches!(error, AgentTurnExecutionError::Skipped { reason } if reason.contains("already running"))
}

async fn run_event_loop(
    notify: Arc<Notify>,
    mut shutdown_rx: tokio::sync::watch::Receiver<bool>,
    ctx: AgentLoopContext,
) {
    info!(
        team_id = %ctx.team_id,
        slot_id = %ctx.slot_id,
        "agent event loop started"
    );
    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.wait_for(|stopped| *stopped) => return,
            _ = notify.notified() => {}
        }

        loop {
            if *shutdown_rx.borrow() {
                return;
            }
            match ctx.session.prepare_next_batch(&ctx.slot_id).await {
                Ok(PrepareBatchResult::Execute { batch, input }) => {
                    if execute_and_finalize(&ctx, *batch, input).await == ExecuteResult::WaitForSignal {
                        break;
                    }
                }
                Ok(PrepareBatchResult::SettleSignals { intent_ids }) => {
                    ctx.session.handle_signal_intents(&ctx.slot_id, &intent_ids).await;
                }
                Ok(
                    PrepareBatchResult::WaitingForCompletion
                    | PrepareBatchResult::Blocked
                    | PrepareBatchResult::Quiescent,
                ) => break,
                Err(error) => {
                    warn!(
                        team_id = %ctx.team_id,
                        slot_id = %ctx.slot_id,
                        error = %error,
                        "event loop reconcile failed"
                    );
                    break;
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExecuteResult {
    ContinueDraining,
    WaitForSignal,
}

async fn execute_and_finalize(ctx: &AgentLoopContext, batch: WorkBatch, input: WakeInput) -> ExecuteResult {
    // Proactive leader compaction: compact an over-full leader context before
    // this wake is dispatched. No-op for teammates, slash-command batches, and
    // sessions without a context-usage reader.
    if input.agent_role == crate::types::TeammateRole::Lead && !batch.is_command {
        ctx.session.maybe_proactively_compact_leader(&ctx.slot_id).await;
    }
    // Bounded leader wake fan-in deferred excess mailbox rows: surface it on
    // the leader timeline (best-effort, never affects the wake itself).
    if input.agent_role == crate::types::TeammateRole::Lead && input.deferred_count > 0 {
        let leader_name = ctx
            .scheduler
            .get_agent(&ctx.slot_id)
            .await
            .map(|a| a.name)
            .unwrap_or_else(|_| ctx.slot_id.clone());
        let notice = crate::leader_resilience::build_mailbox_deferred_notice(
            &leader_name,
            input.unread.len(),
            input.deferred_count,
        );
        ctx.session
            .project_leader_resilience_notice(&ctx.slot_id, &notice)
            .await;
    }
    ctx.session.mirror_unread_to_conversation(&input).await;
    let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Working).await;

    let files = input
        .unread
        .iter()
        .filter_map(|message| message.files.as_ref())
        .flatten()
        .cloned()
        .collect();
    let unread_message_ids = input
        .unread
        .iter()
        .map(|message| message.id.clone())
        .collect::<Vec<_>>();
    let started_seen = Arc::new(AtomicBool::new(false));
    let coordinator = ctx.session.work_coordinator().clone();
    let cancellation_port = ctx.session.cancellation_port().clone();
    let user_id = ctx.user_id.clone();
    let conversation_id = input.conversation_id.clone();
    let callback_batch = batch.clone();
    let callback_started = started_seen.clone();
    let callback_emitter = ctx.session.team_event_emitter();
    let on_started: AgentTurnStartedCallback = Arc::new(move |started: AgentTurnStarted| {
        let coordinator = coordinator.clone();
        let cancellation_port = cancellation_port.clone();
        let user_id = user_id.clone();
        let conversation_id = conversation_id.clone();
        let batch = callback_batch.clone();
        let callback_started = callback_started.clone();
        let emitter = callback_emitter.clone();
        Box::pin(async move {
            callback_started.store(true, Ordering::SeqCst);
            match coordinator.mark_started(&batch, &started.turn_id) {
                StartCommitResult::Accepted => {
                    if let Some(team_run_id) = started.team_run_id {
                        emitter.broadcast_child_turn(
                            TEAM_CHILD_TURN_STARTED_EVENT,
                            TeamChildTurnPayload {
                                team_id: emitter.team_id().to_owned(),
                                team_run_id,
                                slot_id: started.slot_id,
                                role: started.role,
                                conversation_id: started.conversation_id,
                                turn_id: started.turn_id,
                                status: TeamRunStatus::Running,
                                reason: None,
                                replacement_message_id: None,
                            },
                        );
                    }
                }
                StartCommitResult::CancelImmediately => {
                    if let Err(error) = cancellation_port
                        .cancel_agent_turn(&user_id, &conversation_id, &started.turn_id)
                        .await
                    {
                        warn!(
                            slot_id = %batch.slot_id,
                            batch_id = %batch.batch_id,
                            turn_id = %started.turn_id,
                            error = %error,
                            "late-start team batch cancellation failed"
                        );
                    }
                    coordinator.cancel_batch(&batch, "late_start_cancelled");
                    if let Some(team_run_id) = started.team_run_id {
                        emitter.broadcast_child_turn(
                            TEAM_CHILD_TURN_CANCELLED_EVENT,
                            TeamChildTurnPayload {
                                team_id: emitter.team_id().to_owned(),
                                team_run_id,
                                slot_id: started.slot_id,
                                role: started.role,
                                conversation_id: started.conversation_id,
                                turn_id: started.turn_id,
                                status: TeamRunStatus::Cancelled,
                                reason: None,
                                replacement_message_id: None,
                            },
                        );
                    }
                }
                StartCommitResult::StaleOwner => {}
            }
        })
    });
    let request = AgentTurnRequest {
        team_run_id: batch.team_run_ids.first().cloned(),
        team_id: ctx.team_id.clone(),
        slot_id: ctx.slot_id.clone(),
        role: target_role_for(input.agent_role),
        conversation_id: input.conversation_id.clone(),
        user_id: ctx.user_id.clone(),
        content: input.first_message.clone(),
        files,
        source: AgentTurnSource::Mailbox {
            unread_count: unread_message_ids.len(),
            unread_message_ids,
        },
        on_started: Some(on_started),
    };

    let outcome = match ctx.turn_port.run_agent_turn(request).await {
        Ok(outcome) => outcome,
        Err(error) if !started_seen.load(Ordering::SeqCst) && is_retryable_start_skip(&error) => {
            ctx.session.work_coordinator().retry_start(&batch, "already_running");
            let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Idle).await;
            return ExecuteResult::WaitForSignal;
        }
        Err(error) => {
            if ctx.session.work_coordinator().is_batch_cancelled(&batch) {
                // The turn never reached `mark_started`, so neither the interrupting
                // caller (it had no turn_id) nor the late-start callback claimed this
                // batch's interrupt metadata. Drain it here or it stays in the
                // coordinator for the rest of the session. There is no turn_id to
                // hang a child-turn event on, so the reason is logged instead.
                if let Some(metadata) = ctx.session.work_coordinator().take_interrupt_metadata(&batch.batch_id) {
                    info!(
                        team_id = %ctx.team_id,
                        slot_id = %ctx.slot_id,
                        batch_id = %batch.batch_id,
                        replacement_message_id = %metadata.replacement_message_id,
                        has_reason = metadata.reason.is_some(),
                        "interrupted team batch never started; interrupt metadata drained without a child-turn event"
                    );
                }
                let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Idle).await;
                finalize_scheduler_turn(ctx).await;
                return ExecuteResult::ContinueDraining;
            }
            warn!(
                team_id = %ctx.team_id,
                slot_id = %ctx.slot_id,
                batch_id = %batch.batch_id,
                error = %error,
                "agent turn start failed"
            );
            let failure = ctx.session.work_coordinator().fail_batch(&batch, "turn_start_failed");
            finalize_failed_delivery(ctx, &batch, &failure, "turn_start_failed").await;
            let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Error).await;
            return ExecuteResult::ContinueDraining;
        }
    };

    let outcome = maybe_run_host_side_leader_continuation(ctx, &batch, &input, outcome).await;

    // Reactive overflow recovery (compact-then-replay) ran inside the
    // conversation turn and the replayed wake completed: surface it on the
    // leader timeline. Best-effort; the outcome itself is untouched.
    if input.agent_role == crate::types::TeammateRole::Lead
        && !batch.is_command
        && !ctx.session.work_coordinator().is_batch_cancelled(&batch)
        && outcome.status.is_success()
        && outcome.diagnostics.compacted_and_replayed
        && let Ok(agent) = ctx.scheduler.get_agent(&ctx.slot_id).await
    {
        let notice = crate::leader_resilience::build_overflow_compact_replay_notice(&agent.name, &agent.backend);
        ctx.session
            .project_leader_resilience_notice(&ctx.slot_id, &notice)
            .await;
    }

    let (terminal_status, terminal_team_run_ids) = if ctx.session.work_coordinator().is_batch_cancelled(&batch) {
        let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Idle).await;
        (None, batch.team_run_ids.clone())
    } else if outcome.status.is_success() {
        if is_leader_max_tokens_empty_turn(input.agent_role, &outcome) {
            let leader_name = ctx
                .scheduler
                .get_agent(&ctx.slot_id)
                .await
                .map(|a| a.name)
                .unwrap_or_else(|_| ctx.slot_id.clone());
            warn!(
                team_id = %ctx.team_id,
                slot_id = %ctx.slot_id,
                batch_id = %batch.batch_id,
                turn_id = %outcome.turn_id,
                "leader wake ended with Truncated(MaxTokens) and no actionable output; surfacing warning and keeping slot healthy"
            );
            let notice = build_max_tokens_empty_turn_notice(&leader_name);
            ctx.session
                .project_leader_resilience_notice(&ctx.slot_id, &notice)
                .await;
        }
        let completion = ctx.session.work_coordinator().complete_batch_with_ack(&batch);
        if completion.commit_result == CommitResult::Committed {
            mark_message_ids_read(ctx, &batch, &completion.ack_message_ids).await;
        }
        (
            (completion.commit_result == CommitResult::Committed).then_some(TeamRunStatus::Completed),
            completion.team_run_ids,
        )
    } else {
        let failure = ctx.session.work_coordinator().fail_batch(&batch, "turn_failed");
        finalize_failed_delivery(ctx, &batch, &failure, "turn_failed").await;
        let _ = ctx.scheduler.set_status(&ctx.slot_id, TeammateStatus::Error).await;
        (
            (failure.commit_result == CommitResult::Committed).then_some(TeamRunStatus::Failed),
            batch.team_run_ids.clone(),
        )
    };
    if let Some(status) = terminal_status {
        let emitter = ctx.session.team_event_emitter();
        for team_run_id in &terminal_team_run_ids {
            emitter.broadcast_child_turn(
                TEAM_CHILD_TURN_COMPLETED_EVENT,
                TeamChildTurnPayload {
                    team_id: ctx.team_id.clone(),
                    team_run_id: team_run_id.clone(),
                    slot_id: ctx.slot_id.clone(),
                    role: target_role_for(input.agent_role),
                    conversation_id: outcome.conversation_id.clone(),
                    turn_id: outcome.turn_id.clone(),
                    status: status.clone(),
                    reason: None,
                    replacement_message_id: None,
                },
            );
        }
    }

    finalize_scheduler_turn(ctx).await;
    ExecuteResult::ContinueDraining
}

/// Item #3: bounded host-side continuation for non-compactable leader backends
/// (`aionrs` / unknown ACP) when a wake hits `UserLlmProviderContextTooLarge`.
///
/// Compactable backends (`claude`, `codex`) are returned untouched so their
/// native compact path remains unchanged.
async fn maybe_run_host_side_leader_continuation(
    ctx: &AgentLoopContext,
    batch: &WorkBatch,
    input: &WakeInput,
    outcome: crate::ports::AgentTurnOutcome,
) -> crate::ports::AgentTurnOutcome {
    if ctx.session.work_coordinator().is_batch_cancelled(batch) {
        return outcome;
    }
    let Ok(agent) = ctx.scheduler.get_agent(&ctx.slot_id).await else {
        return outcome;
    };
    if !should_attempt_host_continuation(input.agent_role, &agent.backend, &outcome) {
        return outcome;
    }

    match ctx.session.try_begin_leader_continuation(&ctx.slot_id, 0) {
        ContinuationDecision::Deny(reason) => {
            warn!(
                team_id = %ctx.team_id,
                slot_id = %ctx.slot_id,
                backend = %agent.backend,
                reason = reason.as_str(),
                "host-side leader continuation denied by safety gate; failing closed"
            );
            let notice = build_continuation_failure_notice(&agent.name, &agent.backend, reason.as_str());
            ctx.session
                .project_leader_resilience_notice(&ctx.slot_id, &notice)
                .await;
            return outcome;
        }
        ContinuationDecision::Rollover => {}
    }

    match ctx
        .turn_port
        .reset_session_context(&ctx.user_id, &input.conversation_id)
        .await
    {
        Ok(true) => {}
        Ok(false) => {
            warn!(
                team_id = %ctx.team_id,
                slot_id = %ctx.slot_id,
                backend = %agent.backend,
                "host-side leader continuation reset returned unsupported; failing closed"
            );
            let notice = build_continuation_failure_notice(&agent.name, &agent.backend, "session reset unsupported");
            ctx.session
                .project_leader_resilience_notice(&ctx.slot_id, &notice)
                .await;
            return outcome;
        }
        Err(error) => {
            warn!(
                team_id = %ctx.team_id,
                slot_id = %ctx.slot_id,
                backend = %agent.backend,
                error = %error,
                "host-side leader continuation reset failed; failing closed"
            );
            let notice = build_continuation_failure_notice(&agent.name, &agent.backend, &error.to_string());
            ctx.session
                .project_leader_resilience_notice(&ctx.slot_id, &notice)
                .await;
            return outcome;
        }
    }

    let (handoff_prompt, active_task_count, member_count) =
        match ctx.session.build_leader_continuation_handoff(&ctx.slot_id, input).await {
            Ok(built) => built,
            Err(error) => {
                warn!(
                    team_id = %ctx.team_id,
                    slot_id = %ctx.slot_id,
                    error = %error,
                    "failed to build host-side leader continuation handoff prompt; failing closed"
                );
                let notice = build_continuation_failure_notice(&agent.name, &agent.backend, &error.to_string());
                ctx.session
                    .project_leader_resilience_notice(&ctx.slot_id, &notice)
                    .await;
                return outcome;
            }
        };

    // Schedule role prompt reinjection for subsequent wakes on the fresh session.
    let _ = ctx.scheduler.require_role_prompt(&ctx.slot_id).await;

    let unread_message_ids = input.unread.iter().map(|m| m.id.clone()).collect::<Vec<_>>();
    let continuation_request = AgentTurnRequest {
        team_run_id: batch.team_run_ids.first().cloned(),
        team_id: ctx.team_id.clone(),
        slot_id: ctx.slot_id.clone(),
        role: target_role_for(input.agent_role),
        conversation_id: input.conversation_id.clone(),
        user_id: ctx.user_id.clone(),
        content: handoff_prompt,
        files: Vec::new(),
        source: AgentTurnSource::Mailbox {
            unread_count: unread_message_ids.len(),
            unread_message_ids,
        },
        on_started: None,
    };

    info!(
        team_id = %ctx.team_id,
        slot_id = %ctx.slot_id,
        backend = %agent.backend,
        active_task_count,
        member_count,
        "replaying leader wake once via bounded host-side continuation"
    );

    match ctx.turn_port.run_agent_turn(continuation_request).await {
        Ok(fresh_outcome) if fresh_outcome.status.is_success() => {
            let notice =
                build_continuation_success_notice(&agent.name, &agent.backend, active_task_count, member_count);
            ctx.session
                .project_leader_resilience_notice(&ctx.slot_id, &notice)
                .await;
            fresh_outcome
        }
        Ok(failed_outcome) => {
            let reason = failed_outcome
                .diagnostics
                .error_message
                .as_deref()
                .unwrap_or("continuation turn failed");
            warn!(
                team_id = %ctx.team_id,
                slot_id = %ctx.slot_id,
                backend = %agent.backend,
                reason,
                "host-side leader continuation turn failed; failing closed"
            );
            let notice = build_continuation_failure_notice(&agent.name, &agent.backend, reason);
            ctx.session
                .project_leader_resilience_notice(&ctx.slot_id, &notice)
                .await;
            failed_outcome
        }
        Err(error) => {
            warn!(
                team_id = %ctx.team_id,
                slot_id = %ctx.slot_id,
                backend = %agent.backend,
                error = %error,
                "host-side leader continuation turn errored; failing closed"
            );
            let notice = build_continuation_failure_notice(&agent.name, &agent.backend, &error.to_string());
            ctx.session
                .project_leader_resilience_notice(&ctx.slot_id, &notice)
                .await;
            outcome
        }
    }
}

async fn finalize_scheduler_turn(ctx: &AgentLoopContext) {
    match ctx.scheduler.finalize_turn(&ctx.slot_id).await {
        Ok(Some(wake_target)) if wake_target != ctx.slot_id => {
            if let Err(error) = ctx
                .session
                .enqueue_leader_settle_signal(&wake_target, WorkSource::IdleNotification)
                .await
            {
                warn!(
                    team_id = %ctx.team_id,
                    slot_id = %ctx.slot_id,
                    wake_target,
                    error = %error,
                    "leader settle signal enqueue failed"
                );
            }
        }
        Ok(_) => {}
        Err(error) => warn!(
            team_id = %ctx.team_id,
            slot_id = %ctx.slot_id,
            error = %error,
            "scheduler turn finalization failed"
        ),
    }
    // M8 E7-5: Leader eval → work-item timeline (no-op for non-Lead / no work item).
    ctx.session.maybe_record_leader_eval(&ctx.slot_id).await;
}

async fn finalize_failed_delivery(
    ctx: &AgentLoopContext,
    batch: &WorkBatch,
    failure: &BatchFailureResult,
    classification: &str,
) {
    // Surface every committed teammate delivery failure on the linked work-item
    // timeline (no-op for the Lead, unlinked teams, or stale batches).
    if failure.commit_result == CommitResult::Committed {
        ctx.session
            .record_member_delivery_failure(
                &ctx.slot_id,
                classification,
                batch.mailbox_message_ids.len(),
                failure.max_failure_count,
                !failure.exhausted_message_ids.is_empty(),
            )
            .await;
    }
    if failure.exhausted_message_ids.is_empty() {
        return;
    }
    warn!(
        team_id = %ctx.team_id,
        slot_id = %ctx.slot_id,
        batch_id = %batch.batch_id,
        exhausted_message_count = failure.exhausted_message_ids.len(),
        "team batch delivery retry limit reached; messages abandoned and slot paused"
    );
    mark_message_ids_read(ctx, batch, &failure.exhausted_message_ids).await;
    // The slot is now paused and only a user or lead intervention can resume it,
    // so the lead has to hear about it or it will wait on a teammate forever.
    if let Err(error) = ctx
        .session
        .notify_leader_delivery_exhausted(&ctx.slot_id, failure.exhausted_message_ids.len())
        .await
    {
        warn!(
            team_id = %ctx.team_id,
            slot_id = %ctx.slot_id,
            batch_id = %batch.batch_id,
            error = %error,
            "team delivery exhaustion notice to lead failed"
        );
    }
}

async fn mark_message_ids_read(ctx: &AgentLoopContext, batch: &WorkBatch, message_ids: &[String]) {
    if message_ids.is_empty() {
        return;
    }
    match ctx.mailbox.mark_read_batch(&ctx.team_id, message_ids).await {
        Ok(()) => debug!(
            team_id = %ctx.team_id,
            slot_id = %ctx.slot_id,
            batch_id = %batch.batch_id,
            ack_count = message_ids.len(),
            "team batch mailbox messages marked read"
        ),
        Err(error) => warn!(
            team_id = %ctx.team_id,
            slot_id = %ctx.slot_id,
            batch_id = %batch.batch_id,
            error = %error,
            "team batch mailbox terminal mark-read failed"
        ),
    }
}

#[cfg(test)]
mod registry_lifecycle_tests {
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    use super::EventLoopRegistry;

    #[test]
    fn remove_waits_for_in_progress_registration_lifecycle() {
        let registry = Arc::new(EventLoopRegistry::new());
        let lifecycle = registry.lock_lifecycle();
        let (calling_tx, calling_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let worker = Arc::clone(&registry);
        let thread = std::thread::spawn(move || {
            calling_tx.send(()).unwrap();
            worker.remove("worker-1");
            done_tx.send(()).unwrap();
        });
        calling_rx.recv().unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(lifecycle);
        done_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        thread.join().unwrap();
    }
}
