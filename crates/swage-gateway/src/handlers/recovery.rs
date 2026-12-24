//! Recovery bundles (`/api/recovery`): exporting the operator-managed state,
//! reading past exports and importing a bundle into a fresh instance.
//!
//! A bundle carries every managed secret's value. Capturing an export and
//! listing exports answer with summaries, and are what an allowed agent
//! reaches; reading a bundle back is the person's.

use axum::{extract::State, http::StatusCode};
use uuid::Uuid;

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    onboarding::{ImportGatewayRecoveryRequest, RecoveryExportListResponse, RecoveryExportSummary},
    state::AppState,
};

/// `GET /api/recovery/export` — export durable operator-managed recovery state.
pub async fn export_gateway_recovery(
    State(state): State<AppState>,
    caller: RouteCaller,
) -> Result<Json<crate::onboarding::GatewayRecoveryBundle>, ApiError> {
    Ok(Json(
        crate::onboarding::export_gateway_recovery_bundle(&state, &caller).await?,
    ))
}

/// `POST /api/recovery/exports` — capture a recovery export and answer
/// with its summary, which names the id it is downloaded by.
pub async fn capture_gateway_recovery_export(
    State(state): State<AppState>,
    caller: RouteCaller,
) -> Result<(StatusCode, Json<RecoveryExportSummary>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(crate::onboarding::capture_gateway_recovery_export(&state, &caller).await?),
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
