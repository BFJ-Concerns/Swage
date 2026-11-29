//! The operator's read of the gateway (`/api/operator`): the overview,
//! configuration history, audit events, search, usage and supervised runs.

use axum::extract::{Query, State};
use uuid::Uuid;

use swage_protocol::hosting::OperatorHistoryResponse;

use crate::{
    audit::{
        OperatorSearchQuery, OperatorSearchResponse, OperatorUsageQuery, OperatorUsageResponse,
    },
    error::{ApiError, Json, Path},
    operator::OperatorOverviewResponse,
    state::AppState,
    supervision::{RunDetailResponse, RunListQuery, RunListResponse},
};

/// `GET /api/operator/overview` — inspect the canonical operator control surface.
pub async fn operator_overview(
    State(state): State<AppState>,
) -> Result<Json<OperatorOverviewResponse>, ApiError> {
    Ok(Json(crate::operator::operator_overview(&state).await?))
}

/// `GET /api/operator/history` — reconstruct configuration and experiment history.
pub async fn operator_history(
    State(state): State<AppState>,
) -> Result<Json<OperatorHistoryResponse>, ApiError> {
    Ok(Json(crate::audit::operator_history(&state).await?))
}

/// `GET /api/operator/audit-events` — one page of the audit record under
/// the query's filters (session, entity kind and id, event kind), newest
/// first, with a cursor for the next page.
pub async fn operator_audit_events(
    State(state): State<AppState>,
    Query(query): Query<crate::audit::AuditEventQuery>,
) -> Result<Json<swage_protocol::hosting::AuditEventListResponse>, ApiError> {
    Ok(Json(crate::audit::list_audit_events(&state, query).await?))
}

/// `GET /api/operator/search` — search durable operator-visible history.
pub async fn operator_search(
    State(state): State<AppState>,
    Query(query): Query<OperatorSearchQuery>,
) -> Result<Json<OperatorSearchResponse>, ApiError> {
    Ok(Json(crate::audit::operator_search(&state, query).await?))
}

/// `GET /api/operator/usage` — inspect run and aggregate token/cost usage.
pub async fn operator_usage(
    State(state): State<AppState>,
    Query(query): Query<OperatorUsageQuery>,
) -> Result<Json<OperatorUsageResponse>, ApiError> {
    Ok(Json(crate::audit::operator_usage(&state, query).await?))
}

/// `GET /api/operator/runs` — inspect live and historical run supervision.
pub async fn list_operator_runs(
    State(state): State<AppState>,
    Query(query): Query<RunListQuery>,
) -> Result<Json<RunListResponse>, ApiError> {
    Ok(Json(crate::supervision::list_runs(&state, query).await?))
}

/// `GET /api/operator/runs/:kind/:id` — inspect one supervised run in detail.
pub async fn get_operator_run(
    State(state): State<AppState>,
    Path((kind, id)): Path<(String, Uuid)>,
) -> Result<Json<RunDetailResponse>, ApiError> {
    Ok(Json(
        crate::supervision::get_run_detail(&state, &kind, id).await?,
    ))
}

#[cfg(test)]
mod tests;
