//! The access gate as a client meets it: whether this request is admitted
//! (`/api/access`), and the pairing codes that admit a new client
//! (`/api/pair`).

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Extension, State},
    http::StatusCode,
};

use crate::{
    access_gate::operator::OperatorAuthority,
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
