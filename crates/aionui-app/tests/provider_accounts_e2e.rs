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
async fn unsupported_backend_login_returns_501_coded_error_and_codex_delegates() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;

    // Claude login/logout/cancel return coded 501 UNSUPPORTED in PR 1.
    for suffix in ["login", "login/cancel", "logout"] {
        let resp = app
            .clone()
            .oneshot(json_with_token(
                "POST",
                &format!("/api/provider-accounts/sys:claude/{suffix}"),
                json!({}),
                &token,
                &csrf,
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED, "endpoint {suffix}");
        let body = body_json(resp).await;
        assert_eq!(body["success"], false);
        assert_eq!(body["code"], "UNSUPPORTED");
    }

    // Codex refresh & test delegate cleanly without 500/panic even when codex binary is not installed.
    let refresh_resp = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            "/api/provider-accounts/sys:codex/refresh",
            json!({}),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(refresh_resp.status(), StatusCode::OK);

    let test_resp = app
        .clone()
        .oneshot(json_with_token(
            "POST",
            "/api/provider-accounts/sys:codex/test",
            json!({}),
            &token,
            &csrf,
        ))
        .await
        .unwrap();
    assert_eq!(test_resp.status(), StatusCode::OK);
    let test_body = body_json(test_resp).await;
    assert_eq!(test_body["data"]["account_id"], "sys:codex");
}
