//! Managed materials (`/api/materials`, and those of a session or topic):
//! creating, reading, archiving, restoring and promoting them.

use axum::{extract::State, http::StatusCode};
use uuid::Uuid;

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    material::{
        AttachedMaterialsResponse, CreateMaterialRequest, MaterialListResponse, MaterialResponse,
        PromoteMaterialRequest,
    },
    state::AppState,
};

/// `POST /api/materials` — create a managed material.
pub async fn create_material(
    State(state): State<AppState>,
    caller: RouteCaller,
    Json(req): Json<CreateMaterialRequest>,
) -> Result<(StatusCode, Json<MaterialResponse>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(crate::material::create_material(&state, &caller, req).await?),
    ))
}

/// `GET /api/materials/:id` — inspect one managed material.
pub async fn get_material(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<MaterialResponse>, ApiError> {
    Ok(Json(crate::material::get_material(&state, id).await?))
}

/// `GET /api/sessions/:id/materials` — list session-scoped managed materials.
pub async fn list_session_materials(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<MaterialListResponse>, ApiError> {
    Ok(Json(
        crate::material::list_session_materials(&state, id).await?,
    ))
}

/// `GET /api/sessions/:id/materials/attached` — the titles of the materials
/// attached to a session now.
pub async fn list_attached_materials(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<AttachedMaterialsResponse>, ApiError> {
    Ok(Json(
        crate::material::list_attached_materials(&state, id).await?,
    ))
}

/// `GET /api/topics/:id/materials` — list topic-scoped managed materials.
pub async fn list_topic_materials(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<MaterialListResponse>, ApiError> {
    Ok(Json(
        crate::material::list_topic_materials(&state, id).await?,
    ))
}

/// `POST /api/materials/:id/archive` — archive a managed material.
pub async fn archive_material(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<MaterialResponse>, ApiError> {
    Ok(Json(
        crate::material::archive_material(&state, &caller, id).await?,
    ))
}

/// `POST /api/materials/:id/restore` — restore an archived managed material.
pub async fn restore_material(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<MaterialResponse>, ApiError> {
    Ok(Json(
        crate::material::restore_material(&state, &caller, id).await?,
    ))
}

/// `POST /api/materials/:id/promote` — promote a material to a broader scope.
pub async fn promote_material(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(req): Json<PromoteMaterialRequest>,
) -> Result<Json<MaterialResponse>, ApiError> {
    Ok(Json(
        crate::material::promote_material(&state, &caller, id, req).await?,
    ))
}
