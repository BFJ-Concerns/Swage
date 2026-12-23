//! Installed plugins (`/api/plugins`): listing, installing, removing,
//! enabling one for the install or a topic and keeping its settings; and a
//! plugin's control invoked on a conversation's reply.

use axum::extract::{Query, State};
use axum::http::StatusCode;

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
    config_change::{ConfigChangeCaller, RouteCaller},
    error::{ApiError, Json, Path},
    plugin::installation,
    state::AppState,
};

/// `GET /api/plugins` — the installed plugins with what each provides,
/// its grants, secrets, revisions, where it is enabled and what became of
/// the turn-graph placements it declares.
pub async fn list_plugins(
    State(state): State<AppState>,
) -> Result<Json<PluginListResponse>, ApiError> {
    installation::list(&state)
        .await
        .map(Json)
        .map_err(plugin_service_error)
}

/// `POST /api/plugins` — install a package from a directory on this host as
/// a new revision of its plugin and enable it where the request says: the
/// whole install unless it names a topic or leaves enablement unchanged.
pub async fn install_plugin(
    State(state): State<AppState>,
    Json(request): Json<InstallPluginRequest>,
) -> Result<Json<PluginSummary>, ApiError> {
    installation::install(
        &state,
        std::path::Path::new(request.source_path.trim()),
        request.enable,
        None,
    )
    .await
    .map(Json)
    .map_err(plugin_service_error)
}

/// `DELETE /api/plugins/{name}` — remove the package and stop its execution.
pub async fn remove_plugin(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    // Finish stopping the package even if the request disconnects after the
    // durable removal is recorded.
    tokio::spawn(async move { state.plugins.remove(&name).await })
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_err(plugin_service_error)?;
    Ok(StatusCode::NO_CONTENT)
}

/// `PUT /api/plugins/{name}/enablement` — enable or disable a plugin for the
/// install or for one topic. Enablement is read at each turn, so no
/// dispatcher rebuild is needed.
pub async fn set_plugin_enablement(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(request): Json<PluginEnablementRequest>,
) -> Result<Json<PluginSummary>, ApiError> {
    installation::set_enablement(&state, &name, request.topic_id, request.enabled, None)
        .await
        .map(Json)
        .map_err(plugin_service_error)
}

/// Grant or revoke one declared secret on the revision shown in Settings.
pub async fn set_plugin_secret_binding(
    State(state): State<AppState>,
    Path(name): Path<String>,
    Json(request): Json<SetPluginSecretBinding>,
) -> Result<Json<PluginSummary>, ApiError> {
    let summary = state
        .plugins
        .set_secret_binding(&name, request)
        .await
        .map_err(plugin_service_error)?;
    Ok(Json(installation::with_placements(&state, summary).await))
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
    caller: RouteCaller,
    Path((session_id, message_id, function)): Path<(Uuid, Uuid, String)>,
    Json(request): Json<InvokeOfferedReplyControlRequest>,
) -> Result<Json<ReplyControlOutcome>, ApiError> {
    crate::stand_in::refuse_sending_to_own_work(&state, &caller, session_id).await?;
    let outcome = crate::plugin::reply_control::invoke_offered(
        &state, session_id, message_id, &function, request,
    )
    .await
    .map_err(reply_control_error)?;
    record_reply_control(&state, &caller, session_id, message_id, &function, &outcome).await?;
    Ok(Json(outcome))
}

/// `POST /api/conversations/{id}/messages/{message_id}/reply-controls/{plugin}/{control}`
/// — run a plugin's control on an assistant reply of the conversation.
pub async fn invoke_reply_control(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path((session_id, message_id, plugin, control)): Path<(Uuid, Uuid, String, String)>,
    Json(request): Json<InvokeReplyControlRequest>,
) -> Result<Json<ReplyControlOutcome>, ApiError> {
    crate::stand_in::refuse_sending_to_own_work(&state, &caller, session_id).await?;
    use crate::plugin::reply_control::{ReplyControlCall, invoke};
    let outcome = invoke(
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
    .map_err(reply_control_error)?;
    let named = format!("{plugin}/{control}");
    record_reply_control(&state, &caller, session_id, message_id, &named, &outcome).await?;
    Ok(Json(outcome))
}

/// A control can start a reply that runs with the conversation's own agent
/// and grants, so an agent running one stands in for the person
/// ([`crate::stand_in`]): refused its own work before, recorded after.
async fn record_reply_control(
    state: &AppState,
    caller: &RouteCaller,
    session_id: Uuid,
    message_id: Uuid,
    control: &str,
    outcome: &ReplyControlOutcome,
) -> Result<(), ApiError> {
    if let Some(started) = &outcome.started_reply {
        let behind = crate::work_behind::of_caller(state, caller).await?;
        crate::work_behind::keep(state, Some(session_id), "turn", started.turn_id, &behind).await?;
    }
    crate::stand_in::record(
        state,
        caller,
        crate::stand_in::Act {
            session_id: Some(session_id),
            entity_kind: "message",
            entity_id: message_id.to_string(),
            action: "invoke_reply_control",
            summary: format!("{} ran the reply control {control}", caller.author()),
            detail: serde_json::json!({
                "control": control,
                "started_turn_id": outcome.started_reply.as_ref().map(|reply| reply.turn_id),
            }),
        },
    )
    .await
}

fn reply_control_error(error: crate::plugin::reply_control::ReplyControlError) -> ApiError {
    use crate::plugin::reply_control::ReplyControlError;
    match error {
        ReplyControlError::NotFound("plugin", name) => plugin_not_installed(&name),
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
        PluginServiceError::NotFound(name) => plugin_not_installed(&name),
        PluginServiceError::Storage(error) => ApiError::from(GatewayError::Storage(error)),
        PluginServiceError::Stale(message) => ApiError::new(ErrorCode::Conflict, message),
        PluginServiceError::TopicNotFound(id) => ApiError::from(GatewayError::TopicNotFound { id }),
    }
}

fn plugin_not_installed(name: &str) -> ApiError {
    ApiError::new(
        ErrorCode::NotFound,
        format!("Plugin '{name}' is not installed."),
    )
}
