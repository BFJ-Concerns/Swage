//! External channels: the development inbound routes, channel status
//! (`/api/channels`), the delivery log (`/api/deliveries/log`), and the links
//! and link codes that tie a channel origin to a session
//! (`/api/onboarding/channels`).

use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::IntoResponse,
};

use swage_protocol::client::channel as channel_wire;

use crate::{
    channel_gateway::{
        ChannelInboundResponse, ChannelStatusListResponse, DeliveryLogQuery, DeliveryLogResponse,
        DevDmInboundRequest, DevThreadInboundRequest,
    },
    error::{ApiError, Json},
    onboarding::{ChannelLinkListResponse, ChannelLinkResponse, CreateChannelLinkRequest},
    state::AppState,
};

/// `POST /api/channels/dev-dm/inbound` — accept a direct-message style inbound event.
pub async fn channel_dev_dm_inbound(
    State(state): State<AppState>,
    Json(req): Json<DevDmInboundRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let response: ChannelInboundResponse =
        tokio::spawn(
            async move { crate::channel_gateway::handle_dev_dm_inbound(&state, req).await },
        )
        .await
        .map_err(|error| ApiError::internal(error.to_string()))??;
    Ok((StatusCode::ACCEPTED, Json(response)))
}

/// `POST /api/channels/dev-thread/inbound` — accept a thread/topic style inbound event.
pub async fn channel_dev_thread_inbound(
    State(state): State<AppState>,
    Json(req): Json<DevThreadInboundRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let response: ChannelInboundResponse = tokio::spawn(async move {
        crate::channel_gateway::handle_dev_thread_inbound(&state, req).await
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))??;
    Ok((StatusCode::ACCEPTED, Json(response)))
}

/// `GET /api/deliveries/log` — inspect resolved deliveries for a session.
pub async fn delivery_log(
    State(state): State<AppState>,
    Query(query): Query<DeliveryLogQuery>,
) -> Json<DeliveryLogResponse> {
    Json(crate::channel_gateway::read_delivery_log(&state, query).await)
}

/// `GET /api/channels` — inspect channel routing and delivery health.
pub async fn list_channel_statuses(
    State(state): State<AppState>,
) -> Json<ChannelStatusListResponse> {
    Json(crate::channel_gateway::list_channel_statuses(&state).await)
}

/// `GET /api/onboarding/channels` — list durable external-channel links.
pub async fn list_channel_links(
    State(state): State<AppState>,
) -> Result<Json<ChannelLinkListResponse>, ApiError> {
    Ok(Json(crate::onboarding::list_channel_links(&state).await?))
}

/// `POST /api/onboarding/channels` — link an external channel origin to a session.
pub async fn create_channel_link(
    State(state): State<AppState>,
    Json(req): Json<CreateChannelLinkRequest>,
) -> Result<(StatusCode, Json<ChannelLinkResponse>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(crate::onboarding::create_channel_link(&state, req).await?),
    ))
}

/// `POST /api/onboarding/channels/link-codes` — issue a one-time channel link code.
pub async fn create_channel_link_code(
    State(state): State<AppState>,
    Json(req): Json<channel_wire::CreateChannelLinkCodeRequest>,
) -> Result<(StatusCode, Json<channel_wire::ChannelLinkCodeResponse>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(crate::onboarding::create_channel_link_code(&state, req).await?),
    ))
}

/// `GET /api/onboarding/channels/link-codes` — read valid unredeemed codes.
pub async fn list_channel_link_codes(
    State(state): State<AppState>,
) -> Result<Json<channel_wire::ChannelLinkCodeListResponse>, ApiError> {
    Ok(Json(
        crate::onboarding::list_channel_link_codes(&state).await?,
    ))
}
