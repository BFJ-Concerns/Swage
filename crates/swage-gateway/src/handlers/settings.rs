//! The gateway's settings (`/api/settings`) and the security checks of the
//! install and of one topic (`/api/settings/security`,
//! `/api/topics/{id}/settings/security`).

use axum::extract::State;
use uuid::Uuid;

use crate::{
    config_change::RouteCaller,
    error::{ApiError, Json, Path},
    settings::{SaveSettingsRequest, SettingsResponse},
    state::AppState,
};

pub async fn get_settings(
    State(state): State<AppState>,
    caller: RouteCaller,
) -> Result<Json<SettingsResponse>, ApiError> {
    let settings = crate::settings::load_settings(&state).await?;
    Ok(Json(told_to(caller, settings)))
}

/// The Settings document as `caller` is told it: an agent reads providers
/// as [`crate::settings::as_told_to_an_agent`] tells them.
fn told_to(caller: RouteCaller, settings: SettingsResponse) -> SettingsResponse {
    if caller.agent().is_some() {
        crate::settings::as_told_to_an_agent(settings)
    } else {
        settings
    }
}

/// What the installation offers for each setting that names one of its own
/// things.
pub async fn get_settings_choices(
    State(state): State<AppState>,
) -> Result<Json<swage_protocol::client::settings_choices::SettingsChoicesResponse>, ApiError> {
    Ok(Json(crate::settings::choices::read(&state).await?))
}

pub async fn save_settings(
    State(state): State<AppState>,
    Json(request): Json<SaveSettingsRequest>,
) -> Result<Json<SettingsResponse>, ApiError> {
    Ok(Json(crate::settings::save_settings(&state, request).await?))
}

/// Change the settings a request names, keeping the rest as they stand.
pub async fn change_settings(
    State(state): State<AppState>,
    caller: RouteCaller,
    Json(request): Json<swage_protocol::client::settings::SettingsChangeRequest>,
) -> Result<Json<SettingsResponse>, ApiError> {
    let before = crate::question::keep_change::ways_in(&state);
    let settings = crate::settings::apply_settings_change_expecting(
        &state,
        caller.config_change(),
        if caller.agent().is_some() {
            crate::settings::ChangeMadeBy::Agent
        } else {
            crate::settings::ChangeMadeBy::Person
        },
        request.change,
        request.expecting,
    )
    .await?;
    crate::question::keep_change::ask_after_settings(&state, &caller, &before).await?;
    Ok(Json(told_to(caller, settings)))
}

pub async fn get_install_security_settings(
    State(state): State<AppState>,
) -> Result<Json<swage_protocol::client::security_settings::SecuritySettingsResponse>, ApiError> {
    Ok(Json(
        crate::security_settings::read_security_settings(
            &state,
            swage_protocol::client::security_settings::SettingsScope::Install,
        )
        .await?,
    ))
}

pub async fn save_install_security_settings(
    State(state): State<AppState>,
    Json(request): Json<swage_protocol::client::security_settings::SaveSecuritySettingsRequest>,
) -> Result<Json<swage_protocol::client::security_settings::SecuritySettingsResponse>, ApiError> {
    Ok(Json(
        crate::security_settings::save_security_settings(
            &state,
            swage_protocol::client::security_settings::SettingsScope::Install,
            request,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await?,
    ))
}

pub async fn get_topic_security_settings(
    State(state): State<AppState>,
    Path(topic_id): Path<Uuid>,
) -> Result<Json<swage_protocol::client::security_settings::SecuritySettingsResponse>, ApiError> {
    Ok(Json(
        crate::security_settings::read_security_settings(
            &state,
            swage_protocol::client::security_settings::SettingsScope::Topic { topic_id },
        )
        .await?,
    ))
}

pub async fn save_topic_security_settings(
    State(state): State<AppState>,
    Path(topic_id): Path<Uuid>,
    Json(request): Json<swage_protocol::client::security_settings::SaveSecuritySettingsRequest>,
) -> Result<Json<swage_protocol::client::security_settings::SecuritySettingsResponse>, ApiError> {
    Ok(Json(
        crate::security_settings::save_security_settings(
            &state,
            swage_protocol::client::security_settings::SettingsScope::Topic { topic_id },
            request,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await?,
    ))
}
