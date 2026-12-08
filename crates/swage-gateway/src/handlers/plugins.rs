//! Installed plugins (`/api/plugins`): listing them, installing a package,
//! enabling one for the install or a topic and keeping its settings; and a
//! plugin's control invoked on a conversation's reply.

use axum::extract::{Query, State};

use swage_core::GatewayError;
use swage_protocol::client::error::ErrorCode;
use swage_protocol::client::plugin::{
    InstallPluginRequest, InvokeOfferedReplyControlRequest, InvokeReplyControlRequest,
    PluginEnablementRequest, PluginListResponse, PluginSettingsQuery, PluginSettingsSectionValues,
    PluginSummary, ReplyControlOffers, ReplyControlOutcome, SavePluginSettingsSection,
    SetPluginSecretBinding,
};
use uuid::Uuid;

use crate::{
    config_change::ConfigChangeCaller,
    error::{ApiError, Json, Path},
    state::AppState,
};

/// `GET /api/plugins` — the installed plugins with what each provides,
/// its grants, secrets, revisions and where it is enabled.
pub async fn list_plugins(
    State(state): State<AppState>,
) -> Result<Json<PluginListResponse>, ApiError> {
    state
        .plugins
        .list()
        .await
        .map(Json)
        .map_err(plugin_service_error)
}

/// `POST /api/plugins` — install a package from a directory on this host as
/// a new revision of its plugin, serving where the plugin is enabled.
pub async fn install_plugin(
    State(state): State<AppState>,
    Json(request): Json<InstallPluginRequest>,
) -> Result<Json<PluginSummary>, ApiError> {
    let source = std::path::PathBuf::from(request.source_path.trim());
    if source.as_os_str().is_empty() {
        return Err(ApiError::validation(
            "source_path must name the package directory".to_string(),
        ));
    }
    let reserved = crate::plugin::built_in_tool_names(&state);
    let outcome = state.plugins.install(&source, &reserved, None).await;
    Ok(Json(outcome.map_err(plugin_service_error)?))
}

/// `PUT /api/plugins/{name}/enablement` — enable or disable a plugin for the
/// install or for one topic. Enablement is read at each turn, so no
/// dispatcher rebuild is needed.
pub async fn set_plugin_enablement(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(request): Json<PluginEnablementRequest>,
) -> Result<Json<PluginSummary>, ApiError> {
    if let Some(topic_id) = request.topic_id {
        state
            .topic_store
            .get(topic_id)
            .await
            .map_err(|e| ApiError::from(GatewayError::Storage(e)))?
            .ok_or(ApiError::from(GatewayError::TopicNotFound { id: topic_id }))?;
    }
    let summary = state
        .plugins
        .set_enablement(&name, request.topic_id, request.enabled, None)
        .await
        .map_err(plugin_service_error)?;
    Ok(Json(summary))
}

/// Grant or revoke one declared secret on the revision shown in Settings.
pub async fn set_plugin_secret_binding(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(request): Json<SetPluginSecretBinding>,
) -> Result<Json<PluginSummary>, ApiError> {
    state
        .plugins
        .set_secret_binding(&name, request)
        .await
        .map(Json)
        .map_err(plugin_service_error)
}

/// Read the section defaults or the effective values for a catalogue key.
pub async fn get_plugin_settings_section(
    State(state): State<AppState>,
    Path((name, section)): Path<(String, String)>,
    Query(query): Query<PluginSettingsQuery>,
) -> Result<Json<PluginSettingsSectionValues>, ApiError> {
    crate::plugin::settings::read(&state, &name, &section, query.key.as_deref())
        .await
        .map(Json)
        .map_err(plugin_service_error)
}

/// Replace the section defaults or change an override against the named revision.
pub async fn save_plugin_settings_section(
    State(state): State<AppState>,
    Path((name, section)): Path<(String, String)>,
    Query(query): Query<PluginSettingsQuery>,
    Json(values): Json<SavePluginSettingsSection>,
) -> Result<Json<PluginSettingsSectionValues>, ApiError> {
    crate::plugin::settings::save(
        &state,
        &name,
        &section,
        query.key.as_deref(),
        values,
        ConfigChangeCaller::OPERATOR_HTTP,
    )
    .await
    .map(Json)
    .map_err(plugin_service_error)
}

pub async fn list_reply_controls(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
) -> Result<Json<ReplyControlOffers>, ApiError> {
    crate::plugin::reply_control::list_offered(&state, session_id)
        .await
        .map(Json)
        .map_err(reply_control_error)
}

pub async fn invoke_offered_reply_control(
    State(state): State<AppState>,
    Path((session_id, message_id, function)): Path<(Uuid, Uuid, String)>,
    Json(request): Json<InvokeOfferedReplyControlRequest>,
) -> Result<Json<ReplyControlOutcome>, ApiError> {
    crate::plugin::reply_control::invoke_offered(&state, session_id, message_id, &function, request)
        .await
        .map(Json)
        .map_err(reply_control_error)
}

/// `POST /api/conversations/{id}/messages/{message_id}/reply-controls/{plugin}/{control}`
/// — run a plugin's control on an assistant reply of the conversation.
pub async fn invoke_reply_control(
    State(state): State<AppState>,
    Path((session_id, message_id, plugin, control)): Path<(Uuid, Uuid, String, String)>,
    Json(request): Json<InvokeReplyControlRequest>,
) -> Result<Json<ReplyControlOutcome>, ApiError> {
    use crate::plugin::reply_control::{ReplyControlCall, invoke};
    invoke(
        &state,
        ReplyControlCall {
            session_id,
            message_id,
            plugin: &plugin,
            control: &control,
            request,
        },
    )
    .await
    .map(Json)
    .map_err(reply_control_error)
}

fn reply_control_error(error: crate::plugin::reply_control::ReplyControlError) -> ApiError {
    use crate::plugin::reply_control::ReplyControlError;
    match error {
        ReplyControlError::NotFound(entity, id) => ApiError::not_found_str(entity, &id),
        ReplyControlError::Refused(message) => ApiError::validation(message),
        ReplyControlError::Stale(message) => ApiError::new(ErrorCode::Conflict, message),
        ReplyControlError::Failed(message) => ApiError::new(ErrorCode::RuntimeError, message),
        ReplyControlError::Internal(message) => ApiError::internal(message),
    }
}

fn plugin_service_error(error: crate::plugin::PluginServiceError) -> ApiError {
    use crate::plugin::PluginServiceError;
    match error {
        PluginServiceError::Refused(message) => ApiError::validation(message),
        PluginServiceError::NotFound(name) => ApiError::not_found_str("plugin", &name),
        PluginServiceError::Storage(error) => ApiError::from(GatewayError::Storage(error)),
        PluginServiceError::Unrecorded(message) => ApiError::internal(message),
        PluginServiceError::Stale(message) => ApiError::new(ErrorCode::Conflict, message),
    }
}
