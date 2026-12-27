//! Model providers: the models one offers, saved or still a draft, and
//! signing in to and out of one that takes a subscription sign-in.

use axum::extract::{Query, State};

use swage_core::GatewayError;
use swage_protocol::client::settings::{
    CheckModelRequest, ModelCheckResponse, ModelDiscoveryQuery,
};

use crate::{
    config_change::{ConfigChangeCaller, RouteCaller},
    error::{ApiError, Json, Path},
    installed_program::{account, codex, program::Program},
    settings::SaveProviderSettings,
    state::AppState,
};

/// `POST /api/settings/providers/{id}/models/refresh` — read the saved
/// provider's models and save what its listing now says. A listing that changes the catalogue is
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

/// `POST /api/settings/providers/{id}/models/check` — ask one of the saved
/// provider's models what it does, and keep what is found.
pub async fn check_provider_model(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(provider_id): Path<String>,
    Json(request): Json<CheckModelRequest>,
) -> Result<Json<ModelCheckResponse>, ApiError> {
    let work = crate::work_behind::of_caller(&state, &caller).await?;
    Ok(Json(
        crate::settings::model_check::check_model(
            &state,
            &provider_id,
            &request.model_id,
            work.requested().to_vec(),
        )
        .await?,
    ))
}

pub async fn describe_provider_capabilities(
    Json(request): Json<swage_protocol::client::settings::ProviderCapabilitiesRequest>,
) -> Result<Json<swage_protocol::client::settings::ProviderCapabilitiesResponse>, ApiError> {
    Ok(Json(crate::settings::describe_provider_capabilities(
        request,
    )?))
}

/// The program that keeps the sign-in of a provider that takes one, and the
/// provider's entry.
fn signs_in_through(
    state: &AppState,
    provider_id: &str,
) -> Result<(Program, swage_config::ProviderEndpointConfig), ApiError> {
    let config = state.active_config();
    let provider = config
        .providers
        .entries
        .get(provider_id)
        .ok_or_else(|| ApiError::not_found_str("provider", provider_id))?;
    let program =
        Program::of(&provider.protocol).ok_or_else(|| sign_in_unsupported(provider_id))?;
    Ok((program, provider.clone()))
}

fn sign_in_unsupported(provider_id: &str) -> ApiError {
    ApiError::from(GatewayError::SignInUnsupported(provider_id.to_string()))
}

/// Refuse a provider whose sign-in Swage cannot start or end.
fn ensure_sign_in_from_here(state: &AppState, provider_id: &str) -> Result<(), ApiError> {
    match signs_in_through(state, provider_id)? {
        // The person signs in to any other at a terminal.
        (Program::Codex, _) => Ok(()),
        (Program::Antigravity | Program::ClaudeCode, _) => Err(sign_in_unsupported(provider_id)),
    }
}

pub async fn provider_sign_in_state(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
) -> Result<Json<swage_protocol::client::provider_signin::ProviderSignInState>, ApiError> {
    let (program, provider) = signs_in_through(&state, &provider_id)?;
    let read = account::sign_in_state(&state, program, &provider).await;
    Ok(Json(read.map_err(|error| {
        ApiError::from(GatewayError::ProviderRuntimeUnavailable(error))
    })?))
}

pub async fn start_provider_sign_in(
    State(state): State<AppState>,
    Path(provider_id): Path<String>,
    Json(request): Json<swage_protocol::client::provider_signin::StartProviderSignInRequest>,
) -> Result<Json<swage_protocol::client::provider_signin::StartProviderSignInResponse>, ApiError> {
    ensure_sign_in_from_here(&state, &provider_id)?;
    Ok(Json(codex::start_sign_in(&state, request).await.map_err(
        |error| ApiError::from(GatewayError::SignInFailed(error)),
    )?))
}

/// Sign the provider out and record whose change it was, the person's or
/// the agent's the route serves.
pub async fn provider_sign_out(
    State(state): State<AppState>,
    caller: RouteCaller,
    Path(provider_id): Path<String>,
) -> Result<Json<swage_protocol::client::provider_signin::ProviderSignInState>, ApiError> {
    ensure_sign_in_from_here(&state, &provider_id)?;
    let signed_out = codex::sign_out(&state)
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use swage_config::{Protocol, ProviderEndpointConfig, ResolvedConfig};
    use swage_protocol::client::provider_signin::{
        ProviderSignInStatus, StartProviderSignInRequest,
    };

    /// Stands in for Claude Code, answering what is asked of it between
    /// turns.
    const PROGRAM: &str = r#"#!/bin/sh
case "$*" in
*"auth status") echo '{"loggedIn": true, "authMethod": "claude.ai", "apiProvider": "firstParty", "email": "someone@example.com"}' ;;
*) read -r asked
   echo '{"type":"control_response","response":{"response":{"models":[{"value":"opus","displayName":"Opus"}]}}}' ;;
esac
"#;

    fn state_with(command: &std::path::Path) -> AppState {
        let mut config = ResolvedConfig::default();
        config.providers.entries.insert(
            "subscription".into(),
            ProviderEndpointConfig {
                protocol: Protocol::ClaudeSubscription,
                command: Some(command.to_str().unwrap().to_owned()),
                ..Default::default()
            },
        );
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        )
    }

    /// The program answers for its own sign-in and models, and Swage neither
    /// starts nor ends a sign-in it does not keep.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_installed_program_answers_for_its_sign_in_and_models() {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("program");
        swage_sandbox::fixtures::write_executable(&program, PROGRAM);
        let state = state_with(&program);
        let id = || Path("subscription".to_owned());

        let Ok(Json(signed_in)) = provider_sign_in_state(State(state.clone()), id()).await else {
            panic!("the program says who is signed in");
        };
        assert!(matches!(signed_in.status, ProviderSignInStatus::SignedIn));
        assert_eq!(
            signed_in.account.unwrap().email.as_deref(),
            Some("someone@example.com")
        );

        let listed = crate::settings::discover_models(&state, "subscription".into(), None, None)
            .await
            .unwrap();
        assert_eq!(listed.models.len(), 1);
        assert_eq!(listed.models[0].id, "opus");

        let Err(started) = start_provider_sign_in(
            State(state.clone()),
            id(),
            Json(StartProviderSignInRequest::default()),
        )
        .await
        else {
            panic!("the person signs in at a terminal");
        };
        assert_eq!(
            started.into_response().status(),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert!(
            provider_sign_out(State(state), RouteCaller::default(), id())
                .await
                .is_err()
        );
    }

    /// Whoever a program calls can repeat the key it was handed, which the
    /// Providers page then shows no more than a turn does.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_a_program_repeats_is_not_shown_where_it_gives_no_models() {
        use crate::installed_program::process::Launcher;

        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("program");
        swage_sandbox::fixtures::write_executable(
            &program,
            "#!/bin/sh\nread -r asked\necho 'no such key as handed-over-9Xw4' >&2\nsleep 0.5\n",
        );
        let state = state_with(&program);
        state.installed_programs.conceal("handed-over-9Xw4");
        let refused = crate::settings::discover_models(&state, "subscription".into(), None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(refused.contains("no such key as"), "{refused}");
        assert!(!refused.contains("handed-over-9Xw4"), "{refused}");
    }

    /// Listing a program's models runs it, so a program a request names and
    /// no saved provider does is not run.
    #[tokio::test]
    async fn a_program_no_saved_provider_names_is_not_run() {
        let folder = tempfile::tempdir().unwrap();
        let ran = folder.path().join("ran");
        let program = folder.path().join("program");
        swage_sandbox::fixtures::write_executable(
            &program,
            &format!("#!/bin/sh\ntouch '{}'\n", ran.display()),
        );
        let state = state_with(std::path::Path::new("/saved/program"));
        let draft = serde_json::from_value(serde_json::json!({
            "protocol": "claude-subscription", "command": program,
        }))
        .unwrap();
        let refused =
            crate::settings::discover_models(&state, "subscription".into(), None, Some(draft))
                .await
                .unwrap_err();
        assert!(refused.to_string().contains("save this provider"));
        assert!(!ran.exists());
    }
}
