//! The operator's read of the gateway (`/api/operator`): the overview,
//! configuration history, audit events, the model calls a session caused,
//! search, usage, the record of prompt-cache use and supervised runs.

use axum::extract::{Query, State, rejection::QueryRejection};
use uuid::Uuid;

use swage_protocol::hosting::{
    OperatorHistoryResponse, OperatorUsageQuery, OperatorUsageResponse, RunDetailResponse, RunKind,
    RunListQuery, RunListResponse,
};

use crate::{
    audit::{OperatorSearchQuery, OperatorSearchResponse},
    error::{ApiError, Json, Path},
    operator::OperatorOverviewResponse,
    state::AppState,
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

/// `GET /api/operator/model-calls` — one page of the model calls a session
/// caused, its own and those of the work it set going, or with no
/// `session_id` of the calls that belong to no session, newest first, with
/// a cursor for the next page.
pub async fn operator_model_calls(
    State(state): State<AppState>,
    query: Result<Query<swage_protocol::hosting::ModelCallQuery>, QueryRejection>,
) -> Result<Json<swage_protocol::hosting::ModelCallListResponse>, ApiError> {
    let Query(query) = query.map_err(|error| ApiError::validation(error.body_text()))?;
    Ok(Json(crate::model_calls::list(&state, query).await?))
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
    query: Result<Query<OperatorUsageQuery>, QueryRejection>,
) -> Result<Json<OperatorUsageResponse>, ApiError> {
    let Query(query) = query.map_err(|error| ApiError::validation(error.body_text()))?;
    Ok(Json(crate::audit::operator_usage(&state, query).await?))
}

/// `GET /api/operator/prompt-cache` — the record of prompt-cache use by
/// provider and model over the last `days` days.
pub async fn operator_prompt_cache(
    State(state): State<AppState>,
    query: Result<Query<swage_protocol::hosting::PromptCacheRecordQuery>, QueryRejection>,
) -> Result<Json<swage_protocol::hosting::PromptCacheRecordResponse>, ApiError> {
    let Query(query) = query.map_err(|error| ApiError::validation(error.body_text()))?;
    Ok(Json(crate::prompt_cache::record(&state, query).await?))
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
    Path((kind, id)): Path<(RunKind, Uuid)>,
) -> Result<Json<RunDetailResponse>, ApiError> {
    Ok(Json(
        crate::supervision::get_run_detail(&state, kind, id).await?,
    ))
}

#[cfg(test)]
mod tests;
