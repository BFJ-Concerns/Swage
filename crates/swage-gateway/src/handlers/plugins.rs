//! Installed plugins (`/api/plugins`): listing, installing, removing,
//! enabling one for the install or a topic and keeping its settings; and a
//! plugin's control invoked on a conversation's reply.

use axum::extract::{Query, State};
use axum::http::StatusCode;

use swage_core::GatewayError;
use swage_protocol::client::error::ErrorCode;
use swage_protocol::client::plugin::{
    InstallPluginRequest, InvokeOfferedReplyControlRequest, InvokeReplyControlRequest,
    PluginControlPreview, PluginEnablementRequest, PluginListQuery, PluginListResponse,
    PluginSettingsQuery, PluginSettingsSectionValues, PluginSummary, ProviderWrapperSettings,
    ReplyControlOffers, ReplyControlOutcome, SavePluginSettingsSection,
    SaveProviderWrappersRequest, SetPluginSecretBinding, WebActionModules,
};
use uuid::Uuid;

use crate::{
    config_change::{ConfigChangeCaller, RouteCaller},
    error::{ApiError, Json, Path},
    plugin::{installation, provider_wrapper_settings},
    state::AppState,
};

/// `GET /api/plugins` — the installed plugins with what each provides,
/// its grants, secrets, revisions, where it is enabled and what became of
/// the turn-graph placements it declares.
pub async fn list_plugins(
    Query(query): Query<PluginListQuery>,
    State(state): State<AppState>,
) -> Result<Json<PluginListResponse>, ApiError> {
    installation::list_for_topic(&state, query.topic_id)
        .await
        .map(Json)
        .map_err(plugin_service_error)
}

/// `GET /api/settings/provider-wrappers` — the saved wrappers around the
/// install's provider calls, and those that can be added.
pub async fn get_provider_wrappers(
    State(state): State<AppState>,
) -> Result<Json<ProviderWrapperSettings>, ApiError> {
    provider_wrapper_settings::read(&state).await.map(Json)
}

/// `PUT /api/settings/provider-wrappers` — replace the saved wrappers,
/// which the gateway takes up at its next start.
pub async fn save_provider_wrappers(
    State(state): State<AppState>,
    caller: RouteCaller,
    Json(request): Json<SaveProviderWrappersRequest>,
) -> Result<Json<ProviderWrapperSettings>, ApiError> {
    provider_wrapper_settings::save(&state, request, caller.config_change())
        .await
        .map(Json)
}

/// Read only the package on disk. No code runs and no selection is made.
pub async fn preview_plugin_controls(
    State(state): State<AppState>,
    Json(request): Json<InstallPluginRequest>,
) -> Result<Json<PluginControlPreview>, ApiError> {
    let path = request.source_path.trim();
    if path.is_empty() {
        return Err(ApiError::validation(
            "Choose a package directory.".to_owned(),
        ));
    }
    let path = std::path::PathBuf::from(path);
    let package = tokio::task::spawn_blocking(move || swage_plugin::read_package(&path))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_err(|error| match error {
            // TOML parse errors can quote whole lines from the package.
            swage_plugin::PackageError::Manifest(swage_plugin::ManifestError::Parse(_)) => {
                ApiError::validation(
                    "Could not read plugin.toml. Check its syntax and required fields.".into(),
                )
            }
            other => ApiError::validation(other.to_string()),
        })?;
    let mut web_actions = crate::plugin::web_action::offers(&package.manifest);
    let topic_id = match request.enable {
        swage_protocol::client::plugin::PluginInstallEnablement::Topic { topic_id } => {
            Some(topic_id)
        }
        _ => None,
    };
    // What is shown is how each control stands once this package is
    // installed and enabled as asked, which is what the person agrees to.
    let prospect = crate::plugin::web_action::Prospect::Install {
        manifest: &package.manifest,
        enable: &request.enable,
    };
    crate::plugin::web_action::ControlSettings::read_with(&state, topic_id, None, Some(prospect))
        .await
        .describe(&mut web_actions);
    Ok(Json(PluginControlPreview {
        name: package.manifest.name,
        web_actions,
    }))
}

/// `POST /api/plugins` — install a package from a directory on this host as
/// a new revision of its plugin and enable it where the request says: the
/// whole install unless it names a topic or leaves enablement unchanged.
pub async fn install_plugin(
    State(state): State<AppState>,
    Json(request): Json<InstallPluginRequest>,
) -> Result<Json<PluginSummary>, ApiError> {
    installation::install_as_shown(
        &state,
        std::path::Path::new(request.source_path.trim()),
        request.enable,
        request.shown_web_actions.as_deref(),
    )
    .await
    .map(Json)
    .map_err(plugin_service_error)
}

/// `DELETE /api/plugins/{name}` — remove the package and stop its execution.
pub async fn remove_plugin(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(name): Path<String>,
) -> Result<StatusCode, ApiError> {
    // The person's removal goes ahead though their request disconnects while
    // it waits for another install to finish.
    tokio::spawn(async move { installation::remove(&state, &name, caller.config_change()).await })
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
    caller: RouteCaller,
    Path(name): Path<String>,
    Json(request): Json<SetPluginSecretBinding>,
) -> Result<Json<PluginSummary>, ApiError> {
    let summary = state
        .plugins
        .set_secret_binding(&name, request, caller.config_change())
        .await
        .map_err(plugin_service_error)?;
    Ok(Json(
        installation::with_placements(&state, summary, None).await,
    ))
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

pub async fn select_web_actions(
    State(state): State<AppState>,
    Path(session_id): Path<Uuid>,
) -> Result<Json<WebActionModules>, ApiError> {
    Ok(Json(
        crate::plugin::web_action::for_session(&state, session_id).await?,
    ))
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
        &state, &caller, session_id, message_id, &function, request,
    )
    .await
    .map_err(reply_control_error)?;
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
        &caller,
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
    Ok(Json(outcome))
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
