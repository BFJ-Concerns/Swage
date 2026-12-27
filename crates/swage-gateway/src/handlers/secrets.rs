//! Governed secrets (`/api/secrets`): listing, creating, generating,
//! rotating, revoking, restoring and validating them. Creating, generating
//! and rotating answer the person with the value just stored, and nothing
//! else reveals one; no answer to an agent does. Each change is recorded as made by
//! whoever the route serves, and an agent's is held to what an agent may
//! store and rotate (`crate::secret::SecretManager::made_for`).
//! A secret a provider sends is in the running providers as it now stands
//! by the time a rotation, revocation or restoration answers, and is
//! followed there however the request ends.

use axum::{extract::State, http::StatusCode};
use uuid::Uuid;

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    secret::{
        CreateSecretRequest, GenerateSecretRequest, RotateSecretRequest, SecretListResponse,
        SecretResponse, SecretValidationResponse,
    },
    state::AppState,
};

fn saved(state: &AppState, secret: SecretResponse) -> Json<SecretResponse> {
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
    Ok(Json(state.secret_manager.list_secrets().await?))
}

/// `POST /api/secrets` — create a governed secret.
pub async fn create_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    Json(req): Json<CreateSecretRequest>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiError> {
    let secrets = state.secret_manager.made_for(caller.config_change());
    Ok((
        StatusCode::CREATED,
        saved(&state, secrets.create_secret(req).await?),
    ))
}

/// `POST /api/secrets/generate` — generate a managed secret material.
pub async fn generate_secret(
    State(state): State<AppState>,
    caller: RouteCaller,
    Json(req): Json<GenerateSecretRequest>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiError> {
    let secrets = state.secret_manager.made_for(caller.config_change());
    Ok((
        StatusCode::CREATED,
        saved(&state, secrets.generate_secret(req).await?),
    ))
}

/// `GET /api/secrets/:id` — inspect one governed secret without revealing its value.
pub async fn get_secret(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<SecretResponse>, ApiError> {
    Ok(Json(state.secret_manager.get_secret(id).await?))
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
    Ok(saved(
        &state,
        crate::provider_keys::rebuild_for_secret(&state, id, move |secrets| async move {
            secrets
                .made_for(caller.config_change())
                .restore_secret(id)
                .await
        })
        .await?,
    ))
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
