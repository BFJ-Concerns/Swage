//! Governed secrets (`/api/secrets`): listing, creating, generating,
//! rotating, revoking, restoring and validating them, never revealing a value.
//! A secret a provider sends is in the running providers as it now stands
//! by the time a rotation, revocation or restoration answers, and is
//! followed there however the request ends.

use axum::{extract::State, http::StatusCode};
use uuid::Uuid;

use crate::{
    error::{ApiError, Json, Path},
    secret::{
        CreateSecretRequest, GenerateSecretRequest, RotateSecretRequest, SecretListResponse,
        SecretResponse, SecretValidationResponse,
    },
    state::AppState,
};

/// `GET /api/secrets` — list governed secrets without revealing raw values.
pub async fn list_secrets(
    State(state): State<AppState>,
) -> Result<Json<SecretListResponse>, ApiError> {
    Ok(Json(state.secret_manager.list_secrets().await?))
}

/// `POST /api/secrets` — create a governed secret.
pub async fn create_secret(
    State(state): State<AppState>,
    Json(req): Json<CreateSecretRequest>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(state.secret_manager.create_secret(req).await?),
    ))
}

/// `POST /api/secrets/generate` — generate a managed secret material.
pub async fn generate_secret(
    State(state): State<AppState>,
    Json(req): Json<GenerateSecretRequest>,
) -> Result<(StatusCode, Json<SecretResponse>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(state.secret_manager.generate_secret(req).await?),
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
    Path(id): Path<Uuid>,
    Json(req): Json<RotateSecretRequest>,
) -> Result<Json<SecretResponse>, ApiError> {
    Ok(Json(
        crate::provider_keys::rebuild_for_secret(&state, id, move |secrets| async move {
            secrets.rotate_secret(id, req).await
        })
        .await?,
    ))
}

/// `POST /api/secrets/:id/revoke` — revoke a governed secret.
pub async fn revoke_secret(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<SecretResponse>, ApiError> {
    Ok(Json(
        crate::provider_keys::rebuild_for_secret(&state, id, move |secrets| async move {
            secrets.revoke_secret(id).await
        })
        .await?,
    ))
}

/// `POST /api/secrets/:id/restore` — restore a previously revoked secret.
pub async fn restore_secret(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<SecretResponse>, ApiError> {
    Ok(Json(
        crate::provider_keys::rebuild_for_secret(&state, id, move |secrets| async move {
            secrets.restore_secret(id).await
        })
        .await?,
    ))
}

/// `POST /api/secrets/:id/validate` — resolve and validate a governed secret.
pub async fn validate_secret(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<SecretValidationResponse>, ApiError> {
    Ok(Json(state.secret_manager.validate_secret(id).await?))
}
