//! Batch 4 PR-10: copy-only external reply drafts for a task.
//!
//! - `GET /api/task-sessions/{id}/reply-drafts` lists the task's drafts.
//! - `POST /api/task-sessions/{id}/reply-drafts` saves a draft.
//! - `DELETE /api/task-sessions/{id}/reply-drafts/{draft_id}` removes one.
//!
//! Drafts are stored in the existing `task_sessions.delivery_json` under the
//! reserved key `reply_draft` (`{ drafts: [...] }`, no migration). They are
//! strictly copy-only: nothing here sends email, chat, or Issue comments, and
//! there is no send endpoint.
//!
//! Tone: the user's own earlier writing in WorkMate (their task comments and
//! their own chat messages, always filtered by the same `user_id`) is used as
//! tone samples. With enough samples and a body the user did not write
//! themselves, light formatting is aligned to those samples and the requested
//! tone; otherwise the body is kept and marked `未按语气改写`. A body flagged
//! `edited` is the user's own text and is never rewritten.

use aionui_api_types::{
    CopyOnlyReplyDraft, CopyOnlyReplyDraftListResponse, CreateCopyOnlyReplyDraftRequest, ReplyDraftTone,
};
use aionui_common::{generate_id, now_ms};
use serde_json::{Map, Value, json};

use crate::error::ConversationError;
use crate::service::ConversationService;

pub const REPLY_DRAFT_KEY: &str = "reply_draft";
pub const REPLY_DRAFT_BODY_MAX_CHARS: usize = 32 * 1024;
const RECIPIENT_MAX_CHARS: usize = 320;
const SUBJECT_MAX_CHARS: usize = 500;
const CONTEXT_MAX_CHARS: usize = 8 * 1024;
const MAX_DRAFTS_PER_TASK: usize = 50;
const SAMPLE_LIMIT: i64 = 40;
/// Fewer own samples than this → not rewritten to the user's tone.
pub const MIN_TONE_SAMPLES: usize = 3;
pub const TONE_NOT_MATCHED_NOTE: &str = "未按语气改写";

/// Serializes read-modify-write of `delivery_json` for draft changes.
static REPLY_DRAFT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn optional_text(value: Option<String>, max: usize, what: &str) -> Result<Option<String>, ConversationError> {
    let Some(value) = value else { return Ok(None) };
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    if value.chars().count() > max {
        return Err(ConversationError::bad_request(format!(
            "A reply draft {what} is limited to {max} characters"
        )));
    }
    Ok(Some(value.to_owned()))
}

fn stored_drafts(delivery: &Map<String, Value>) -> Vec<CopyOnlyReplyDraft> {
    delivery
        .get(REPLY_DRAFT_KEY)
        .and_then(|value| value.get("drafts"))
        .and_then(|drafts| serde_json::from_value::<Vec<CopyOnlyReplyDraft>>(drafts.clone()).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|mut draft| {
            draft.copy_only = true;
            draft
        })
        .collect()
}

fn write_drafts(delivery: &mut Map<String, Value>, drafts: &[CopyOnlyReplyDraft]) {
    if drafts.is_empty() {
        delivery.remove(REPLY_DRAFT_KEY);
        return;
    }
    let latest = drafts.last().expect("non-empty");
    // Mirror the newest draft at the top level (design: `reply_draft{body,
    // voice_source, edited, copied_at}`) and keep the full list in `drafts`.
    delivery.insert(
        REPLY_DRAFT_KEY.into(),
        json!({
            "id": latest.id,
            "body": latest.body,
            "voice_source": latest.voice_source,
            "edited": latest.edited,
            "copied_at": latest.copied_at,
            "copy_only": true,
            "drafts": drafts,
        }),
    );
}

fn message_text(raw: &str) -> Option<String> {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => map.get("content").and_then(Value::as_str).map(str::to_owned),
        Ok(Value::String(text)) => Some(text),
        _ => Some(raw.to_owned()),
    }
}

fn is_emoji(c: char) -> bool {
    matches!(c as u32, 0x1F300..=0x1FAFF | 0x2600..=0x27BF)
}

struct ToneProfile {
    samples: usize,
    comments: usize,
    messages: usize,
    uses_emoji: bool,
    uses_exclamation: bool,
}

fn profile_of(samples: &[String], comments: usize, messages: usize) -> ToneProfile {
    let n = samples.len().max(1) as f32;
    let emoji = samples.iter().filter(|s| s.chars().any(is_emoji)).count() as f32 / n;
    let excl = samples.iter().filter(|s| s.contains(['!', '！'])).count() as f32 / n;
    ToneProfile {
        samples: samples.len(),
        comments,
        messages,
        uses_emoji: emoji >= 0.3,
        uses_exclamation: excl >= 0.3,
    }
}

fn tidy_lines(body: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in body.trim().lines() {
        let line = line.trim_end();
        if line.trim().is_empty() && out.last().is_some_and(|prev| prev.is_empty()) {
            continue;
        }
        out.push(if line.trim().is_empty() {
            String::new()
        } else {
            line.to_owned()
        });
    }
    out.join("\n").trim().to_owned()
}

/// Align formatting (never facts) to the requested tone and the samples.
fn apply_tone(body: &str, tone: ReplyDraftTone, profile: &ToneProfile) -> String {
    let mut text = tidy_lines(body);
    let formal = tone == ReplyDraftTone::Formal;
    if formal || !profile.uses_emoji {
        text = text.chars().filter(|c| !is_emoji(*c)).collect();
    }
    if formal || (tone != ReplyDraftTone::Warm && !profile.uses_exclamation) {
        text = text.replace('!', ".").replace('！', "。");
        while text.contains("..") {
            text = text.replace("..", ".");
        }
    }
    if tone == ReplyDraftTone::Concise {
        text = text
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect::<Vec<_>>()
            .join("\n");
    }
    tidy_lines(&text)
}

impl ConversationService {
    async fn require_task(&self, user_id: &str, id: &str) -> Result<(), ConversationError> {
        self.task_board_repo()?
            .get_task_flow(user_id, id)
            .await?
            .map(|_| ())
            .ok_or_else(|| ConversationError::not_found_reason(format!("Task session '{id}' not found")))
    }

    /// `GET /api/task-sessions/{id}/reply-drafts`.
    pub async fn list_reply_drafts(
        &self,
        user_id: &str,
        id: &str,
    ) -> Result<CopyOnlyReplyDraftListResponse, ConversationError> {
        self.require_task(user_id, id).await?;
        let delivery = self.delivery_object(user_id, id).await?;
        Ok(CopyOnlyReplyDraftListResponse {
            drafts: stored_drafts(&delivery),
        })
    }

    /// `POST /api/task-sessions/{id}/reply-drafts`. Saves only; sends nothing.
    pub async fn create_reply_draft(
        &self,
        user_id: &str,
        id: &str,
        request: CreateCopyOnlyReplyDraftRequest,
    ) -> Result<CopyOnlyReplyDraft, ConversationError> {
        if request.copy_only == Some(false) {
            return Err(ConversationError::bad_request(
                "reply_draft_copy_only: reply drafts are copy-only and are never sent",
            ));
        }
        let body = request.body.trim();
        if body.is_empty() {
            return Err(ConversationError::bad_request("A reply draft needs a non-empty body"));
        }
        if body.chars().count() > REPLY_DRAFT_BODY_MAX_CHARS {
            return Err(ConversationError::bad_request(format!(
                "A reply draft body is limited to {REPLY_DRAFT_BODY_MAX_CHARS} characters"
            )));
        }
        let recipient = optional_text(request.recipient, RECIPIENT_MAX_CHARS, "recipient")?;
        let subject = optional_text(request.subject, SUBJECT_MAX_CHARS, "subject")?;
        let context_summary = optional_text(request.context_summary, CONTEXT_MAX_CHARS, "context summary")?;
        self.require_task(user_id, id).await?;

        let (comments, messages) = self
            .task_board_repo()?
            .list_user_tone_samples(user_id, SAMPLE_LIMIT)
            .await?;
        let comments: Vec<String> = comments.into_iter().filter(|s| !s.trim().is_empty()).collect();
        let messages: Vec<String> = messages
            .iter()
            .filter_map(|raw| message_text(raw))
            .filter(|s| !s.trim().is_empty())
            .collect();
        let mut samples = comments.clone();
        samples.extend(messages.iter().cloned());
        let profile = profile_of(&samples, comments.len(), messages.len());

        let enough = profile.samples >= MIN_TONE_SAMPLES;
        let (final_body, tone_matched) = if request.edited || !enough {
            (body.to_owned(), false)
        } else {
            (apply_tone(body, request.tone, &profile), true)
        };
        let draft = CopyOnlyReplyDraft {
            id: format!("rd_{}", generate_id()),
            copy_only: true,
            channel: request.channel,
            tone: request.tone,
            recipient,
            subject,
            body: if final_body.trim().is_empty() {
                body.to_owned()
            } else {
                final_body
            },
            context_summary,
            voice_source: enough.then(|| {
                format!(
                    "user_history:comments={},messages={}",
                    profile.comments, profile.messages
                )
            }),
            tone_matched,
            tone_note: (!tone_matched).then(|| TONE_NOT_MATCHED_NOTE.to_owned()),
            edited: request.edited,
            copied_at: None,
            created_at: now_ms(),
        };

        let _guard = REPLY_DRAFT_LOCK.lock().await;
        let mut delivery = self.delivery_object(user_id, id).await?;
        let mut drafts = stored_drafts(&delivery);
        if drafts.len() >= MAX_DRAFTS_PER_TASK {
            return Err(ConversationError::bad_request(format!(
                "A task keeps at most {MAX_DRAFTS_PER_TASK} reply drafts; delete one first"
            )));
        }
        drafts.push(draft.clone());
        write_drafts(&mut delivery, &drafts);
        self.write_delivery(user_id, id, delivery).await?;
        Ok(draft)
    }

    /// `DELETE /api/task-sessions/{id}/reply-drafts/{draft_id}`.
    pub async fn delete_reply_draft(
        &self,
        user_id: &str,
        id: &str,
        draft_id: &str,
    ) -> Result<CopyOnlyReplyDraft, ConversationError> {
        self.require_task(user_id, id).await?;
        let _guard = REPLY_DRAFT_LOCK.lock().await;
        let mut delivery = self.delivery_object(user_id, id).await?;
        let mut drafts = stored_drafts(&delivery);
        let index = drafts
            .iter()
            .position(|draft| draft.id == draft_id)
            .ok_or_else(|| ConversationError::not_found_reason(format!("Reply draft '{draft_id}' not found")))?;
        let removed = drafts.remove(index);
        write_drafts(&mut delivery, &drafts);
        self.write_delivery(user_id, id, delivery).await?;
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tone_alignment_changes_formatting_only() {
        let plain = profile_of(&["好的".into(), "收到，我看一下".into(), "明天给你".into()], 3, 0);
        assert_eq!(
            apply_tone("Done!  Ship it 🎉\n\n\nThanks!", ReplyDraftTone::Concise, &plain),
            "Done. Ship it\n\nThanks."
        );
        let warm_emoji = profile_of(&["好呀 🎉".into(), "太棒了 😄".into(), "收到 👍".into()], 3, 0);
        assert!(apply_tone("Ship it 🎉", ReplyDraftTone::Warm, &warm_emoji).contains('🎉'));
        assert!(!apply_tone("Ship it 🎉", ReplyDraftTone::Formal, &warm_emoji).contains('🎉'));
    }

    #[test]
    fn stored_drafts_are_always_copy_only() {
        let mut delivery = Map::new();
        delivery.insert(
            REPLY_DRAFT_KEY.into(),
            json!({ "drafts": [{ "id": "rd_1", "copy_only": false, "channel": "email", "tone": "formal",
                "body": "b", "tone_matched": false, "edited": true, "created_at": 1 }] }),
        );
        let drafts = stored_drafts(&delivery);
        assert_eq!(drafts.len(), 1);
        assert!(drafts[0].copy_only);
        assert_eq!(drafts[0].channel, aionui_api_types::ReplyDraftChannel::Email);
        write_drafts(&mut delivery, &[]);
        assert!(!delivery.contains_key(REPLY_DRAFT_KEY));
    }
}
