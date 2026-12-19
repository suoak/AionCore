#![allow(clippy::disallowed_types)]

//! Unified AI provider account routes (/api/provider-accounts).

use axum::Router;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Extension, Json, Path, Query, State};
use axum::routing::{get, patch, post};

use aionui_api_types::{
    ActivateProviderAccountResponse, ApiResponse, CreateProviderAccountRequest, DeleteProviderAccountQuery,
    ProviderAccountLoginResponse, ProviderAccountPolicyView, ProviderAccountView, ProviderAccountsListResponse,
    TestProviderAccountRequest, TestProviderAccountResponse, UpdateProviderAccountPolicyRequest,
    UpdateProviderAccountRequest,
};
use aionui_auth::CurrentUser;
use aionui_common::ApiError;

use crate::routes::error_mapping::agent_error_to_api_error;
use crate::routes::state::ProviderAccountsRouterState;

pub fn provider_account_routes(state: ProviderAccountsRouterState) -> Router {
    Router::new()
        .route(
            "/api/provider-accounts",
            get(list_provider_accounts).post(create_provider_account),
        )
        .route(
            "/api/provider-accounts/{id}",
            patch(update_provider_account).delete(delete_provider_account),
        )
        .route("/api/provider-accounts/{id}/activate", post(activate_provider_account))
        .route("/api/provider-accounts/{id}/refresh", post(refresh_provider_account))
        .route("/api/provider-accounts/{id}/login", post(login_provider_account))
        .route(
            "/api/provider-accounts/{id}/login/cancel",
            post(cancel_login_provider_account),
        )
        .route("/api/provider-accounts/{id}/logout", post(logout_provider_account))
        .route("/api/provider-accounts/{id}/test", post(test_provider_account))
        .route(
            "/api/provider-accounts/providers/{provider}/policy",
            patch(update_provider_account_policy),
        )
        .with_state(state)
}

async fn list_provider_accounts(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
) -> Result<Json<ApiResponse<ProviderAccountsListResponse>>, ApiError> {
    let data = state.service.list(&user.id).await.map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}

async fn create_provider_account(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    payload: Result<Json<CreateProviderAccountRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<ProviderAccountView>>, ApiError> {
    let Json(req) = payload.map_err(ApiError::from)?;
    let data = state
        .service
        .create(&user.id, req)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}

async fn update_provider_account(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    payload: Result<Json<UpdateProviderAccountRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<ProviderAccountView>>, ApiError> {
    let Json(req) = payload.map_err(ApiError::from)?;
    let data = state
        .service
        .rename(&user.id, &id, req)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}

async fn delete_provider_account(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    Query(query): Query<DeleteProviderAccountQuery>,
) -> Result<Json<ApiResponse<()>>, ApiError> {
    state
        .service
        .delete(&user.id, &id, query.delete_provider)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(())))
}

async fn activate_provider_account(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<ActivateProviderAccountResponse>>, ApiError> {
    let data = state
        .service
        .activate(&user.id, &id)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}

async fn update_provider_account_policy(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(provider): Path<String>,
    payload: Result<Json<UpdateProviderAccountPolicyRequest>, JsonRejection>,
) -> Result<Json<ApiResponse<ProviderAccountPolicyView>>, ApiError> {
    let Json(req) = payload.map_err(ApiError::from)?;
    let data = state
        .service
        .update_policy(&user.id, &provider, req)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}

async fn refresh_provider_account(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<ProviderAccountView>>, ApiError> {
    let data = state
        .service
        .refresh(&user.id, &id)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}

async fn login_provider_account(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<ProviderAccountLoginResponse>>, ApiError> {
    let data = state
        .service
        .login_start(&user.id, &id)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}

async fn cancel_login_provider_account(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<ProviderAccountView>>, ApiError> {
    let data = state
        .service
        .login_cancel(&user.id, &id)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}

async fn logout_provider_account(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
) -> Result<Json<ApiResponse<ProviderAccountView>>, ApiError> {
    let data = state
        .service
        .logout(&user.id, &id)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}

async fn test_provider_account(
    State(state): State<ProviderAccountsRouterState>,
    Extension(user): Extension<CurrentUser>,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> Result<Json<ApiResponse<TestProviderAccountResponse>>, ApiError> {
    let req = if body.is_empty() {
        TestProviderAccountRequest::default()
    } else {
        serde_json::from_slice::<TestProviderAccountRequest>(&body)
            .map_err(|e| ApiError::BadRequest(format!("Invalid JSON body: {e}")))?
    };
    let data = state
        .service
        .test_connection(&user.id, &id, req)
        .await
        .map_err(agent_error_to_api_error)?;
    Ok(Json(ApiResponse::ok(data)))
}
