//! Attachments (`/api/attachments`, and those of a session or topic) and the
//! background jobs that ingest them (`/api/background-jobs`).

use axum::{extract::State, http::StatusCode};
use uuid::Uuid;

use crate::{
    attachment::{
        AttachmentListResponse, BackgroundJobResponse, CreateAttachmentRequest,
        QueuedAttachmentResponse,
    },
    error::{ApiError, Json, Path},
    state::AppState,
};

/// `POST /api/attachments` — enqueue durable attachment ingestion.
pub async fn create_attachment(
    State(state): State<AppState>,
    Json(req): Json<CreateAttachmentRequest>,
) -> Result<(StatusCode, Json<QueuedAttachmentResponse>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(crate::attachment::create_attachment(&state, req).await?),
    ))
}

/// `GET /api/sessions/:id/attachments` — list session-scoped attachments.
pub async fn list_session_attachments(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<AttachmentListResponse>, ApiError> {
    Ok(Json(
        crate::attachment::list_session_attachments(&state, id).await?,
    ))
}

/// `GET /api/topics/:id/attachments` — list topic-scoped attachments.
pub async fn list_topic_attachments(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<AttachmentListResponse>, ApiError> {
    Ok(Json(
        crate::attachment::list_topic_attachments(&state, id).await?,
    ))
}

/// `GET /api/background-jobs/:id` — inspect one background job.
pub async fn get_background_job(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<BackgroundJobResponse>, ApiError> {
    Ok(Json(
        crate::attachment::get_background_job(&state, id).await?,
    ))
}

/// `POST /api/background-jobs/:id/retry` — re-queue a failed background job.
pub async fn retry_background_job(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<BackgroundJobResponse>, ApiError> {
    Ok(Json(
        crate::attachment::retry_background_job(&state, id).await?,
    ))
}
