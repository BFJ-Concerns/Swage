//! Devices: the presence snapshot (`/api/presence`), the devices attached
//! (`/api/devices`), and the pairing codes that trust a remote one
//! (`/api/onboarding/devices`).

use axum::{extract::State, http::StatusCode};

use crate::{
    device::{DeviceListResponse, DeviceResponse, RegisterDeviceRequest},
    error::{ApiError, Json, Path},
    onboarding::{
        CreateDevicePairingCodeRequest, DevicePairingCodeResponse, RedeemDevicePairingRequest,
    },
    presence::PresenceSnapshotResponse,
    state::AppState,
};

/// `POST /api/onboarding/devices/pairing-codes` — issue a one-time device pairing code.
pub async fn create_device_pairing_code(
    State(state): State<AppState>,
    Json(req): Json<CreateDevicePairingCodeRequest>,
) -> Result<(StatusCode, Json<DevicePairingCodeResponse>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(crate::onboarding::create_device_pairing_code(&state, req).await?),
    ))
}

/// `POST /api/onboarding/devices/redeem` — redeem a pairing code and trust a remote device.
pub async fn redeem_device_pairing_code(
    State(state): State<AppState>,
    Json(req): Json<RedeemDevicePairingRequest>,
) -> Result<(StatusCode, Json<DeviceResponse>), ApiError> {
    Ok((
        StatusCode::CREATED,
        Json(crate::onboarding::redeem_device_pairing_code(&state, req).await?),
    ))
}

/// `GET /api/presence` — inspect gateway, client, and device presence.
pub async fn presence_snapshot(State(state): State<AppState>) -> Json<PresenceSnapshotResponse> {
    Json(crate::presence::snapshot_presence(&state).await)
}

/// `DELETE /api/presence/devices/:id` — close a device's connection from
/// the gateway's side and mark it disconnected.
pub async fn disconnect_device(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    if crate::device::disconnect_device(&state, &id).await {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found_str("device", &id))
    }
}

/// `GET /api/devices` — list local and attached devices.
pub async fn list_devices(State(state): State<AppState>) -> Json<DeviceListResponse> {
    Json(crate::device::list_devices(&state).await)
}

/// `POST /api/devices/register` — attach a remote device.
pub async fn register_device(
    State(state): State<AppState>,
    Json(request): Json<RegisterDeviceRequest>,
) -> Result<(StatusCode, Json<DeviceResponse>), ApiError> {
    if request.device_id.trim().is_empty() {
        return Err(ApiError::validation(
            "device id must not be empty".to_string(),
        ));
    }
    if request.shared_token_secret_ref.trim().is_empty() {
        return Err(ApiError::validation(
            "device shared_token_secret_ref must not be empty".to_string(),
        ));
    }

    let device = crate::device::register_remote_device(&state, request).await?;
    Ok((
        StatusCode::CREATED,
        Json(crate::device::device_response(device)),
    ))
}
