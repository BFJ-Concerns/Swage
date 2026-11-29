//! Recovery bundles (`/api/recovery`): exporting the operator-managed state,
//! reading past exports and importing a bundle into a fresh instance.

use axum::{extract::State, http::StatusCode};
use uuid::Uuid;

use crate::{
    error::{ApiError, Json, Path},
    onboarding::{ImportGatewayRecoveryRequest, RecoveryExportListResponse},
    state::AppState,
};

/// `GET /api/recovery/export` — export durable operator-managed recovery state.
pub async fn export_gateway_recovery(
    State(state): State<AppState>,
) -> Result<Json<crate::onboarding::GatewayRecoveryBundle>, ApiError> {
    Ok(Json(
        crate::onboarding::export_gateway_recovery_bundle(&state).await?,
    ))
}

/// `GET /api/recovery/exports` — list recovery exports produced by this process.
pub async fn list_gateway_recovery_exports(
    State(state): State<AppState>,
) -> Result<Json<RecoveryExportListResponse>, ApiError> {
    Ok(Json(
        crate::onboarding::list_gateway_recovery_exports(&state).await?,
    ))
}

/// `GET /api/recovery/exports/{id}` — download a previously produced recovery export.
pub async fn get_gateway_recovery_export(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<crate::onboarding::GatewayRecoveryBundle>, ApiError> {
    Ok(Json(
        crate::onboarding::get_gateway_recovery_export(&state, id).await?,
    ))
}

/// `POST /api/recovery/import` — import a recovery bundle into a fresh instance.
pub async fn import_gateway_recovery(
    State(state): State<AppState>,
    Json(req): Json<ImportGatewayRecoveryRequest>,
) -> Result<StatusCode, ApiError> {
    crate::onboarding::import_gateway_recovery_bundle(&state, req.bundle).await?;
    Ok(StatusCode::ACCEPTED)
}
