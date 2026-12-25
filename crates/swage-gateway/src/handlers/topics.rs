//! Topics, and the workspaces attached to them: `/api/topics`,
//! `/api/topics/{id}` and `/api/topics/{id}/workspaces`.
//!
//! What else is mounted under a topic's path belongs to the resource it
//! returns: a topic's sessions to [`super::conversations`], its attachments to
//! [`super::attachments`], its security settings to [`super::settings`].

use axum::{extract::State, http::StatusCode, response::IntoResponse};
use uuid::Uuid;

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    service::{
        CreateTopicRequest, CreateWorkspaceAttachmentRequest, RelinkWorkspaceAttachmentRequest,
        TopicListResponse, TopicResponse, TopicService, UpdateTopicRequest,
        UpdateWorkspaceTrustRequest, WorkspaceAttachmentListResponse, WorkspaceAttachmentResponse,
        WorkspaceAttachmentService,
    },
    stand_in,
    state::AppState,
};

/// `POST /api/topics` — create a new topic.
///
/// Returns 201 Created with the topic's metadata, or 409/422 on error.
pub async fn create_topic(
    State(state): State<AppState>,
    caller: RouteCaller,
    Json(req): Json<CreateTopicRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let resp = stand_in::to_its_end(async move {
        Ok(crate::service::topic::create_topic(&state, req, &caller).await?)
    })
    .await?;
    Ok((StatusCode::CREATED, Json(resp)))
}

/// `GET /api/topics` — list all topics.
///
/// Returns the general settings separately from the selectable topics.
///
/// An agent's listing carries no topic's security checks: reading those is a
/// grant of its own (`security_settings`), which holding this route's does
/// not give.
pub async fn list_topics(
    State(state): State<AppState>,
    caller: RouteCaller,
) -> Result<Json<TopicListResponse>, ApiError> {
    let include_security = caller.agent().is_none();
    Ok(Json(
        crate::service::topic::list_topics(&state, include_security).await?,
    ))
}

/// `GET /api/topics/:id` — get a topic by ID.
///
/// Returns 200 with the topic, or 404 if not found.
pub async fn get_topic(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<TopicResponse>, ApiError> {
    let config = state.active_config();
    let svc =
        TopicService::new(state.topic_store.clone(), state.config_root.clone()).with_config(config);
    let resp = svc.get_topic(id).await?;
    Ok(Json(resp))
}

/// `PUT /api/topics/:id` — partially update a topic.
///
/// Returns 200 with the updated topic, 404 if not found, or 422/409 on error.
pub async fn update_topic(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
    Json(req): Json<UpdateTopicRequest>,
) -> Result<Json<TopicResponse>, ApiError> {
    let resp = crate::service::topic::update_topic(&state, id, req, caller.config_change()).await?;
    Ok(Json(resp))
}

/// `DELETE /api/topics/:id` — delete a topic.
///
/// Answers with what the deletion did besides removing the topic and its
/// conversations: what was stopped, which schedules went with it, and what
/// became of the folders Swage made for those conversations. 404 if not
/// found, or 409 if refusing
/// to delete the general scope, a topic holding knowledge that is never
/// deleted, or the topic an agent asking for the deletion is running in,
/// which would delete its own session. Also 409 where a workflow run in the
/// topic has not ended in time, by when what was running has been told to
/// stop.
pub async fn delete_topic(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(id): Path<Uuid>,
) -> Result<Json<swage_protocol::client::topic::TopicDeletionResponse>, ApiError> {
    if let Some(session_id) = caller.session_id() {
        let session = state
            .storage
            .get_session(session_id)
            .await
            .map_err(swage_core::GatewayError::from)?;
        if session.is_some_and(|session| session.topic_id == id) {
            return Err(ApiError::conflict(
                "This conversation is in that topic, and deleting the topic would delete \
                 the conversation while it runs. The person can delete it themselves."
                    .into(),
            ));
        }
    }
    stand_in::to_its_end(async move {
        Ok(Json(
            crate::service::topic::delete_topic(&state, id, &caller).await?,
        ))
    })
    .await
}

/// `GET /api/topics/:id/workspaces` — list workspaces attached to a topic.
pub async fn list_topic_workspaces(
    State(state): State<AppState>,
    Path(topic_id): Path<Uuid>,
) -> Result<Json<WorkspaceAttachmentListResponse>, ApiError> {
    let svc = WorkspaceAttachmentService::from_state(state);
    Ok(Json(svc.list_workspaces(topic_id).await?))
}

/// `POST /api/topics/:id/workspaces` — attach an external workspace.
pub async fn attach_topic_workspace(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(topic_id): Path<Uuid>,
    Json(req): Json<CreateWorkspaceAttachmentRequest>,
) -> Result<(StatusCode, Json<WorkspaceAttachmentResponse>), ApiError> {
    let svc = WorkspaceAttachmentService::for_caller(state, caller);
    Ok((
        StatusCode::CREATED,
        Json(svc.attach_workspace(topic_id, req).await?),
    ))
}

/// `PUT /api/topics/:topic_id/workspaces/:workspace_id/trust` — set workspace trust.
pub async fn update_topic_workspace_trust(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((topic_id, workspace_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<UpdateWorkspaceTrustRequest>,
) -> Result<Json<WorkspaceAttachmentResponse>, ApiError> {
    let svc = WorkspaceAttachmentService::for_caller(state, caller);
    Ok(Json(svc.set_trust(topic_id, workspace_id, req).await?))
}

/// `PUT /api/topics/:topic_id/workspaces/:workspace_id/relink` — change an attachment's path.
pub async fn relink_topic_workspace(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((topic_id, workspace_id)): Path<(Uuid, Uuid)>,
    Json(req): Json<RelinkWorkspaceAttachmentRequest>,
) -> Result<Json<WorkspaceAttachmentResponse>, ApiError> {
    let svc = WorkspaceAttachmentService::for_caller(state, caller);
    Ok(Json(
        svc.relink_workspace(topic_id, workspace_id, req).await?,
    ))
}

/// `DELETE /api/topics/:topic_id/workspaces/:workspace_id` — detach a workspace.
pub async fn detach_topic_workspace(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((topic_id, workspace_id)): Path<(Uuid, Uuid)>,
) -> Result<StatusCode, ApiError> {
    let svc = WorkspaceAttachmentService::for_caller(state, caller);
    svc.detach_workspace(topic_id, workspace_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests;
