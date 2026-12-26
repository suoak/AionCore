//! Batch 4 PR-10: copy-only reply drafts over the real HTTP router.
//!
//! - CRUD on `/api/task-sessions/{id}/reply-drafts`, 201 on create;
//! - empty body → 400, `copy_only: false` → 400, unknown fields → 4xx;
//! - another user gets 404; unknown task / draft gets 404;
//! - stored drafts always carry `copy_only: true`.

mod common;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tower::ServiceExt;

use common::{body_json, build_app, delete_with_token, get_with_token, json_with_token, setup_and_login};

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    body: Option<Value>,
    token: &str,
    csrf: &str,
) -> (StatusCode, Value) {
    let req = match (method, body) {
        ("GET", _) => get_with_token(path, token),
        ("DELETE", _) => delete_with_token(path, token, csrf),
        (_, Some(body)) => json_with_token(method, path, body, token, csrf),
        (_, None) => json_with_token(method, path, json!({}), token, csrf),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    (status, body_json(resp).await)
}

#[tokio::test]
async fn reply_drafts_are_copy_only_owner_scoped_and_validated() {
    let (mut app, services) = build_app().await;
    let (token, csrf) = setup_and_login(&mut app, &services, "admin", "StrongP@ss1").await;
    let (other, other_csrf) = setup_and_login(&mut app, &services, "other_user", "StrongP@ss2").await;

    let (s, v) = call(
        &app,
        "POST",
        "/api/task-sessions",
        Some(json!({ "title": "Reply", "objective": "o", "mode": "agent", "agent_type": "claude" })),
        &token,
        &csrf,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    let id = v["data"]["id"].as_str().unwrap().to_owned();
    let base = format!("/api/task-sessions/{id}/reply-drafts");

    let (s, v) = call(&app, "GET", &base, None, &token, &csrf).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"]["drafts"], json!([]));

    let (s, v) = call(
        &app,
        "POST",
        &base,
        Some(json!({ "body": "Thanks, fixed in the PR.", "channel": "github", "tone": "formal", "recipient": "octocat" })),
        &token,
        &csrf,
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{v}");
    assert_eq!(v["data"]["copy_only"], true);
    assert_eq!(v["data"]["channel"], "github");
    assert_eq!(v["data"]["tone"], "formal");
    let draft_id = v["data"]["id"].as_str().unwrap().to_owned();

    let (s, v) = call(&app, "POST", &base, Some(json!({ "body": "   " })), &token, &csrf).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = call(
        &app,
        "POST",
        &base,
        Some(json!({ "body": "x", "copy_only": false })),
        &token,
        &csrf,
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = call(
        &app,
        "POST",
        &base,
        Some(json!({ "body": "x", "send": true })),
        &token,
        &csrf,
    )
    .await;
    assert!(s.is_client_error(), "{s} {v}");

    // Other user: 404 everywhere.
    for (method, path, body) in [
        ("GET", base.clone(), None),
        ("POST", base.clone(), Some(json!({ "body": "x" }))),
        ("DELETE", format!("{base}/{draft_id}"), None),
    ] {
        let (s, v) = call(&app, method, &path, body, &other, &other_csrf).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{method} {path}: {v}");
    }
    let (s, _) = call(
        &app,
        "GET",
        "/api/task-sessions/missing/reply-drafts",
        None,
        &token,
        &csrf,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);

    let (s, v) = call(&app, "GET", &base, None, &token, &csrf).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let drafts = v["data"]["drafts"].as_array().unwrap();
    assert_eq!(drafts.len(), 1, "{v}");
    assert_eq!(drafts[0]["copy_only"], true);

    // Existing task detail endpoint still works.
    let (s, v) = call(&app, "GET", &format!("/api/task-sessions/{id}"), None, &token, &csrf).await;
    assert_eq!(s, StatusCode::OK, "{v}");

    let (s, v) = call(&app, "DELETE", &format!("{base}/rd_missing"), None, &token, &csrf).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    let (s, v) = call(&app, "DELETE", &format!("{base}/{draft_id}"), None, &token, &csrf).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (s, v) = call(&app, "GET", &base, None, &token, &csrf).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["data"]["drafts"], json!([]));
}
