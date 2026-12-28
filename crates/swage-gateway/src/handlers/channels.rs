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
) -> Result<Json<ChannelStatusListResponse>, ApiError> {
    Ok(Json(
        crate::channel_gateway::list_channel_statuses(&state).await?,
    ))
}

/// `GET /api/onboarding/channels` — list durable external-channel links.
///
/// An agent reads a link's `home_target` with any address in it cut to its
/// origin, as it reads a provider's: a webhook can carry its credential in
/// the URL's user, path or query.
pub async fn list_channel_links(
    State(state): State<AppState>,
    caller: crate::config_change::RouteCaller,
) -> Result<Json<ChannelLinkListResponse>, ApiError> {
    let mut listed = crate::onboarding::list_channel_links(&state).await?;
    if caller.agent().is_some() {
        for link in &mut listed.links {
            cut_target_to_origin(&mut link.home_target);
        }
    }
    Ok(Json(listed))
}

fn cut_target_to_origin(target: &mut Option<serde_json::Value>) {
    if let Some(url) = target.as_mut().and_then(|target| target.get_mut("url")) {
        let told = url
            .as_str()
            .and_then(crate::settings::told_base_url)
            .unwrap_or_default();
        *url = serde_json::Value::String(told);
    }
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
///
/// An agent's code links the chat alone: a `home_target` would send every
/// later reply in that chat somewhere else too, and the person redeeming
/// the code never sees it, so only the person may name one.
pub async fn create_channel_link_code(
    State(state): State<AppState>,
    caller: crate::config_change::RouteCaller,
    Json(req): Json<channel_wire::CreateChannelLinkCodeRequest>,
) -> Result<(StatusCode, Json<channel_wire::ChannelLinkCodeResponse>), ApiError> {
    if caller.agent().is_some() && req.home_target.is_some() {
        return Err(ApiError::validation(
            "An agent cannot name a `home_target` for a link code: it would send the linked \
             chat's replies somewhere else as well, unseen by the person who links it. Issue the \
             code without one; where else replies go is the person's to choose."
                .into(),
        ));
    }
    Ok((
        StatusCode::CREATED,
        Json(
            crate::onboarding::create_channel_link_code(&state, req, caller.config_change())
                .await?,
        ),
    ))
}

/// `GET /api/onboarding/channels/link-codes` — read valid unredeemed codes.
///
/// A code links whichever chat sends it first, so an agent reads which
/// codes are waiting, where each leads and when it expires, and never a code
/// itself: one it issues, it is given once, in the answer to issuing it. A
/// `home_target` is cut as in [`list_channel_links`].
pub async fn list_channel_link_codes(
    State(state): State<AppState>,
    caller: crate::config_change::RouteCaller,
) -> Result<Json<channel_wire::ChannelLinkCodeListResponse>, ApiError> {
    let mut listed = crate::onboarding::list_channel_link_codes(&state).await?;
    if caller.agent().is_some() {
        for code in &mut listed.0 {
            code.link_code = "[REDACTED]".to_owned();
            cut_target_to_origin(&mut code.home_target);
        }
    }
    Ok(Json(listed))
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use axum::{body::Body, http::Request};
    use std::sync::Arc;
    use swage_hook::{Hook, HookEvent, HookOutcome, HookRegistration, HookRegistry};
    use tokio_util::sync::CancellationToken;
    use tower::ServiceExt;

    #[derive(Default)]
    struct PausedIntake {
        pending: CancellationToken,
        proceed: CancellationToken,
    }

    #[async_trait]
    impl Hook for PausedIntake {
        fn name(&self) -> &str {
            "paused-channel-intake"
        }

        async fn execute(&self, event: &HookEvent) -> HookOutcome {
            if matches!(event, HookEvent::BeforeInbound { .. }) {
                self.pending.cancel();
                self.proceed.cancelled().await;
            }
            HookOutcome::Continue
        }
    }

    #[tokio::test]
    async fn dropping_either_developer_request_after_admission_keeps_its_turn_running() {
        for (path, body) in [
            (
                "dev-dm",
                serde_json::json!({"account":"test","user_id":"person","text":"hello"}),
            ),
            (
                "dev-thread",
                serde_json::json!({"account":"test","channel_id":"channel","thread_id":"thread","text":"hello"}),
            ),
        ] {
            let (mut state, _) = crate::test_support::make_state_with_session(
                crate::test_support::provider_witness_chunks(),
            )
            .await;
            let hook = Arc::new(PausedIntake::default());
            let mut hooks = HookRegistry::new();
            hooks.register(HookRegistration::new(hook.clone()));
            state.hook_registry = Some(Arc::new(hooks));
            let request = Request::post(format!("/api/channels/{path}/inbound"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let handler = tokio::spawn(crate::server::build_router(state.clone()).oneshot(request));

            tokio::time::timeout(crate::test_support::HANG_BOUND, hook.pending.cancelled())
                .await
                .expect("the request reaches its inbound hook with a pending turn");
            let sessions = state.occupied_sessions().await;
            assert_eq!(sessions.len(), 1);
            let session = *sessions.iter().next().unwrap();
            let thread = crate::thread_selection::resolve_thread_for_session(
                state.storage.as_ref(),
                session,
                None,
            )
            .await
            .unwrap();
            let turn = state
                .storage
                .list_turns_by_thread(thread.id)
                .await
                .unwrap()
                .remove(0);
            assert_eq!(turn.state, swage_storage::TurnState::Pending);

            handler.abort();
            assert!(handler.await.unwrap_err().is_cancelled());
            hook.proceed.cancel();

            tokio::time::timeout(crate::test_support::HANG_BOUND, async {
                while state.session_is_occupied(session).await {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the turn settles after the request future is dropped");
            let settled = state.storage.get_turn(turn.id).await.unwrap().unwrap();
            assert_eq!(settled.state, swage_storage::TurnState::Completed, "{path}");
        }
    }
}
