//! The access gate as a client meets it: whether this request is admitted
//! (`/api/access`), and the pairing codes that admit a new client
//! (`/api/pair`).

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Extension, State},
    http::{HeaderMap, StatusCode, header},
};

use crate::{
    access_gate::operator::{OperatorAuthority, OperatorPairing},
    error::{ApiError, Json},
    state::AppState,
};

/// Whether the gate applies to this gateway and whether this request is
/// admitted — the web UI's first question before it asks for a pairing code.
pub async fn access_status(
    State(state): State<AppState>,
    request: axum::extract::Request,
) -> Json<swage_protocol::client::access::AccessStatusResponse> {
    Json(crate::access_gate::access_status(&state, &request))
}

/// Issue a one-time pairing code — from the gateway's own machine only.
pub async fn issue_pairing_code(
    operator: OperatorAuthority,
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
) -> Result<
    (
        StatusCode,
        Json<swage_protocol::client::access::PairingCodeResponse>,
    ),
    ApiError,
> {
    let peer = connect_info.map(|Extension(ConnectInfo(addr))| addr);
    Ok((
        StatusCode::CREATED,
        Json(crate::access_gate::issue_pairing_code(
            &operator, &state, peer,
        )?),
    ))
}

/// Redeem a pairing code: the token in the body and as the browser's cookie.
pub async fn pair_client(
    State(state): State<AppState>,
    Json(request): Json<swage_protocol::client::access::PairClientRequest>,
) -> Result<axum::response::Response, ApiError> {
    crate::access_gate::pair_client(&state, request)
}

/// Issue an origin-bound ticket for the browser's next conversation socket.
pub async fn issue_operator_socket_ticket(
    operator: OperatorAuthority,
    Extension(pairing): Extension<OperatorPairing>,
    crate::error::Path(session): crate::error::Path<uuid::Uuid>,
    headers: HeaderMap,
) -> Result<impl axum::response::IntoResponse, ApiError> {
    use swage_protocol::client::access::OperatorSocketTicket;

    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .filter(|origin| {
            reqwest::Url::parse(origin).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https")
                    && url.origin().ascii_serialization() == *origin
            })
        })
        .ok_or_else(|| ApiError::validation("a socket ticket requires a browser origin".into()))?;
    let protocol = pairing.issue_ticket(&operator, origin, session)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(OperatorSocketTicket { protocol }),
    ))
}
