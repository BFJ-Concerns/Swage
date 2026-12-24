//! The gateway process itself: its health (`/api/health`), the workflow
//! capabilities it gates (`/api/capabilities`), its restart
//! (`/api/settings/restart`) and its shutdown (`/api/shutdown`), with the
//! check that a shutdown request came from this machine.

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Extension, State},
    http::StatusCode,
    response::IntoResponse,
};

use swage_protocol::client::host::WorkflowCapabilitiesResponse;

use crate::{
    error::{ApiError, Json},
    state::AppState,
};

/// `GET /api/health` — lightweight startup and readiness check.
///
/// Returns `{"status": "ok"}` with no database queries or provider calls.
/// Used by process managers (systemd, wrapper scripts) to verify the gateway
/// is up and accepting connections before routing traffic to it.
pub async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status": "ok"}))
}

/// `GET /api/capabilities` — inspect gateway workflow capability gating.
pub async fn workflow_capabilities(
    State(state): State<AppState>,
) -> Json<WorkflowCapabilitiesResponse> {
    Json(crate::capabilities::workflow_capabilities(&state).await)
}

pub async fn restart_status(
    State(state): State<AppState>,
) -> Json<crate::settings::RestartStatusResponse> {
    Json(crate::settings::restart_status(&state))
}

pub async fn restart_gateway(
    State(state): State<AppState>,
) -> Result<Json<crate::settings::RestartStatusResponse>, ApiError> {
    Ok(Json(crate::settings::restart_gateway(&state).await?))
}

/// `POST /api/shutdown` — initiate a graceful server shutdown.
///
/// # Local-machine restriction
///
/// The TCP peer must be loopback or an address currently assigned to this
/// machine. IPv4-mapped IPv6 peers are compared as IPv4. Interface enumeration
/// failure denies non-loopback peers; forwarded headers are never trusted.
/// Other source addresses receive `403 Forbidden`. When `ConnectInfo` is absent
/// (e.g. in unit tests using `Router::oneshot` without a real TCP connection),
/// the restriction is bypassed — this is intentional test-environment behaviour.
///
/// # Behaviour
///
/// 1. Broadcasts `ServerEvent::Shutdown` to all connected WebSocket clients
///    so they can close gracefully before the connection is dropped.
/// 2. Cancels `AppState::shutdown_signal`, which the server's graceful-shutdown
///    future awaits alongside SIGTERM.
/// 3. Returns `200 OK` with `{ status: "shutting_down", message }`.
pub async fn shutdown(
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> impl IntoResponse {
    use crate::websocket::ServerEvent;

    // Read interfaces for this request: DHCP and interface changes must not
    // leave a stale allow-list. Same-process calls without ConnectInfo retain
    // the router's existing test behaviour.
    if let Some(Extension(ConnectInfo(addr))) = connect_info
        && !swage_provider::own_addresses::is_held(addr.ip()).unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot check a shutdown request's address against this machine's own");
            false
        })
    {
        return ApiError::forbidden("shutdown is only accessible from this machine")
            .into_response();
    }

    let reason = "admin shutdown request".to_string();

    // Notify all connected WebSocket clients. Errors here are non-fatal:
    // if no clients are subscribed the send returns Err(SendError), which we
    // discard — the server is shutting down anyway.
    let _ = state.broadcast.send(ServerEvent::Shutdown {
        reason: reason.clone(),
    });

    // Signal the graceful-shutdown future so axum drains in-flight requests
    // before the process exits.
    state.shutdown_signal.cancel();

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "status": "shutting_down",
            "message": format!("Gateway is shutting down: {reason}"),
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests;
