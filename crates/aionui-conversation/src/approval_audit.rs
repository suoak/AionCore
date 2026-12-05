//! Host-only approval audit events and projection.
//! `approval/asked` + `approval/decided`.
//!
//! These events never enter the model transcript. The grant itself is the
//! derived tool result plus the current policy snapshot.

use aionui_ai_agent::shared_kernel::{ApprovalOutcome, ApprovalPolicy};
use serde_json::json;

use crate::stream_persistence::{CanonicalEventJournal, CanonicalJournalEvent, canonical_event_id};

pub(crate) const KIND_APPROVAL_ASKED: &str = "ApprovalAsked";
pub(crate) const KIND_APPROVAL_DECIDED: &str = "ApprovalDecided";
pub(crate) const KIND_APPROVAL_POLICY: &str = "ApprovalPolicy";

pub(crate) fn fold_approval_policy(events: &[CanonicalJournalEvent]) -> ApprovalPolicy {
    events
        .iter()
        .rev()
        .find(|event| event.kind == KIND_APPROVAL_POLICY)
        .and_then(|event| {
            event
                .payload
                .pointer("/data/policy")
                .or_else(|| event.payload.pointer("/policy"))
                .and_then(serde_json::Value::as_str)
                .and_then(ApprovalPolicy::parse)
        })
        .unwrap_or(ApprovalPolicy::Ask)
}

pub(crate) async fn append_approval_asked(
    journal: &CanonicalEventJournal,
    user_id: &str,
    conversation_id: &str,
    request_id: &str,
    call_id: &str,
    tool_name: Option<&str>,
) -> Result<CanonicalJournalEvent, std::io::Error> {
    let payload = json!({
        "type": "approval_asked",
        "data": {
            "request_id": request_id,
            "call_id": call_id,
            "tool_name": tool_name,
        }
    });
    let seed = format!("approval_asked:{conversation_id}:{request_id}");
    let event_id = canonical_event_id(&seed, &payload);
    journal
        .append(
            user_id,
            conversation_id,
            event_id,
            KIND_APPROVAL_ASKED.to_owned(),
            payload,
        )
        .await
}

pub(crate) async fn append_approval_decided(
    journal: &CanonicalEventJournal,
    user_id: &str,
    conversation_id: &str,
    request_id: &str,
    call_id: &str,
    outcome: ApprovalOutcome,
) -> Result<CanonicalJournalEvent, std::io::Error> {
    let payload = json!({
        "type": "approval_decided",
        "data": {
            "request_id": request_id,
            "call_id": call_id,
            "outcome": outcome.as_str(),
        }
    });
    let seed = format!(
        "approval_decided:{conversation_id}:{request_id}:{outcome}",
        outcome = outcome.as_str()
    );
    let event_id = canonical_event_id(&seed, &payload);
    journal
        .append(
            user_id,
            conversation_id,
            event_id,
            KIND_APPROVAL_DECIDED.to_owned(),
            payload,
        )
        .await
}

/// Journal the session approval policy. Production callers arrive from
/// `set_host_policy`; tests already write this event to exercise `never`.
pub(crate) async fn append_approval_policy(
    journal: &CanonicalEventJournal,
    user_id: &str,
    conversation_id: &str,
    policy: ApprovalPolicy,
) -> Result<CanonicalJournalEvent, std::io::Error> {
    let payload = json!({
        "type": "approval_policy",
        "data": { "policy": policy.as_str() }
    });
    let seed = format!("approval_policy:{conversation_id}:{}", policy.as_str());
    let event_id = canonical_event_id(&seed, &payload);
    journal
        .append(
            user_id,
            conversation_id,
            event_id,
            KIND_APPROVAL_POLICY.to_owned(),
            payload,
        )
        .await
}

pub(crate) fn picked_option_id(data: &serde_json::Value) -> Option<String> {
    match data {
        serde_json::Value::String(value) => Some(value.clone()),
        serde_json::Value::Object(map) => map
            .get("option_id")
            .or_else(|| map.get("optionId"))
            .or_else(|| map.get("value"))
            .and_then(|value| value.as_str())
            .map(ToOwned::to_owned),
        _ => None,
    }
}

/// Translate a native aionrs choice to the shared decision vocabulary.
///
/// aionrs advertises `proceed_once` / `proceed_always` / `cancel`; the shared
/// resolver speaks `allow` / `allow_always` / `reject`. Returns the shared pick
/// and whether a grant is remembered ("always").
///
/// - `proceed_once` → `allow`, once, even if the client also set the flag.
/// - `proceed_always` → `allow_always`, always.
/// - `cancel` → `reject`.
///
/// A native grant only counts when it matches an option the live card offered
/// and the answer is unambiguous (`option_id`, when present, agrees with
/// `value`). Anything else passes through unchanged, so unknown values still
/// fail closed in the resolver; the legacy flag only widens an explicit
/// `allow`, never another pick.
pub(crate) fn aionrs_confirmation_choice(
    data: &serde_json::Value,
    pending: Option<&aionui_common::Confirmation>,
    always_allow: bool,
) -> (Option<String>, bool) {
    const ONCE: &str = "proceed_once";
    const ALWAYS: &str = "proceed_always";
    const CANCEL: &str = "cancel";
    let picked = picked_option_id(data);
    let native_value = data.get("value").and_then(serde_json::Value::as_str);
    let native = [ONCE, ALWAYS, CANCEL]
        .into_iter()
        .find(|choice| picked.as_deref() == Some(*choice) || native_value == Some(*choice));
    let Some(choice) = native else {
        let always = match picked.as_deref() {
            Some("allow_always") => true,
            Some("allow") => always_allow,
            _ => false,
        };
        return (picked, always);
    };
    if choice == CANCEL {
        return (Some("reject".to_owned()), false);
    }
    let offered = pending.is_some_and(|item| {
        item.questions.is_none()
            && item.title.as_deref() != Some("AskUserQuestion")
            && item.options.iter().any(|option| option.value.as_str() == Some(choice))
    });
    let consistent = picked.as_deref() == Some(choice) && native_value == Some(choice);
    if !(offered && consistent) {
        return (None, false);
    }
    if choice == ALWAYS {
        (Some("allow_always".to_owned()), true)
    } else {
        (Some("allow".to_owned()), false)
    }
}

pub(crate) fn extract_permission_call_id(kind: &str, payload: &serde_json::Value) -> Option<String> {
    if !matches!(kind, "Permission" | "AcpPermission") {
        return None;
    }
    let candidates = [
        payload.pointer("/call_id"),
        payload.pointer("/data/call_id"),
        payload.pointer("/tool_call/tool_call_id"),
        payload.pointer("/data/tool_call/tool_call_id"),
        payload.pointer("/id"),
        payload.pointer("/data/id"),
    ];
    for candidate in candidates {
        if let Some(id) = candidate
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty())
        {
            return Some(id.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(sequence: u64, kind: &str, payload: serde_json::Value) -> CanonicalJournalEvent {
        CanonicalJournalEvent {
            schema_version: 1,
            runtime_epoch: "test-runtime".into(),
            event_id: format!("event-{sequence}"),
            conversation_id: "conv".into(),
            sequence,
            timestamp: sequence as i64,
            kind: kind.into(),
            payload,
        }
    }

    #[test]
    fn default_policy_is_ask() {
        assert_eq!(fold_approval_policy(&[]), ApprovalPolicy::Ask);
    }

    #[test]
    fn last_policy_event_wins() {
        let events = vec![
            event(1, KIND_APPROVAL_POLICY, json!({"data":{"policy":"never"}})),
            event(2, KIND_APPROVAL_POLICY, json!({"data":{"policy":"ask"}})),
        ];
        assert_eq!(fold_approval_policy(&events), ApprovalPolicy::Ask);
        let never = vec![event(1, KIND_APPROVAL_POLICY, json!({"data":{"policy":"never"}}))];
        assert_eq!(fold_approval_policy(&never), ApprovalPolicy::Never);
    }

    #[test]
    fn unknown_policy_falls_back_to_ask() {
        let events = vec![event(1, KIND_APPROVAL_POLICY, json!({"data":{"policy":"maybe"}}))];
        assert_eq!(fold_approval_policy(&events), ApprovalPolicy::Ask);
    }

    #[test]
    fn native_once_needs_an_exact_live_choice_and_never_becomes_always() {
        use aionui_ai_agent::shared_kernel::{ApprovalAskKind, resolve_approval_outcome};

        let mut pending = aionui_common::Confirmation {
            id: "request".into(),
            call_id: "call".into(),
            title: None,
            action: Some("Write".into()),
            description: String::new(),
            command_type: None,
            options: vec![aionui_common::ConfirmationOption {
                label: "Allow once".into(),
                value: json!("proceed_once"),
                params: None,
            }],
            questions: None,
        };
        let answer = json!({"value":"proceed_once"});
        let (pick, always) = aionrs_confirmation_choice(&answer, Some(&pending), true);
        assert_eq!(pick.as_deref(), Some("allow"));
        assert!(!always);
        assert_eq!(
            resolve_approval_outcome(
                ApprovalPolicy::Ask,
                pick.as_deref(),
                always,
                ApprovalAskKind::Permission
            ),
            ApprovalOutcome::AllowedOnce
        );
        assert_eq!(
            resolve_approval_outcome(
                ApprovalPolicy::Never,
                pick.as_deref(),
                always,
                ApprovalAskKind::Permission
            ),
            ApprovalOutcome::Rejected
        );
        assert_eq!(aionrs_confirmation_choice(&answer, None, true), (None, false));
        assert_eq!(
            aionrs_confirmation_choice(
                &json!({"option_id":"unknown","value":"proceed_once"}),
                Some(&pending),
                true
            ),
            (None, false)
        );
        assert_eq!(
            aionrs_confirmation_choice(&json!("proceed_once"), Some(&pending), true),
            (None, false)
        );
        pending.options.clear();
        assert_eq!(aionrs_confirmation_choice(&answer, Some(&pending), true), (None, false));
        assert_eq!(
            aionrs_confirmation_choice(&json!({"value":"cancel"}), Some(&pending), false),
            (Some("reject".into()), false)
        );
    }

    fn aionrs_card() -> aionui_common::Confirmation {
        let option = |label: &str, value: &str| aionui_common::ConfirmationOption {
            label: label.into(),
            value: json!(value),
            params: None,
        };
        aionui_common::Confirmation {
            id: "request".into(),
            call_id: "call".into(),
            title: Some("exec wants to use: ExecCommand".into()),
            action: Some("ExecCommand".into()),
            description: String::new(),
            command_type: Some("exec".into()),
            options: vec![
                option("messages.confirmation.yesAllowOnce", "proceed_once"),
                option("messages.confirmation.yesAllowAlways", "proceed_always"),
                option("messages.confirmation.no", "cancel"),
            ],
            questions: None,
        }
    }

    fn outcome_of(pick: &(Option<String>, bool)) -> ApprovalOutcome {
        aionui_ai_agent::shared_kernel::resolve_approval_outcome(
            ApprovalPolicy::Ask,
            pick.0.as_deref(),
            pick.1,
            aionui_ai_agent::shared_kernel::ApprovalAskKind::Permission,
        )
    }

    #[test]
    fn aionrs_allow_once_grants_once() {
        let card = aionrs_card();
        // What the desktop card sends for "Yes, allow once".
        let pick = aionrs_confirmation_choice(&json!({"value":"proceed_once"}), Some(&card), false);
        assert_eq!(pick, (Some("allow".into()), false));
        assert_eq!(outcome_of(&pick), ApprovalOutcome::AllowedOnce);
    }

    #[test]
    fn aionrs_allow_always_grants_and_remembers() {
        let card = aionrs_card();
        // Desktop sends the legacy flag too; the native choice alone is enough.
        for flag in [true, false] {
            let pick = aionrs_confirmation_choice(&json!({"value":"proceed_always"}), Some(&card), flag);
            assert_eq!(pick, (Some("allow_always".into()), true));
            assert_eq!(outcome_of(&pick), ApprovalOutcome::AllowedOnce);
        }
    }

    #[test]
    fn aionrs_cancel_rejects_even_with_the_flag() {
        let card = aionrs_card();
        let pick = aionrs_confirmation_choice(&json!({"value":"cancel"}), Some(&card), true);
        assert_eq!(pick, (Some("reject".into()), false));
        assert_eq!(outcome_of(&pick), ApprovalOutcome::Rejected);
    }

    #[test]
    fn aionrs_unknown_or_unoffered_choices_fail_closed() {
        let card = aionrs_card();
        for (answer, flag) in [
            (json!({"value":"yes"}), true),
            (json!({"value":"yes"}), false),
            (json!({"value":""}), true),
            (json!({}), true),
            (json!(null), true),
            (json!({"option_id":"proceed_always","value":"proceed_once"}), true),
        ] {
            let pick = aionrs_confirmation_choice(&answer, Some(&card), flag);
            assert!(!outcome_of(&pick).grants(), "{answer} (flag {flag}) must not grant");
        }
        // A native grant the live card did not offer, or with no live card.
        let mut once_only = aionrs_card();
        once_only
            .options
            .retain(|option| option.value != json!("proceed_always"));
        let pick = aionrs_confirmation_choice(&json!({"value":"proceed_always"}), Some(&once_only), true);
        assert!(!outcome_of(&pick).grants());
        assert_eq!(
            aionrs_confirmation_choice(&json!({"value":"proceed_always"}), None, true),
            (None, false)
        );
    }

    #[test]
    fn shared_vocabulary_still_works_for_aionrs() {
        let card = aionrs_card();
        let allow = aionrs_confirmation_choice(&json!({"value":"allow"}), Some(&card), false);
        assert_eq!(allow, (Some("allow".into()), false));
        assert_eq!(outcome_of(&allow), ApprovalOutcome::AllowedOnce);
        let always = aionrs_confirmation_choice(&json!({"value":"allow_always"}), Some(&card), false);
        assert_eq!(always, (Some("allow_always".into()), true));
        assert_eq!(outcome_of(&always), ApprovalOutcome::AllowedOnce);
        let reject = aionrs_confirmation_choice(&json!("reject"), Some(&card), true);
        assert_eq!(reject, (Some("reject".into()), false));
        assert_eq!(outcome_of(&reject), ApprovalOutcome::Rejected);
    }

    #[test]
    fn permission_call_id_reads_known_shapes() {
        assert_eq!(
            extract_permission_call_id("AcpPermission", &json!({"tool_call":{"tool_call_id":"c1"}})).as_deref(),
            Some("c1")
        );
        assert_eq!(
            extract_permission_call_id("Permission", &json!({"call_id":"c2"})).as_deref(),
            Some("c2")
        );
        assert!(extract_permission_call_id("Text", &json!({"call_id":"nope"})).is_none());
    }

    #[tokio::test]
    async fn asked_and_decided_are_durable_and_paired() {
        let root = tempfile::tempdir().unwrap();
        let journal = CanonicalEventJournal::new(root.path().to_path_buf());
        append_approval_asked(&journal, "user", "conv", "req-1", "call-1", Some("Bash"))
            .await
            .unwrap();
        append_approval_decided(
            &journal,
            "user",
            "conv",
            "req-1",
            "call-1",
            ApprovalOutcome::Unavailable,
        )
        .await
        .unwrap();
        let events = journal.replay("user", "conv").await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, KIND_APPROVAL_ASKED);
        assert_eq!(events[1].kind, KIND_APPROVAL_DECIDED);
        assert_eq!(events[1].payload["data"]["outcome"], "unavailable");
    }
}
