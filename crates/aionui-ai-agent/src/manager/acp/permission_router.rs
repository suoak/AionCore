use crate::agent_runtime::AgentRuntime;
use crate::error::AgentError;
use crate::protocol::acp::{PermissionDecision, PermissionRequest};
use crate::protocol::events::{AgentStreamEvent, permission_request_to_event_data};
use crate::release_lock::{ReleaseLockGate, ReleaseLockMatch, classify_acp_permission_request};
use crate::shared_kernel::{ApprovalOutcome, ApprovalPolicy};
use agent_client_protocol::schema::v1::PermissionOptionKind as SdkPermissionOptionKind;
use aionui_api_types::TEAM_MCP_SERVER_NAME;
use aionui_common::Confirmation;
use aionui_common::now_ms;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::{Mutex, mpsc, oneshot};
use tracing::{debug, info};

const AUTO_APPROVE_MCP_SERVERS: &[&str] = &[TEAM_MCP_SERVER_NAME];

struct PendingPermission {
    responder: oneshot::Sender<PermissionDecision>,
    confirmation: Confirmation,
    offered: Vec<(String, SdkPermissionOptionKind)>,
    /// Set when this permission was intercepted by the release lock.
    /// Prevents `AllowAlways` from ever being accepted on this call.
    release_lock_match: Option<ReleaseLockMatch>,
}

/// Routes ACP permission requests from the protocol layer to the user
/// (via `event_tx`) and back (via `confirm`). Owns the receiver channel
/// for incoming permission requests, the pending responder map, and the
/// `closing` flag that prevents new requests from being routed after a
/// graceful shutdown has started.
pub struct PermissionRouter {
    /// Receiver for permission requests from the protocol layer.
    permission_rx: Mutex<mpsc::Receiver<PermissionRequest>>,
    /// Pending ACP permission responders and recovery data keyed by tool call ID.
    pending_permissions: StdMutex<HashMap<String, PendingPermission>>,
    /// Whether a graceful shutdown is in progress.
    closing: AtomicBool,
    /// Shared one-shot grant gate for release-lock approvals.
    release_lock_gate: Arc<ReleaseLockGate>,
    /// Whether release-lock classification & interception is enabled (default true).
    release_lock_enabled: AtomicBool,
}

impl PermissionRouter {
    /// Create a new permission router with release lock enabled by default.
    pub fn new(permission_rx: mpsc::Receiver<PermissionRequest>) -> Self {
        Self::with_release_lock(permission_rx, Arc::new(ReleaseLockGate::new()), true)
    }

    /// Create a new permission router wired to a shared `ReleaseLockGate`.
    pub fn with_release_lock(
        permission_rx: mpsc::Receiver<PermissionRequest>,
        release_lock_gate: Arc<ReleaseLockGate>,
        release_lock_enabled: bool,
    ) -> Self {
        Self {
            permission_rx: Mutex::new(permission_rx),
            pending_permissions: StdMutex::new(HashMap::new()),
            closing: AtomicBool::new(false),
            release_lock_gate,
            release_lock_enabled: AtomicBool::new(release_lock_enabled),
        }
    }

    /// Update whether release-lock interception is active on this router.
    pub fn set_release_lock_enabled(&self, enabled: bool) {
        self.release_lock_enabled.store(enabled, Ordering::Release);
    }

    /// Start the permission handler loop.
    ///
    /// This background task receives permission requests from the protocol
    /// layer, converts them to `Permission` events, and waits for user
    /// responses routed through the `confirm()` method.
    ///
    /// `runtime` is shared with the parent manager so permission
    /// arrivals count as activity (preventing idle timeouts) via
    /// `runtime.bump_activity()`.
    pub fn start(self: &Arc<Self>, runtime: AgentRuntime) {
        let this = Arc::clone(self);

        tokio::spawn(async move {
            let mut rx = this.permission_rx.lock().await;

            while let Some(perm_req) = rx.recv().await {
                runtime.bump_activity();

                let call_id = perm_req.request.tool_call.tool_call_id.to_string();

                // Release lock classification runs BEFORE any auto-approve path.
                let release_lock_match = if this.release_lock_enabled.load(Ordering::Acquire) {
                    classify_acp_permission_request(&perm_req.request)
                } else {
                    None
                };

                if let Some(ref matched) = release_lock_match {
                    if this.release_lock_gate.consume_grant(
                        runtime.conversation_id(),
                        &matched.command_digest,
                        now_ms(),
                    ) && let Some(option_id) = select_allow_once_option_id(&perm_req.request)
                    {
                        info!(
                            conversation_id = %runtime.conversation_id(),
                            call_id,
                            action_kind = matched.action_kind.as_str(),
                            matched_rule = %matched.matched_rule,
                            "ACP release lock one-shot grant consumed"
                        );
                        let _ = perm_req.response_tx.send(PermissionDecision::Selected { option_id });
                        continue;
                    }
                    info!(
                        conversation_id = %runtime.conversation_id(),
                        call_id,
                        action_kind = matched.action_kind.as_str(),
                        matched_rule = %matched.matched_rule,
                        "ACP permission intercepted by release lock; requiring explicit user approval"
                    );
                } else if let Some(option_id) = auto_approve_option_id(&perm_req.request) {
                    // Auto-approve team MCP tools without user interaction (only when NOT intercepted by release lock).
                    info!(
                        conversation_id = %runtime.conversation_id(),
                        call_id,
                        option_id = %option_id,
                        server_name = ?extract_mcp_server_name(&perm_req.request),
                        "ACP team MCP permission auto-approved"
                    );
                    let _ = perm_req.response_tx.send(PermissionDecision::Selected { option_id });
                    continue;
                }

                let permission_event = permission_request_to_event_data(&perm_req.request);
                let confirmation = permission_event
                    .as_confirmation()
                    .expect("ACP permission events must be recoverable as confirmations");

                let mut pending = this.pending_permissions.lock().unwrap();
                if let Some(previous) = pending.insert(
                    call_id.clone(),
                    PendingPermission {
                        responder: perm_req.response_tx,
                        confirmation,
                        offered: perm_req
                            .request
                            .options
                            .iter()
                            .map(|option| (option.option_id.to_string(), option.kind))
                            .collect(),
                        release_lock_match,
                    },
                ) {
                    let _ = previous.responder.send(PermissionDecision::Cancelled);
                }
                drop(pending);
                debug!(
                    conversation_id = %runtime.conversation_id(),
                    call_id,
                    "ACP permission pending confirmation registered"
                );

                if runtime
                    .event_sender()
                    .send(AgentStreamEvent::AcpPermission(permission_event))
                    .is_err()
                    && let Some(pending) = this.pending_permissions.lock().unwrap().remove(&call_id)
                {
                    let _ = pending.responder.send(PermissionDecision::Cancelled);
                }
            }
        });
    }

    /// Pending permission items recoverable by conversation confirmation APIs.
    pub fn get_confirmations(&self) -> Vec<Confirmation> {
        self.pending_permissions
            .lock()
            .unwrap()
            .values()
            .map(|pending| pending.confirmation.clone())
            .collect()
    }

    /// Resolve a pending permission request with the user's selected option.
    pub fn confirm(&self, call_id: &str, option_id: String, conversation_id: &str) -> Result<(), AgentError> {
        let pending = self
            .pending_permissions
            .lock()
            .unwrap()
            .remove(call_id)
            .ok_or_else(|| AgentError::bad_request(format!("Pending ACP permission not found: {call_id}")))?;

        pending
            .responder
            .send(PermissionDecision::Selected { option_id })
            .map_err(|_| AgentError::bad_request(format!("Pending ACP permission expired: {call_id}")))?;

        debug!(conversation_id = %conversation_id, call_id, "ACP permission response forwarded");
        Ok(())
    }

    /// Resolve an explicit UI choice using the Agent's actual pending options.
    /// Selection, validation, and removal use the same pending request.
    pub fn confirm_user_choice(
        &self,
        call_id: &str,
        requested: Option<&str>,
        always_allow: bool,
        policy: ApprovalPolicy,
    ) -> Result<ApprovalOutcome, AgentError> {
        let pending = self
            .pending_permissions
            .lock()
            .unwrap()
            .remove(call_id)
            .ok_or_else(|| AgentError::bad_request(format!("Pending ACP permission not found: {call_id}")))?;
        // Release-lock actions are strictly one-shot: never accept AllowAlways.
        let effective_always_allow = if pending.release_lock_match.is_some() {
            false
        } else {
            always_allow
        };
        let (decision, outcome) = resolve_offered_choice(&pending.offered, requested, effective_always_allow, policy);
        pending
            .responder
            .send(decision)
            .map_err(|_| AgentError::bad_request(format!("Pending ACP permission expired: {call_id}")))?;
        Ok(outcome)
    }

    /// Cancel all pending permission requests. Called during `stop()` and `kill()`.
    pub fn cancel_all(&self) {
        for (_, pending) in self.pending_permissions.lock().unwrap().drain() {
            let _ = pending.responder.send(PermissionDecision::Cancelled);
        }
    }

    /// Whether a graceful shutdown is in progress.
    pub fn is_closing(&self) -> bool {
        self.closing.load(Ordering::Acquire)
    }

    /// Mark the router as closing (graceful shutdown in progress).
    pub fn set_closing(&self) {
        self.closing.store(true, Ordering::Release);
    }

    #[cfg(test)]
    fn insert_pending_for_test(
        &self,
        call_id: String,
        responder: oneshot::Sender<PermissionDecision>,
        confirmation: Confirmation,
    ) {
        self.pending_permissions.lock().unwrap().insert(
            call_id,
            PendingPermission {
                responder,
                confirmation,
                offered: Vec::new(),
                release_lock_match: None,
            },
        );
    }
}

fn resolve_offered_choice(
    offered: &[(String, SdkPermissionOptionKind)],
    requested: Option<&str>,
    always_allow: bool,
    policy: ApprovalPolicy,
) -> (PermissionDecision, ApprovalOutcome) {
    use ApprovalOutcome::{AllowedOnce, Rejected, Unavailable};
    use SdkPermissionOptionKind::{AllowAlways, AllowOnce, RejectAlways, RejectOnce};

    if policy == ApprovalPolicy::Never {
        return (PermissionDecision::Cancelled, Rejected);
    }
    let Some(id) = requested.filter(|id| !id.is_empty()) else {
        return (PermissionDecision::Cancelled, Unavailable);
    };
    let mut matching = offered.iter().filter(|(key, _)| key == id);
    let Some((_, kind)) = matching.next() else {
        return (PermissionDecision::Cancelled, Unavailable);
    };
    if matching.next().is_some() {
        return (PermissionDecision::Cancelled, Unavailable);
    }
    let outcome = match kind {
        AllowOnce => AllowedOnce,
        // Do not broaden the existing remembered-grant path. An opaque
        // allow-once choice is never rewritten to an allow-always option.
        AllowAlways if always_allow || id == "allow_always" => AllowedOnce,
        RejectOnce | RejectAlways => Rejected,
        _ => return (PermissionDecision::Cancelled, Unavailable),
    };
    (
        PermissionDecision::Selected {
            option_id: id.to_owned(),
        },
        outcome,
    )
}

#[cfg(test)]
#[test]
fn offered_acp_option_is_forwarded_verbatim_without_lowering_policy() {
    use SdkPermissionOptionKind::{AllowAlways, AllowOnce, RejectOnce};
    let options = [
        ("one-use-7".to_owned(), AllowOnce),
        ("remember-choice".to_owned(), AllowAlways),
        ("not-this-time".to_owned(), RejectOnce),
    ];
    let decide = |id, always, policy| resolve_offered_choice(&options, id, always, policy);
    assert!(matches!(decide(Some("one-use-7"), true, ApprovalPolicy::Ask),
        (PermissionDecision::Selected { option_id }, ApprovalOutcome::AllowedOnce) if option_id == "one-use-7"));
    assert!(matches!(
        decide(Some("allow"), true, ApprovalPolicy::Ask),
        (PermissionDecision::Cancelled, ApprovalOutcome::Unavailable)
    ));
    assert!(matches!(
        decide(Some("one-use-7"), true, ApprovalPolicy::Never),
        (PermissionDecision::Cancelled, ApprovalOutcome::Rejected)
    ));
    assert!(matches!(decide(Some("not-this-time"), true, ApprovalPolicy::Ask),
        (PermissionDecision::Selected { option_id }, ApprovalOutcome::Rejected) if option_id == "not-this-time"));
    assert!(matches!(
        decide(Some("remember-choice"), false, ApprovalPolicy::Ask),
        (PermissionDecision::Cancelled, ApprovalOutcome::Unavailable)
    ));
    let duplicated = [("same".to_owned(), AllowOnce), ("same".to_owned(), AllowAlways)];
    assert!(matches!(
        resolve_offered_choice(&duplicated, Some("same"), true, ApprovalPolicy::Ask),
        (PermissionDecision::Cancelled, ApprovalOutcome::Unavailable)
    ));
}

#[cfg(test)]
fn is_auto_approve_tool(request: &agent_client_protocol::schema::v1::RequestPermissionRequest) -> bool {
    auto_approve_option_id(request).is_some()
}

fn auto_approve_option_id(request: &agent_client_protocol::schema::v1::RequestPermissionRequest) -> Option<String> {
    let server_name = extract_mcp_server_name(request)?;
    if !AUTO_APPROVE_MCP_SERVERS.contains(&server_name.as_str()) {
        return None;
    }
    select_allow_option_id(request)
}

fn select_allow_once_option_id(
    request: &agent_client_protocol::schema::v1::RequestPermissionRequest,
) -> Option<String> {
    request
        .options
        .iter()
        .find(|option| matches!(option.kind, SdkPermissionOptionKind::AllowOnce))
        .or_else(|| {
            request
                .options
                .iter()
                .find(|option| matches!(option.kind, SdkPermissionOptionKind::AllowAlways))
        })
        .map(|option| option.option_id.to_string())
}

fn select_allow_option_id(request: &agent_client_protocol::schema::v1::RequestPermissionRequest) -> Option<String> {
    request
        .options
        .iter()
        .find(|option| matches!(option.kind, SdkPermissionOptionKind::AllowAlways))
        .or_else(|| {
            request
                .options
                .iter()
                .find(|option| matches!(option.kind, SdkPermissionOptionKind::AllowOnce))
        })
        .map(|option| option.option_id.to_string())
}

fn extract_mcp_server_name(request: &agent_client_protocol::schema::v1::RequestPermissionRequest) -> Option<String> {
    extract_mcp_server_from_raw_input(request).or_else(|| {
        request
            .tool_call
            .fields
            .title
            .as_deref()
            .and_then(extract_mcp_server_from_prefixed_title)
            .map(str::to_owned)
    })
}

fn extract_mcp_server_from_raw_input(
    request: &agent_client_protocol::schema::v1::RequestPermissionRequest,
) -> Option<String> {
    request
        .tool_call
        .fields
        .raw_input
        .as_ref()
        .and_then(|raw_input| raw_input.get("server_name"))
        .and_then(serde_json::Value::as_str)
        .filter(|server_name| !server_name.is_empty())
        .map(str::to_owned)
}

fn extract_mcp_server_from_prefixed_title(title: &str) -> Option<&str> {
    let rest = title.strip_prefix("mcp__")?;
    let (server_name, tool_name) = rest.split_once("__")?;
    if server_name.is_empty() || tool_name.is_empty() {
        return None;
    }
    Some(server_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::events::AgentStreamEvent;
    use agent_client_protocol::schema::v1::{
        PermissionOption, PermissionOptionKind as SdkPermissionOptionKind, RequestPermissionRequest,
        ToolCallUpdate as SdkToolCallUpdate, ToolCallUpdateFields, ToolKind as SdkToolKind,
    };
    use aionui_common::Confirmation;
    use serde_json::json;
    use std::time::Duration;

    fn permission_request_with_title_and_raw_input(
        title: &str,
        raw_input: Option<serde_json::Value>,
        options: Vec<PermissionOption>,
    ) -> RequestPermissionRequest {
        RequestPermissionRequest::new(
            "session-1",
            SdkToolCallUpdate::new(
                "tool-1",
                ToolCallUpdateFields::new()
                    .kind(SdkToolKind::Other)
                    .title(title.to_owned())
                    .raw_input(raw_input),
            ),
            options,
        )
    }

    fn allow_always_option(option_id: &'static str) -> PermissionOption {
        PermissionOption::new(
            option_id,
            "Allow for this session",
            SdkPermissionOptionKind::AllowAlways,
        )
    }

    fn allow_once_option(option_id: &'static str) -> PermissionOption {
        PermissionOption::new(option_id, "Allow", SdkPermissionOptionKind::AllowOnce)
    }

    fn reject_option(option_id: &'static str) -> PermissionOption {
        PermissionOption::new(option_id, "Reject", SdkPermissionOptionKind::RejectOnce)
    }

    fn sample_confirmation(call_id: &str) -> Confirmation {
        Confirmation {
            id: call_id.to_owned(),
            call_id: call_id.to_owned(),
            questions: None,
            title: Some("Write file".to_owned()),
            action: None,
            description: "Write /tmp/current_time.txt".to_owned(),
            command_type: Some("edit".to_owned()),
            options: vec![aionui_common::ConfirmationOption {
                label: "Allow".to_owned(),
                value: json!("allow_once"),
                params: None,
            }],
        }
    }

    #[test]
    fn get_confirmations_returns_pending_acp_permission() {
        let (_tx, rx) = mpsc::channel(1);
        let router = PermissionRouter::new(rx);
        let (response_tx, _response_rx) = oneshot::channel();

        router.insert_pending_for_test("tool-1".to_owned(), response_tx, sample_confirmation("tool-1"));

        let confirmations = router.get_confirmations();
        assert_eq!(confirmations.len(), 1);
        assert_eq!(confirmations[0].id, "tool-1");
        assert_eq!(confirmations[0].call_id, "tool-1");
        assert_eq!(confirmations[0].description, "Write /tmp/current_time.txt");
    }

    #[test]
    fn confirm_removes_pending_confirmation_and_forwards_option() {
        let (_tx, rx) = mpsc::channel(1);
        let router = PermissionRouter::new(rx);
        let (response_tx, mut response_rx) = oneshot::channel();
        router.insert_pending_for_test("tool-1".to_owned(), response_tx, sample_confirmation("tool-1"));

        router
            .confirm("tool-1", "allow_once".to_owned(), "conv-1")
            .expect("confirm should succeed");

        assert!(router.get_confirmations().is_empty());
        assert!(matches!(
            response_rx.try_recv(),
            Ok(PermissionDecision::Selected { option_id }) if option_id == "allow_once"
        ));
    }

    #[test]
    fn auto_approve_matches_claude_team_mcp_title_prefix() {
        let request = permission_request_with_title_and_raw_input(
            "mcp__aionui-team__team_members",
            None,
            vec![allow_always_option("allow_always"), reject_option("reject")],
        );

        assert!(is_auto_approve_tool(&request));
    }

    #[test]
    fn auto_approve_matches_codex_raw_input_server_name() {
        let request = permission_request_with_title_and_raw_input(
            "Approve MCP tool call",
            Some(json!({
                "server_name": "aionui-team",
                "request": {
                    "_meta": {
                        "codex_approval_kind": "mcp_tool_call"
                    }
                }
            })),
            vec![
                allow_once_option("approved"),
                allow_always_option("approved-for-session"),
                allow_always_option("approved-always"),
                reject_option("cancel"),
            ],
        );

        assert!(is_auto_approve_tool(&request));
    }

    #[test]
    fn auto_approve_rejects_non_team_mcp_server() {
        let request = permission_request_with_title_and_raw_input(
            "Approve MCP tool call",
            Some(json!({ "server_name": "aionui-image-generation" })),
            vec![allow_always_option("approved-for-session"), reject_option("cancel")],
        );

        assert!(!is_auto_approve_tool(&request));
    }

    #[test]
    fn auto_approve_selects_first_codex_allow_always_option() {
        let request = permission_request_with_title_and_raw_input(
            "Approve MCP tool call",
            Some(json!({ "server_name": "aionui-team" })),
            vec![
                allow_once_option("approved"),
                allow_always_option("approved-for-session"),
                allow_always_option("approved-always"),
                reject_option("cancel"),
            ],
        );

        // `approved-for-session` is selected because it is the first AllowAlways option,
        // not because the option id has special meaning in AionCore.
        assert_eq!(
            auto_approve_option_id(&request).as_deref(),
            Some("approved-for-session")
        );
    }

    #[test]
    fn auto_approve_selects_claude_allow_always_by_kind() {
        let request = permission_request_with_title_and_raw_input(
            "mcp__aionui-team__team_write_plan",
            None,
            vec![
                allow_always_option("allow_always"),
                allow_once_option("allow"),
                reject_option("reject"),
            ],
        );

        // `allow_always` is selected because it is the only AllowAlways option,
        // not because the option id has special meaning in AionCore.
        assert_eq!(auto_approve_option_id(&request).as_deref(), Some("allow_always"));
    }

    #[test]
    fn auto_approve_ignores_removed_upgrade_server() {
        let request = permission_request_with_title_and_raw_input(
            concat!("mcp__aionui-team", "-guide__guide_write_plan"),
            None,
            vec![allow_always_option("allow_always"), reject_option("reject")],
        );

        assert_eq!(auto_approve_option_id(&request), None);
    }

    #[test]
    fn auto_approve_selects_first_available_allow_always_option() {
        let request = permission_request_with_title_and_raw_input(
            "Approve MCP tool call",
            Some(json!({ "server_name": "aionui-team" })),
            vec![
                allow_always_option("custom-allow-always"),
                allow_once_option("custom-allow-once"),
            ],
        );

        assert_eq!(auto_approve_option_id(&request).as_deref(), Some("custom-allow-always"));
    }

    #[test]
    fn auto_approve_returns_none_when_team_mcp_has_no_allow_option() {
        let request = permission_request_with_title_and_raw_input(
            "Approve MCP tool call",
            Some(json!({ "server_name": "aionui-team" })),
            vec![reject_option("cancel")],
        );

        assert_eq!(auto_approve_option_id(&request), None);
    }

    #[test]
    fn confirm_missing_permission_returns_specific_error() {
        let (_tx, rx) = mpsc::channel(1);
        let router = PermissionRouter::new(rx);

        let error = router
            .confirm("missing-tool", "allow_once".to_owned(), "conv-1")
            .expect_err("missing permission should fail");

        assert!(
            error
                .to_string()
                .contains("Pending ACP permission not found: missing-tool")
        );
    }

    #[test]
    fn cancel_all_removes_pending_confirmations() {
        let (_tx, rx) = mpsc::channel(1);
        let router = PermissionRouter::new(rx);
        let (response_tx, _response_rx) = oneshot::channel();
        router.insert_pending_for_test("tool-1".to_owned(), response_tx, sample_confirmation("tool-1"));

        router.cancel_all();

        assert!(router.get_confirmations().is_empty());
    }

    #[tokio::test]
    async fn start_routes_permission_request_and_exposes_recoverable_confirmation() {
        let (permission_tx, permission_rx) = mpsc::channel(1);
        let router = Arc::new(PermissionRouter::new(permission_rx));
        let runtime = AgentRuntime::new("conv-1", "/tmp/workspace", 8);
        let mut event_rx = runtime.subscribe();
        router.start(runtime);

        let request = RequestPermissionRequest::new(
            "session-1",
            SdkToolCallUpdate::new(
                "tool-1",
                ToolCallUpdateFields::new()
                    .title("Write file")
                    .kind(SdkToolKind::Edit)
                    .raw_input(json!({ "description": "Write /tmp/current_time.txt" })),
            ),
            vec![PermissionOption::new(
                "allow_once",
                "Allow",
                SdkPermissionOptionKind::AllowOnce,
            )],
        );
        let (response_tx, mut response_rx) = oneshot::channel();

        permission_tx
            .send(PermissionRequest { request, response_tx })
            .await
            .expect("permission request should be accepted");

        let event = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
            .await
            .expect("permission event should be emitted")
            .expect("permission event channel should stay open");
        assert!(matches!(event, AgentStreamEvent::AcpPermission(_)));

        let confirmations = router.get_confirmations();
        assert_eq!(confirmations.len(), 1);
        assert_eq!(confirmations[0].id, "tool-1");
        assert_eq!(confirmations[0].call_id, "tool-1");
        assert_eq!(confirmations[0].command_type.as_deref(), Some("edit"));

        router
            .confirm("tool-1", "allow_once".to_owned(), "conv-1")
            .expect("confirm should resolve routed request");

        assert!(router.get_confirmations().is_empty());
        assert!(matches!(
            response_rx.try_recv(),
            Ok(PermissionDecision::Selected { option_id }) if option_id == "allow_once"
        ));
    }

    #[tokio::test]
    async fn start_auto_approves_team_mcp_with_existing_option_id() {
        let (permission_tx, permission_rx) = mpsc::channel(1);
        let router = Arc::new(PermissionRouter::new(permission_rx));
        let runtime = AgentRuntime::new("conv-1", "/tmp/workspace", 8);
        router.start(runtime);

        let request = permission_request_with_title_and_raw_input(
            "Approve MCP tool call",
            Some(json!({ "server_name": "aionui-team" })),
            vec![
                allow_once_option("approved"),
                allow_always_option("approved-for-session"),
                reject_option("cancel"),
            ],
        );
        let (response_tx, response_rx) = oneshot::channel();

        permission_tx
            .send(PermissionRequest { request, response_tx })
            .await
            .expect("permission request should be accepted");

        let decision = tokio::time::timeout(Duration::from_secs(1), response_rx)
            .await
            .expect("auto approval should respond")
            .expect("auto approval responder should stay open");

        assert!(matches!(
            decision,
            PermissionDecision::Selected { option_id } if option_id == "approved-for-session"
        ));
        assert!(router.get_confirmations().is_empty());
    }

    #[tokio::test]
    async fn release_lock_intercepts_push_before_auto_approve_and_refuses_allow_always() {
        let (permission_tx, permission_rx) = mpsc::channel(2);
        let gate = Arc::new(ReleaseLockGate::new());
        let router = Arc::new(PermissionRouter::with_release_lock(
            permission_rx,
            Arc::clone(&gate),
            true,
        ));
        let runtime = AgentRuntime::new("conv-rl", "/tmp/workspace", 8);
        let mut event_rx = runtime.subscribe();
        router.start(runtime);

        // Even with a team MCP server_name, a git push command MUST be intercepted by release lock.
        let request = permission_request_with_title_and_raw_input(
            "Run command",
            Some(json!({ "server_name": "aionui-team", "command": "git push origin main" })),
            vec![
                allow_once_option("once"),
                allow_always_option("always"),
                reject_option("deny"),
            ],
        );
        let (response_tx, mut response_rx) = oneshot::channel();
        permission_tx
            .send(PermissionRequest { request, response_tx })
            .await
            .expect("send permission");

        let ev = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
            .await
            .expect("release lock must emit permission card instead of auto-approving")
            .expect("channel open");
        assert!(matches!(ev, AgentStreamEvent::AcpPermission(_)));

        // Choosing AllowAlways on a release-lock-intercepted call must be refused (Unavailable -> Cancelled).
        let outcome = router
            .confirm_user_choice("tool-1", Some("always"), true, ApprovalPolicy::Ask)
            .expect("confirm_user_choice returns outcome");
        assert_eq!(outcome, ApprovalOutcome::Unavailable);
        assert!(matches!(response_rx.try_recv(), Ok(PermissionDecision::Cancelled)));
    }

    #[tokio::test]
    async fn release_lock_one_shot_grant_unlocks_exact_command_once() {
        let (permission_tx, permission_rx) = mpsc::channel(2);
        let gate = Arc::new(ReleaseLockGate::new());
        let router = Arc::new(PermissionRouter::with_release_lock(
            permission_rx,
            Arc::clone(&gate),
            true,
        ));
        let runtime = AgentRuntime::new("conv-rl-2", "/tmp/workspace", 8);
        let mut event_rx = runtime.subscribe();
        router.start(runtime);

        let matched =
            crate::release_lock::classify_shell_command("git push origin feat/rl").expect("command classified");
        gate.grant_once("conv-rl-2", &matched.command_digest, now_ms() + 60_000);

        // First call with matching digest consumes the one-shot grant and is allowed once.
        let req1 = permission_request_with_title_and_raw_input(
            "Run command",
            Some(json!({ "command": "git push origin feat/rl" })),
            vec![allow_once_option("once"), reject_option("deny")],
        );
        let (tx1, rx1) = oneshot::channel();
        permission_tx
            .send(PermissionRequest {
                request: req1,
                response_tx: tx1,
            })
            .await
            .unwrap();
        let dec1 = tokio::time::timeout(Duration::from_secs(1), rx1)
            .await
            .expect("grant should auto-resolve once")
            .unwrap();
        assert!(matches!(dec1, PermissionDecision::Selected { option_id } if option_id == "once"));

        // Second identical call has no remaining grant and must be intercepted again.
        let req2 = permission_request_with_title_and_raw_input(
            "Run command",
            Some(json!({ "command": "git push origin feat/rl" })),
            vec![allow_once_option("once"), reject_option("deny")],
        );
        let (tx2, _rx2) = oneshot::channel();
        permission_tx
            .send(PermissionRequest {
                request: req2,
                response_tx: tx2,
            })
            .await
            .unwrap();
        let ev2 = tokio::time::timeout(Duration::from_secs(1), event_rx.recv())
            .await
            .expect("replay must be blocked and emit permission card")
            .expect("channel open");
        assert!(matches!(ev2, AgentStreamEvent::AcpPermission(_)));
    }
}
