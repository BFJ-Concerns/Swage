//! Model providers: the models one offers, saved or still a draft, and
//! signing in to and out of one that takes a subscription sign-in.

use axum::extract::{Query, State};

use swage_core::GatewayError;
use swage_protocol::client::settings::ModelDiscoveryQuery;

use crate::{
    config_change::{ConfigChangeCaller, RouteCaller},
    error::{ApiError, Json, Path},
    settings::SaveProviderSettings,
    state::AppState,
};

/// The saved provider's models. A listing that changes the catalogue is
/// recorded against the agent that asked, or, for a person at the
/// Providers page, as the gateway following the listing.
pub async fn discover_provider_models(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(provider_id): Path<String>,
    Query(query): Query<ModelDiscoveryQuery>,
) -> Result<Json<crate::settings::ModelDiscoveryResponse>, ApiError> {
    let recorded_as = match caller.agent() {
        Some(_) => caller.config_change(),
        None => ConfigChangeCaller::MODEL_LISTING,
    };
    Ok(Json(
        crate::settings::discover_models_for(&state, provider_id, query.q, None, recorded_as)
            .await?,
    ))
}

pub async fn discover_draft_provider_models(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
    Query(query): Query<ModelDiscoveryQuery>,
    Json(provider): Json<SaveProviderSettings>,
) -> Result<Json<crate::settings::ModelDiscoveryResponse>, ApiError> {
    Ok(Json(
        crate::settings::discover_models(&state, provider_id, query.q, Some(provider)).await?,
    ))
}

pub async fn describe_provider_capabilities(
    Json(request): Json<swage_protocol::client::settings::ProviderCapabilitiesRequest>,
) -> Result<Json<swage_protocol::client::settings::ProviderCapabilitiesResponse>, ApiError> {
    Ok(Json(crate::settings::describe_provider_capabilities(
        request,
    )?))
}

fn ensure_codex_provider(state: &AppState, provider_id: &str) -> Result<(), ApiError> {
    let config = state.active_config();
    let provider = config
        .providers
        .entries
        .get(provider_id)
        .ok_or_else(|| ApiError::not_found_str("provider", provider_id))?;
    if provider.protocol != swage_config::Protocol::Codex {
        return Err(ApiError::from(GatewayError::SignInUnsupported(
            provider_id.to_string(),
        )));
    }
    Ok(())
}

pub async fn provider_sign_in_state(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
) -> Result<Json<swage_protocol::client::provider_signin::ProviderSignInState>, ApiError> {
    ensure_codex_provider(&state, &provider_id)?;
    Ok(Json(crate::codex::sign_in_state(&state).await.map_err(
        |error| ApiError::from(GatewayError::ProviderRuntimeUnavailable(error)),
    )?))
}

pub async fn start_provider_sign_in(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
    Json(request): Json<swage_protocol::client::provider_signin::StartProviderSignInRequest>,
) -> Result<Json<swage_protocol::client::provider_signin::StartProviderSignInResponse>, ApiError> {
    ensure_codex_provider(&state, &provider_id)?;
    Ok(Json(
        crate::codex::start_sign_in(&state, request)
            .await
            .map_err(|error| ApiError::from(GatewayError::SignInFailed(error)))?,
    ))
}

/// Sign the provider out and record whose change it was, the person's or
/// the agent's the route serves.
pub async fn provider_sign_out(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(provider_id): Path<String>,
) -> Result<Json<swage_protocol::client::provider_signin::ProviderSignInState>, ApiError> {
    ensure_codex_provider(&state, &provider_id)?;
    let signed_out = crate::codex::sign_out(&state)
        .await
        .map_err(|error| ApiError::from(GatewayError::SignInFailed(error)))?;
    let (source, session_id) = caller.config_change().audit_fields();
    crate::config_change::record_config_change(
        &state,
        crate::config_change::ConfigChange {
            entity_kind: swage_tool::configuration::MODEL_PROVIDER.kind(),
            entity_id: &provider_id,
            action: "sign_out_provider",
            source,
            session_id,
            summary: "Signed the provider out",
            prior_state: None,
            new_state: serde_json::to_value(&signed_out).ok(),
        },
    )
    .await?;
    Ok(Json(signed_out))
}
