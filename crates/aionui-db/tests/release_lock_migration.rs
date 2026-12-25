//! Migration 089 tests: release_lock_events, approval_requests kind='release' + subject_digest,
//! and PolicyKey::ReleaseLock default-on semantics.
use aionui_db::{
    IApprovalRequestRepository, IReleaseLockRepository, NewApprovalRequest, NewReleaseLockEvent, PolicyKey, PolicySet,
    SqliteApprovalRequestRepository, SqliteReleaseLockRepository, init_database_memory,
};
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use sqlx::sqlite::SqlitePoolOptions;

static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

async fn run_migrations_up_to(pool: &SqlitePool, max_version: i64) {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS _sqlx_migrations (
            version BIGINT PRIMARY KEY,
            description TEXT NOT NULL,
            installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            success BOOLEAN NOT NULL,
            checksum BLOB NOT NULL,
            execution_time BIGINT NOT NULL
        )",
    )
    .execute(pool)
    .await
    .unwrap();

    for m in MIGRATOR.iter().filter(|m| m.version <= max_version) {
        let already: Option<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE version = ?")
            .bind(m.version)
            .fetch_optional(pool)
            .await
            .unwrap();
        if already.is_some() {
            continue;
        }
        sqlx::raw_sql(&m.sql).execute(pool).await.unwrap();
        sqlx::query(
            "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
             VALUES (?, ?, 1, ?, 0)",
        )
        .bind(m.version)
        .bind(m.description.as_ref())
        .bind(m.checksum.as_ref())
        .execute(pool)
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn migration_089_preserves_existing_approval_requests_and_adds_release_kind() {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    sqlx::query("PRAGMA foreign_keys = ON").execute(&pool).await.unwrap();

    // Bring DB up to 088 (before release lock).
    run_migrations_up_to(&pool, 88).await;

    // Seed a user, conversation, task_session, and an existing plan approval_request.
    sqlx::query(
        "INSERT INTO users (id, username, password_hash, created_at, updated_at) VALUES ('u1', 'alice', 'h', 1, 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO task_sessions (id, user_id, title, mode, objective, acceptance_criteria, status, agent_type, created_at, updated_at)
         VALUES ('t1', 'u1', 'Ship', 'plan', 'Ship it', '[]', 'waiting_approval', 'codex', 1, 1)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO approval_requests (id, user_id, task_session_id, kind, digest, status, requested_at, expires_at)
         VALUES ('ar-old', 'u1', 't1', 'plan', 'deadbeef', 'pending', 100, 999999)",
    )
    .execute(&pool)
    .await
    .unwrap();

    // Now apply migration 089.
    run_migrations_up_to(&pool, 89).await;

    let ar_repo = SqliteApprovalRequestRepository::new(pool.clone());
    let old = ar_repo
        .get("u1", "ar-old")
        .await
        .unwrap()
        .expect("existing row preserved");
    assert_eq!(old.kind, "plan");
    assert_eq!(old.digest, "deadbeef");
    assert_eq!(old.subject_digest, None);

    // Insert a new release approval request with subject_digest.
    ar_repo
        .create(&NewApprovalRequest {
            id: "ar-rel",
            user_id: "u1",
            task_session_id: "t1",
            kind: "release",
            digest: "0123456789abcdef0123456789abcdef",
            subject_digest: Some("sha256:cmd-digest"),
            requested_at: 200,
            expires_at: 999999,
            ..Default::default()
        })
        .await
        .unwrap();
    let rel = ar_repo.get("u1", "ar-rel").await.unwrap().expect("release row stored");
    assert_eq!(rel.kind, "release");
    assert_eq!(rel.subject_digest.as_deref(), Some("sha256:cmd-digest"));
}

#[tokio::test]
async fn release_lock_events_repo_redacts_secrets_and_tracks_decisions() {
    let db = init_database_memory().await.unwrap();
    let repo = SqliteReleaseLockRepository::new(db.pool().clone());

    let inserted = repo
        .insert(&NewReleaseLockEvent {
            id: "rle-1",
            user_id: "u1",
            conversation_id: "conv-1",
            task_session_id: Some("task-1"),
            team_id: None,
            backend: "acp",
            action_kind: "push",
            command_digest: "abc123",
            matched_rule: "git_push --token=ghp_1234567890abcdef1234567890abcdef",
            decision: "blocked",
            approval_request_id: Some("ar-1"),
            user_message_id: None,
            created_at: 1000,
            decided_at: None,
        })
        .await
        .unwrap();

    assert!(!inserted.matched_rule.contains("ghp_1234567890"));
    assert!(repo.has_pending_block_for_task("u1", "task-1").await.unwrap());

    assert!(
        repo.update_decision("u1", "rle-1", "allowed_by_user", 2000)
            .await
            .unwrap()
    );
    assert!(!repo.has_pending_block_for_task("u1", "task-1").await.unwrap());

    let by_ar = repo.find_by_approval_request("u1", "ar-1").await.unwrap().unwrap();
    assert_eq!(by_ar.decision, "allowed_by_user");
    assert_eq!(by_ar.decided_at, Some(2000));
}

#[test]
fn release_lock_policy_defaults_to_enabled() {
    let set = PolicySet::default();
    assert!(set.release_lock);
    assert_eq!(PolicyKey::parse("release_lock"), Some(PolicyKey::ReleaseLock));
    assert_eq!(set.value_of(PolicyKey::ReleaseLock), serde_json::json!(true));
}
