//! E2E HTTP route tests for /api/provider-accounts (Core PR 1).

mod common;

use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

use common::{body_json, build_app, delete_with_token, get_with_token, json_with_token, setup_and_login};

#[tokio::test]
async fn list_empty_db_returns_system_defaults_and_priority_notes() {
    let (mut app, services) = build_app().await;
    let (token, _csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;

    let resp = app
        .clone()
        .oneshot(get_with_token("/api/provider-accounts", &token))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["success"], true);

    let groups = body["data"]["groups"].as_array().unwrap();
    let providers: Vec<&str> = groups.iter().map(|g| g["provider"].as_str().unwrap()).collect();
    assert_eq!(
        providers,
        vec!["openai", "anthropic", "xai", "google_antigravity", "gemini"]
    );

    let all_ids: Vec<&str> = groups
        .iter()
        .flat_map(|g| g["accounts"].as_array().unwrap().iter())
        .map(|a| a["id"].as_str().unwrap())
        .collect();
    assert!(all_ids.contains(&"sys:codex"));
    assert!(all_ids.contains(&"sys:claude"));
    assert!(all_ids.contains(&"sys:grok"));
    assert!(all_ids.contains(&"sys:antigravity"));

    let notes = body["data"]["priority_notes"].as_array().unwrap();
    assert!(
        notes
            .iter()
            .any(|n| n.as_str().unwrap_or_default().contains("cc-switch"))
    );
}

#[tokio::test]
async fn api_key_providers_sync_and_never_leak_plaintext_key() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;

    let secret_key = "sk-ant-api03-SUPER_SECRET_KEY_VALUE_998877";
    let create_prov = json_with_token(
        "POST",
        "/api/providers",
        json!({
            "platform": "anthropic",
            "name": "Anthropic Prod",
            "base_url": "https://api.anthropic.com",
            "api_key": secret_key,
            "models": ["claude-sonnet-4-5"],
            "enabled": true
        }),
        &token,
        &csrf,
    );
    let prov_resp = app.clone().oneshot(create_prov).await.unwrap();
    assert_eq!(prov_resp.status(), StatusCode::CREATED);
    let prov_json = body_json(prov_resp).await;
    let prov_id = prov_json["data"]["id"].as_str().unwrap().to_owned();

    // GET /api/provider-accounts shows the API-key account with masked key only.
    let list_resp = app
        .clone()
        .oneshot(get_with_token("/api/provider-accounts", &token))
        .await
        .unwrap();
    assert_eq!(list_resp.status(), StatusCode::OK);
    let list_json = body_json(list_resp).await;
    let serialized = serde_json::to_string(&list_json).unwrap();
    assert!(
        !serialized.contains(secret_key),
        "plaintext API key must never appear in /api/provider-accounts"
    );
    assert!(!serialized.contains("SUPER_SECRET_KEY_VALUE"));

    let anth = list_json["data"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["provider"] == "anthropic")
        .unwrap();
    let api_row = anth["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["kind"] == "api_key")
        .expect("api_key account row present");
    assert_eq!(api_row["masked_api_key"], "sk-…8877");
    assert_eq!(api_row["provider_ref_id"], prov_id);

    // Deleting the underlying provider via /api/providers/{id} removes it from /api/provider-accounts.
    let del_resp = app
        .clone()
        .oneshot(delete_with_token(&format!("/api/providers/{prov_id}"), &token, &csrf))
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let list_after = body_json(
        app.clone()
            .oneshot(get_with_token("/api/provider-accounts", &token))
            .await
            .unwrap(),
    )
    .await;
    let anth_after = list_after["data"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["provider"] == "anthropic")
        .unwrap();
    assert!(
        anth_after["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|a| a["kind"] != "api_key")
    );
}

#[tokio::test]
async fn managed_account_crud_activate_and_system_default_guards() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;

    // 1. System default cannot be renamed or deleted.
    let rename_sys = app
        .clone()
        .oneshot(json_with_token(
            "PATCH",
            "/api/provider-accounts/sys:codex",
            json!({ "label": "Nope" }),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(rename_sys.status(), StatusCode::BAD_REQUEST);

    let del_sys = app
        .clone()
        .oneshot(delete_with_token("/api/provider-accounts/sys:codex", &token, &csrf))
        .await
        .unwrap();
    assert_eq!(del_sys.status(), StatusCode::BAD_REQUEST);

    // 2. Antigravity rejects managed multi-account creation.
    let agy_create = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            "/api/provider-accounts",
            json!({
                "provider": "antigravity",
                "kind": "cli_managed",
                "label": "Agy Extra"
            }),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(agy_create.status(), StatusCode::BAD_REQUEST);

    // 3. Create managed Claude account.
    let create_resp = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            "/api/provider-accounts",
            json!({
                "provider": "claude",
                "kind": "cli_managed",
                "label": "Claude Team"
            }),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::OK);
    let created = body_json(create_resp).await;
    let acct_id = created["data"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["data"]["provider"], "anthropic");
    assert_eq!(created["data"]["backend"], "claude");
    assert_eq!(created["data"]["label"], "Claude Team");

    // 4. Rename it.
    let patch_resp = app
        .clone()
        .oneshot(json_with_token(
            "PATCH",
            &format!("/api/provider-accounts/{acct_id}"),
            json!({ "label": "Claude Team Renamed" }),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);
    let patched = body_json(patch_resp).await;
    assert_eq!(patched["data"]["label"], "Claude Team Renamed");

    // 5. Activate it and verify active_selections reflects it.
    let act_resp = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            &format!("/api/provider-accounts/{acct_id}/activate"),
            json!({}),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(act_resp.status(), StatusCode::OK);
    let act_json = body_json(act_resp).await;
    assert_eq!(act_json["data"]["is_active"], true);

    let list_json = body_json(
        app.clone()
            .oneshot(get_with_token("/api/provider-accounts", &token))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(list_json["data"]["active_selections"]["claude"], acct_id);

    // 6. Delete it -> active_selections falls back to sys:claude.
    let del_resp = app
        .clone()
        .oneshot(delete_with_token(
            &format!("/api/provider-accounts/{acct_id}"),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    let list_after = body_json(
        app.clone()
            .oneshot(get_with_token("/api/provider-accounts", &token))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(list_after["data"]["active_selections"]["claude"], "sys:claude");
}

#[tokio::test]
async fn all_four_cli_backends_report_live_capabilities_and_api_key_login_returns_501() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;

    let list_json = body_json(
        app.clone()
            .oneshot(get_with_token("/api/provider-accounts", &token))
            .await
            .unwrap(),
    )
    .await;
    let groups = list_json["data"]["groups"].as_array().unwrap();
    for prov in ["openai", "anthropic", "xai", "google_antigravity"] {
        let g = groups.iter().find(|g| g["provider"] == prov).unwrap();
        assert_eq!(g["capabilities"]["can_login"], true, "{prov} can_login");
        assert_eq!(g["capabilities"]["can_logout"], true, "{prov} can_logout");
        assert_eq!(g["capabilities"]["can_test"], true, "{prov} can_test");
    }
    let agy_group = groups.iter().find(|g| g["provider"] == "google_antigravity").unwrap();
    assert_eq!(agy_group["capabilities"]["can_add_managed"], false);
    assert_eq!(agy_group["capabilities"]["can_switch"], false);

    let prov_resp = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            "/api/providers",
            json!({
                "platform": "xai",
                "name": "xAI Key",
                "base_url": "https://api.x.ai/v1",
                "api_key": "xai-secret-key-for-501-check",
                "models": ["grok-3"],
                "enabled": true
            }),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    let prov_id = body_json(prov_resp).await["data"]["id"].as_str().unwrap().to_owned();
    for suffix in ["login", "login/cancel", "logout"] {
        let resp = app
            .clone()
            .oneshot(json_with_token(
                "POST",
                &format!("/api/provider-accounts/apikey:{prov_id}/{suffix}"),
                json!({}),
                &token,
                &csrf,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED, "apikey {suffix}");
        let body = body_json(resp).await;
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], "UNSUPPORTED");
    }

    for sys_id in ["sys:codex", "sys:claude", "sys:antigravity", "sys:grok"] {
        let refresh_resp = app
            .clone()
            .oneshot(json_with_token(
                "POST",
                &format!("/api/provider-accounts/{sys_id}/refresh"),
                json!({}),
                &token,
                &csrf,
            ))
            .await
            .unwrap();
        assert_eq!(refresh_resp.status(), StatusCode::OK, "refresh {sys_id}");

        let test_resp = app
            .clone()
            .oneshot(json_with_token(
                "POST",
                &format!("/api/provider-accounts/{sys_id}/test"),
                json!({}),
                &token,
                &csrf,
            ))
            .await
            .unwrap();
        assert_eq!(test_resp.status(), StatusCode::OK, "test {sys_id}");
        let test_body = body_json(test_resp).await;
        assert_eq!(test_body["data"]["account_id"], sys_id);
    }

    let created_codex = body_json(
        app.clone()
            .oneshot(json_with_token(
                "POST",
                "/api/provider-accounts",
                json!({
                    "provider": "codex",
                    "kind": "cli_managed",
                    "label": "Codex Isolated"
                }),
                &token,
                &csrf,
            ))
            .await
            .unwrap(),
    )
    .await;
    let codex_id = created_codex["data"]["id"].as_str().unwrap().to_owned();
    let codex_refresh = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            &format!("/api/provider-accounts/{codex_id}/refresh"),
            json!({}),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(codex_refresh.status(), StatusCode::OK);
}

#[tokio::test]
async fn policy_field_defaults_false_patch_persists_audits_and_rejects_antigravity() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;

    // GET /api/provider-accounts exposes auto_switch_on_quota_exhausted = false by default.
    let list_json = body_json(
        app.clone()
            .oneshot(get_with_token("/api/provider-accounts", &token))
            .await
            .unwrap(),
    )
    .await;
    let groups = list_json["data"]["groups"].as_array().unwrap();
    for g in groups {
        assert_eq!(
            g["auto_switch_on_quota_exhausted"], false,
            "default policy should be false for {}",
            g["provider"]
        );
    }

    // PATCH /api/provider-accounts/providers/codex/policy enables auto-failover for canonical openai.
    let patch_resp = app
        .clone()
        .oneshot(json_with_token(
            "PATCH",
            "/api/provider-accounts/providers/codex/policy",
            json!({ "auto_switch_on_quota_exhausted": true }),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(patch_resp.status(), StatusCode::OK);
    let patch_json = body_json(patch_resp).await;
    assert_eq!(patch_json["success"], true);
    assert_eq!(patch_json["data"]["provider"], "openai");
    assert_eq!(patch_json["data"]["auto_switch_on_quota_exhausted"], true);
    assert!(patch_json["data"]["updated_at"].as_i64().is_some());

    // Subsequent GET reflects the updated policy on openai only.
    let list_after = body_json(
        app.clone()
            .oneshot(get_with_token("/api/provider-accounts", &token))
            .await
            .unwrap(),
    )
    .await;
    let groups_after = list_after["data"]["groups"].as_array().unwrap();
    let openai = groups_after.iter().find(|g| g["provider"] == "openai").unwrap();
    let anthropic = groups_after.iter().find(|g| g["provider"] == "anthropic").unwrap();
    assert_eq!(openai["auto_switch_on_quota_exhausted"], true);
    assert_eq!(anthropic["auto_switch_on_quota_exhausted"], false);

    // Audit log recorded the policy update.
    let audit_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_events WHERE action = 'config.provider_account.policy_update'")
            .fetch_one(services.database.pool())
            .await
            .unwrap();
    assert!(audit_count >= 1, "expected audit event for policy update");

    // Single-account provider (antigravity) is rejected cleanly with 400 Bad Request.
    let bad_resp = app
        .clone()
        .oneshot(json_with_token(
            "PATCH",
            "/api/provider-accounts/providers/antigravity/policy",
            json!({ "auto_switch_on_quota_exhausted": true }),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn activate_returns_restart_required_session_ids_for_running_backend_sessions() {
    use aionui_ai_agent::types::BuildTaskOptions;
    use aionui_ai_agent::{AgentError, AgentInstance, IWorkerTaskManager};
    use aionui_app::{AppConfig, AppServices, create_router};
    use aionui_common::{AgentKillReason, TimestampMs};
    use std::sync::Arc;

    struct RunningSessionsStub {
        sessions: Vec<(String, String, String)>, // (user_id, backend, conv_id)
    }

    #[async_trait::async_trait]
    impl IWorkerTaskManager for RunningSessionsStub {
        fn get_task(&self, _conversation_id: &str) -> Option<AgentInstance> {
            None
        }
        async fn get_or_build_task(
            &self,
            _conversation_id: &str,
            _options: BuildTaskOptions,
        ) -> Result<AgentInstance, AgentError> {
            Err(AgentError::internal("unused"))
        }
        fn kill(&self, _conversation_id: &str, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
            Ok(())
        }
        fn kill_and_wait(
            &self,
            _conversation_id: &str,
            _reason: Option<AgentKillReason>,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
            Box::pin(async {})
        }
        async fn clear(&self) {}
        fn active_count(&self) -> usize {
            self.sessions.len()
        }
        fn active_conversation_ids_for_backend(&self, user_id: &str, backend: &str) -> Vec<String> {
            let mut ids: Vec<String> = self
                .sessions
                .iter()
                .filter(|(u, b, _)| u == user_id && b.eq_ignore_ascii_case(backend))
                .map(|(_, _, cid)| cid.clone())
                .collect();
            ids.sort();
            ids
        }
        fn collect_idle(&self, _idle_threshold_ms: TimestampMs) -> Vec<String> {
            Vec::new()
        }
    }

    let db = aionui_db::init_database_memory().await.unwrap();
    let base_services = AppServices::from_config(db, &AppConfig::default()).await.unwrap();
    // Create the admin user first so we know its exact user_id for the stub.
    let mut bootstrap_app = create_router(&base_services).await.expect("bootstrap router");
    let (token, csrf) = setup_and_login(&mut bootstrap_app, &base_services, "admin", "StrongP@ss1").await;
    let admin = base_services
        .user_repo
        .find_by_username("admin")
        .await
        .unwrap()
        .expect("admin user");

    let stub: Arc<dyn IWorkerTaskManager> = Arc::new(RunningSessionsStub {
        sessions: vec![
            (admin.id.clone(), "claude".to_owned(), "sess-2".to_owned()),
            (admin.id.clone(), "claude".to_owned(), "sess-1".to_owned()),
            (admin.id.clone(), "codex".to_owned(), "sess-codex".to_owned()),
            ("other-user".to_owned(), "claude".to_owned(), "sess-other".to_owned()),
        ],
    });
    let services = base_services.with_worker_task_manager(stub);
    let app = create_router(&services).await.expect("router with stub");

    // Create managed Claude account.
    let created = body_json(
        app.clone()
            .oneshot(json_with_token(
                "POST",
                "/api/provider-accounts",
                json!({
                    "provider": "claude",
                    "kind": "cli_managed",
                    "label": "Claude Secondary"
                }),
                &token,
                &csrf,
            ))
            .await
            .unwrap(),
    )
    .await;
    let acct_id = created["data"]["id"].as_str().unwrap().to_owned();

    // Activate returns backward-compatible account fields PLUS restart_required_session_ids.
    let act_resp = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            &format!("/api/provider-accounts/{acct_id}/activate"),
            json!({}),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(act_resp.status(), StatusCode::OK);
    let act_json = body_json(act_resp).await;
    assert_eq!(act_json["success"], true);
    assert_eq!(act_json["data"]["id"], acct_id);
    assert_eq!(act_json["data"]["is_active"], true);
    assert_eq!(
        act_json["data"]["restart_required_session_ids"],
        json!(["sess-1", "sess-2"])
    );
    assert_eq!(act_json["data"]["restart_required_session_count"], 2);
}
