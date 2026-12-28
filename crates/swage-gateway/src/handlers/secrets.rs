//! Governed secrets (`/api/secrets`): listing, creating, generating,
//! changing, rotating, revoking, restoring, validating and removing them, and
//! the logins agents ask the person to store (`/api/login-requests`). Creating, generating
//! and rotating answer the person with the value just stored, and nothing
//! else reveals one; no answer to an agent does. Each change is recorded as made by
//! whoever the route serves, and an agent's is held to what an agent may
//! store and rotate (`crate::secret::SecretManager::made_for`).
//! A secret a provider sends is in the running providers as it now stands
//! by the time a rotation, revocation or restoration answers, and is
//! followed there however the request ends.

use axum::{
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
};
use uuid::Uuid;

use swage_protocol::hosting::{
    AllowStoredLoginRequest, LoginRequest, LoginRequestListResponse, LoginRequestQuery,
    SECRET_VERSION_HEADER, SEPARATE_LOGIN_HEADER, StoreRequestedLoginRequest,
};

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    login::announce_logins_changed,
    secret::{
        ChangeSecretRequest, CreateSecretRequest, GenerateSecretRequest, RotateSecretRequest,
        SecretListResponse, SecretManager, SecretRemovalResponse, SecretResponse,
        SecretValidationResponse,
    },
    state::AppState,
};

fn saved(state: &AppState, secret: SecretResponse) -> Json<SecretResponse> {
    announce_logins_changed(state);
    if secret.material_kind == "provider_key" {
        let _ = state
            .broadcast
            .send(swage_protocol::client::websocket::ServerEvent::SettingsChanged);
    }
    Json(secret)
}

/// `GET /api/secrets` — list governed secrets without revealing raw values.
pub async fn list_secrets(
    State(state): State<AppState>,
) -> Result<Json<SecretListResponse>, ApiError> {
    let logins = &state.active_config().runtime.logins;
    let secrets = state.secret_manager.as_ref().clone().storing_in(logins);
    Ok(Json(secrets.list_secrets().await?))
}

/// An agent may be waiting for the login `secret` now is, in a box that shows
/// elsewhere.
async fn settle_requests_met_by(state: &AppState, secret: &SecretResponse) {
    if secret.presented_by_swage.is_none() {
        crate::login::request::settle_others(state).await;
    }
}

/// `POST /api/secrets` — create a governed secret.
pub async fn create_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    headers: HeaderMap,
    Json(req): Json<CreateSecretRequest>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiError> {
    let secrets = SecretManager::for_changes(&state, caller.config_change());
    if headers.contains_key(SEPARATE_LOGIN_HEADER) {
        let created = secrets.add_separate_login(req).await?;
        return Ok((StatusCode::CREATED, saved(&state, created)));
    }
    let created = secrets.create_secret(req).await?;
    settle_requests_met_by(&state, &created).await;
    Ok((StatusCode::CREATED, saved(&state, created)))
}

/// `POST /api/secrets/generate` — generate a managed secret material.
pub async fn generate_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    Json(req): Json<GenerateSecretRequest>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiError> {
    let secrets = SecretManager::for_changes(&state, caller.config_change());
    let generated = secrets.generate_secret(req).await?;
    settle_requests_met_by(&state, &generated).await;
    Ok((StatusCode::CREATED, saved(&state, generated)))
}

/// `GET /api/secrets/:id` — inspect one governed secret without revealing its value.
pub async fn get_secret(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<SecretResponse>, ApiError> {
    let logins = &state.active_config().runtime.logins;
    let secrets = state.secret_manager.as_ref().clone().storing_in(logins);
    Ok(Json(secrets.get_secret(id).await?))
}

/// `PUT /api/secrets/:id/details` — change what a secret is listed as and what
/// is kept with it.
pub async fn change_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    headers: HeaderMap,
    Json(req): Json<ChangeSecretRequest>,
) -> Result<Json<SecretResponse>, ApiError> {
    let secrets = SecretManager::for_changes(&state, caller.config_change());
    let version = headers
        .get(SECRET_VERSION_HEADER)
        .map(|header| {
            header
                .to_str()
                .ok()
                .and_then(|text| text.parse().ok())
                .ok_or_else(|| {
                    swage_core::GatewayError::ValidationError(
                        "The login version is missing or invalid. Open the login again.".into(),
                    )
                })
        })
        .transpose()?;
    let changed = secrets.change_if_current(id, req, version).await?;
    settle_requests_met_by(&state, &changed).await;
    Ok(saved(&state, changed))
}

/// `DELETE /api/secrets/:id` — remove a secret and its value for good.
pub async fn remove_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<SecretRemovalResponse>, ApiError> {
    let removed = crate::provider_keys::rebuild_for_secret(&state, id, move |secrets| async move {
        secrets
            .made_for(caller.config_change())
            .remove_secret(id)
            .await
    })
    .await?;
    announce_logins_changed(&state);
    Ok(Json(removed))
}

/// `POST /api/secrets/:id/rotate` — rotate a governed secret.
pub async fn rotate_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(req): Json<RotateSecretRequest>,
) -> Result<Json<SecretResponse>, ApiError> {
    Ok(saved(
        &state,
        crate::provider_keys::rebuild_for_secret(&state, id, move |secrets| async move {
            secrets
                .made_for(caller.config_change())
                .rotate_secret(id, req)
                .await
        })
        .await?,
    ))
}

/// `POST /api/secrets/:id/revoke` — revoke a governed secret.
pub async fn revoke_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<SecretResponse>, ApiError> {
    Ok(saved(
        &state,
        crate::provider_keys::rebuild_for_secret(&state, id, move |secrets| async move {
            secrets
                .made_for(caller.config_change())
                .revoke_secret(id)
                .await
        })
        .await?,
    ))
}

/// `POST /api/secrets/:id/restore` — restore a previously revoked secret.
pub async fn restore_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<SecretResponse>, ApiError> {
    let restored =
        crate::provider_keys::rebuild_for_secret(&state, id, move |secrets| async move {
            secrets
                .made_for(caller.config_change())
                .restore_secret(id)
                .await
        })
        .await?;
    settle_requests_met_by(&state, &restored).await;
    Ok(saved(&state, restored))
}

/// `POST /api/secrets/:id/validate` — resolve and validate a governed secret.
pub async fn validate_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<SecretValidationResponse>, ApiError> {
    Ok(Json(
        state.secret_manager.validate_secret(id, &caller).await?,
    ))
}

/// `GET /api/login-requests` — the logins agents are waiting for the person to
/// store.
pub async fn list_login_requests(
    State(state): State<AppState>,
    Query(query): Query<LoginRequestQuery>,
) -> Result<Json<LoginRequestListResponse>, ApiError> {
    let requests = crate::login::request::list_waiting(&state, query.session_id).await?;
    Ok(Json(LoginRequestListResponse { requests }))
}

/// `POST /api/login-requests/:id/store` — store the login the person entered
/// for an agent's request.
pub async fn store_requested_login(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(req): Json<StoreRequestedLoginRequest>,
) -> Result<Json<LoginRequest>, ApiError> {
    Ok(Json(
        crate::login::request::store(&state, caller.config_change(), id, req).await?,
    ))
}

/// `POST /api/login-requests/:id/allow` — let the agent that asked use the
/// login of that name the person already has.
pub async fn allow_stored_login(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(req): Json<AllowStoredLoginRequest>,
) -> Result<Json<LoginRequest>, ApiError> {
    Ok(Json(
        crate::login::request::allow(&state, caller.config_change(), id, req.secret_id).await?,
    ))
}

/// `POST /api/login-requests/:id/decline` — decline to give an agent the login it
/// asked for.
pub async fn decline_login_request(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<LoginRequest>, ApiError> {
    Ok(Json(crate::login::request::decline(&state, id).await?))
}
