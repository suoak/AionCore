use std::sync::Arc;

use aionui_ai_agent::{
    AgentStreamEvent,
    protocol::events::{FinishEventData, TextEventData},
};
use aionui_common::now_ms;
use aionui_conversation::stream_relay::StreamRelay;
use aionui_db::{IConversationRepository, SqliteConversationRepository, init_database_memory, models::ConversationRow};
use aionui_realtime::BroadcastEventBus;
use serde_json::{Value, json};
use tokio::sync::broadcast;

const USER: &str = "system_default_user";

async fn setup(conversation_type: &str) -> (Arc<SqliteConversationRepository>, aionui_db::Database) {
    let db = init_database_memory().await.unwrap();
    let repo = Arc::new(SqliteConversationRepository::new(db.pool().clone()));
    let now = now_ms();
    repo.create(&ConversationRow {
        id: "conv-aionrs".into(),
        user_id: USER.into(),
        name: "aionrs usage".into(),
        r#type: conversation_type.into(),
        extra: json!({ "backend": "aionrs", "workspace": "/project" }).to_string(),
        model: None,
        status: Some("running".into()),
        source: Some("aionui".into()),
        channel_chat_id: None,
        pinned: false,
        pinned_at: None,
        created_at: now,
        updated_at: now,
        project_id: None,
        folder_id: None,
        name_source: None,
    })
    .await
    .unwrap();
    (repo, db)
}

async fn run_turn(repo: Arc<SqliteConversationRepository>, turn: &str, events: Vec<AgentStreamEvent>) {
    let bus = Arc::new(BroadcastEventBus::new(64));
    let (tx, _) = broadcast::channel(64);
    let relay = StreamRelay::new(
        "conv-aionrs".into(),
        format!("asst-{turn}"),
        turn.into(),
        USER.into(),
        repo,
        bus,
    );
    let rx = tx.subscribe();
    for event in events {
        tx.send(event).unwrap();
    }
    tx.send(AgentStreamEvent::Finish(FinishEventData::default())).unwrap();
    relay.consume(rx).await;
}

async fn extra(repo: &SqliteConversationRepository) -> Value {
    let row = repo.get(USER, "conv-aionrs").await.unwrap().unwrap();
    serde_json::from_str(&row.extra).unwrap()
}

/// Frame shaped exactly like `AionrsAgentManager::complete_successful_turn`.
fn aionrs_usage_frame(used: u64, size: u64, input: u64, output: u64) -> AgentStreamEvent {
    AgentStreamEvent::AcpContextUsage(json!({
        "used": used,
        "size": size,
        "_meta": { "total_tokens": used, "input_tokens": input, "output_tokens": output },
    }))
}

#[tokio::test]
async fn aionrs_turn_with_provider_usage_persists_usage() {
    let (repo, _db) = setup("aionrs").await;

    run_turn(
        repo.clone(),
        "turn-1",
        vec![
            AgentStreamEvent::Text(TextEventData { content: "hi".into() }),
            aionrs_usage_frame(150, 0, 120, 30),
        ],
    )
    .await;

    let stored = extra(&repo).await;
    assert_eq!(stored["context_usage"]["used"], 150);
    assert_eq!(stored["context_usage"]["size"], 0);
    assert_eq!(stored["context_usage"]["_meta"]["input_tokens"], 120);
    assert_eq!(stored["context_usage"]["_meta"]["output_tokens"], 30);
    // Unrelated extra keys survive the write.
    assert_eq!(stored["workspace"], "/project");

    let loaded = aionui_conversation::load_aionrs_context_usage(repo.as_ref(), USER, "conv-aionrs")
        .await
        .unwrap()
        .expect("persisted aionrs usage is readable");
    assert_eq!(loaded["used"], 150);

    // A later frame that reports a window (model-aware compaction) stores it;
    // a subsequent unknown-window frame keeps it.
    run_turn(
        repo.clone(),
        "turn-2",
        vec![aionrs_usage_frame(90_000, 128_000, 89_000, 1_000)],
    )
    .await;
    run_turn(
        repo.clone(),
        "turn-3",
        vec![aionrs_usage_frame(95_000, 0, 94_000, 1_000)],
    )
    .await;
    let stored = extra(&repo).await;
    assert_eq!(stored["context_usage"]["used"], 95_000);
    assert_eq!(stored["context_usage"]["size"], 128_000);
}

#[tokio::test]
async fn aionrs_turn_without_usage_leaves_usage_unset() {
    let (repo, _db) = setup("aionrs").await;

    // aionrs emits no AcpContextUsage frame when the provider omitted usage.
    run_turn(
        repo.clone(),
        "turn-1",
        vec![AgentStreamEvent::Text(TextEventData { content: "hi".into() })],
    )
    .await;
    assert!(extra(&repo).await.get("context_usage").is_none());
    assert!(
        aionui_conversation::load_aionrs_context_usage(repo.as_ref(), USER, "conv-aionrs")
            .await
            .unwrap()
            .is_none()
    );

    // A zero-usage frame is not a real reading either.
    run_turn(repo.clone(), "turn-2", vec![aionrs_usage_frame(0, 0, 0, 0)]).await;
    assert!(extra(&repo).await.get("context_usage").is_none());

    // Once a real reading exists, a later turn without usage keeps it untouched.
    run_turn(repo.clone(), "turn-3", vec![aionrs_usage_frame(150, 0, 120, 30)]).await;
    run_turn(repo.clone(), "turn-4", vec![]).await;
    assert_eq!(extra(&repo).await["context_usage"]["used"], 150);
}

#[tokio::test]
async fn non_aionrs_conversation_extra_is_not_touched() {
    let (repo, _db) = setup("acp").await;
    run_turn(repo.clone(), "turn-1", vec![aionrs_usage_frame(150, 0, 120, 30)]).await;
    assert!(extra(&repo).await.get("context_usage").is_none());
}
