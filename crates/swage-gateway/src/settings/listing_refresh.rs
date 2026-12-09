//! Following each provider's model listing.
//!
//! What a listing declares about a model is kept on the model's catalogue
//! row (`listed`), in the configuration file beside the model's own
//! settings, so a gateway that cannot reach the listing still serves the
//! model with what was last listed. A listing is read again:
//!
//! - when Settings discovers a saved provider's models;
//! - as the gateway starts, in the background, and every
//!   [`REFRESH_INTERVAL`] after that, for every provider a catalogue row
//!   names.
//!
//! Following a listing rewrites only the rows' `listed` values, never the
//! model's own settings, which go on overriding them. A row whose model the
//! listing no longer names keeps what was last listed, is marked
//! `missing_from_listing`, and stays in the catalogue until someone removes
//! it; the mark clears when the listing names the model again. Each change
//! is written through [`super::change_settings`], which records the
//! provider's rows before and after in the audit trail. A listing that
//! cannot be read changes nothing, and the failure is logged.
//!
//! A Codex provider's listing comes from its App Server, which a refresh
//! does not start; it is followed when Settings discovers its models. A
//! Google provider has no listing Swage reads: its discovery lists the
//! catalogue's own rows.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use swage_protocol::client::settings::{DiscoveredModel, ListedCapabilities};

use super::{SettingsEdit, SettingsEntity, change_settings, provider_for_discovery};
use crate::config_change::ConfigChangeCaller;
use crate::error::ApiError;
use crate::state::AppState;

/// How often every provider's listing is read again.
pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// Whether discovery on `protocol` reads a listing the provider serves,
/// rather than the catalogue's own rows.
pub(crate) fn reads_a_listing(protocol: &swage_config::Protocol) -> bool {
    !matches!(protocol, swage_config::Protocol::Google)
}

/// What following a listing did to one catalogue row.
#[derive(Debug, PartialEq, Eq)]
enum RowChange {
    /// The listing declares something other than the row last held.
    Declared,
    /// The listing no longer names the row's model.
    Missing,
}

/// Bring one row's listing values in line with `listing`.
fn follow_row(
    model_id: &str,
    listed: &mut ListedCapabilities,
    missing_from_listing: &mut bool,
    listing: &[DiscoveredModel],
) -> Option<RowChange> {
    match listing.iter().find(|model| model.id == model_id) {
        Some(model) => {
            if *listed == model.listed && !*missing_from_listing {
                return None;
            }
            listed.clone_from(&model.listed);
            *missing_from_listing = false;
            Some(RowChange::Declared)
        }
        None if *missing_from_listing => None,
        None => {
            *missing_from_listing = true;
            Some(RowChange::Missing)
        }
    }
}

/// Bring every catalogue row on `provider_id` in line with what `listing`
/// declares, recording the change in the audit trail. `queried` is the
/// provider entry the listing was read from: where the saved provider no
/// longer reaches the same endpoint by the time the rows are edited, the
/// listing describes another endpoint's models and is dropped. Returns
/// whether any row changed; a listing that matches what the rows hold
/// writes nothing.
pub(crate) async fn follow_listing(
    state: &AppState,
    provider_id: &str,
    queried: &swage_config::ProviderEndpointConfig,
    listing: &[DiscoveredModel],
) -> Result<bool, ApiError> {
    let config = state.active_config();
    let would_change = config
        .models
        .entries
        .values()
        .filter(|row| row.provider_id == provider_id)
        .any(|row| {
            let (mut listed, mut missing) = (row.listed.clone(), row.missing_from_listing);
            follow_row(&row.model_id, &mut listed, &mut missing, listing).is_some()
        });
    if !would_change {
        return Ok(false);
    }
    let mut superseded = false;
    let changed = change_settings(
        state,
        ConfigChangeCaller::MODEL_LISTING,
        SettingsEntity::ModelProvider(provider_id),
        |document| {
            let saved = document
                .providers
                .get(provider_id)
                .cloned()
                .map(super::save_provider_into_endpoint_config)
                .transpose()?;
            if !saved.is_some_and(|saved| super::same_endpoint(&saved, queried)) {
                superseded = true;
                return Err(ApiError::conflict(format!(
                    "provider {provider_id} changed while its listing was read"
                )));
            }
            let mut changes: Vec<String> = Vec::new();
            let mut rows: Vec<_> = document
                .models
                .iter_mut()
                .filter(|(_, row)| row.provider_id == provider_id)
                .collect();
            rows.sort_by(|a, b| a.0.cmp(b.0));
            for (key, row) in rows {
                match follow_row(
                    &row.model_id,
                    &mut row.listed,
                    &mut row.missing_from_listing,
                    listing,
                ) {
                    Some(RowChange::Declared) => {
                        changes.push(format!("model {key} takes what the listing declares"));
                    }
                    Some(RowChange::Missing) => {
                        changes.push(format!(
                            "model {key} is missing from the listing and keeps what it last declared"
                        ));
                    }
                    None => {}
                }
            }
            Ok(SettingsEdit {
                action: "follow_model_listing",
                summary: format!(
                    "Provider {provider_id}'s model listing changed: {}",
                    changes.join("; ")
                ),
            })
        },
    )
    .await;
    match changed {
        Ok(_) => Ok(true),
        Err(_) if superseded => Ok(false),
        Err(error) => Err(error),
    }
}

/// Read the listing of every provider a catalogue row names, and follow
/// each one that could be read. `shutdown` abandons a listing still being
/// read, and the providers not yet reached; a listing already being
/// written to the catalogue is finished and recorded first.
pub(crate) async fn refresh_every_listing(state: &AppState, shutdown: &CancellationToken) {
    let config = state.active_config();
    let mut provider_ids: Vec<&String> = config
        .providers
        .entries
        .iter()
        .filter(|(_, provider)| {
            reads_a_listing(&provider.protocol)
                && provider.protocol != swage_config::Protocol::Codex
        })
        .map(|(id, _)| id)
        .filter(|id| {
            config
                .models
                .entries
                .values()
                .any(|row| &row.provider_id == *id)
        })
        .collect();
    provider_ids.sort();
    for provider_id in provider_ids {
        let read = tokio::select! {
            () = shutdown.cancelled() => return,
            read = fetch_listing(state, provider_id) => read,
        };
        if let Err(error) = match read {
            Ok((provider, listing)) => follow_listing(state, provider_id, &provider, &listing)
                .await
                .map(|_| ()),
            Err(error) => Err(error),
        } {
            tracing::warn!(
                provider = %provider_id,
                %error,
                "following the provider's model listing failed"
            );
        }
    }
}

async fn fetch_listing(
    state: &AppState,
    provider_id: &str,
) -> Result<(swage_config::ProviderEndpointConfig, Vec<DiscoveredModel>), ApiError> {
    let config = state.active_config();
    let provider =
        provider_for_discovery(&state.config_root, &config.providers, provider_id).await?;
    let listing = super::list_models(state, provider_id, &provider, None).await?;
    Ok((provider, listing))
}

/// Follow every provider's listing as the gateway starts, then every
/// [`REFRESH_INTERVAL`], until `shutdown`.
pub(crate) fn spawn_periodic_refresh(
    state: AppState,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    crate::background_loop::spawn_periodic_loop(
        REFRESH_INTERVAL,
        shutdown.clone(),
        "model listing refresh failed",
        move || {
            let state = state.clone();
            let shutdown = shutdown.clone();
            async move {
                refresh_every_listing(&state, &shutdown).await;
                Ok(())
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    use swage_core::ScopeLocation;
    use swage_storage::{SqliteStorage, Storage, TopicStore};

    use crate::test_support::SwageHomeGuard;

    /// An OpenAI-compatible endpoint whose listing the test changes as it
    /// goes; `None` answers 500.
    async fn listing_endpoint(
        listing: Arc<Mutex<Option<Value>>>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let endpoint = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(move || {
                let listing = listing.lock().unwrap().clone();
                async move {
                    match listing {
                        Some(body) => axum::response::IntoResponse::into_response(axum::Json(body)),
                        None => axum::response::IntoResponse::into_response(
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        ),
                    }
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        (base_url, server)
    }

    async fn configured(base_url: &str) -> (AppState, SwageHomeGuard) {
        let home = SwageHomeGuard::new();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            storage as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let document = serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {"local": {"protocol": "openai", "base_url": base_url}},
            "default_model": "local:vision",
            "models": {
                "local:vision": {
                    "provider_id": "local", "model_id": "vision", "aliases": [],
                    "capabilities": {"reads_images": false}
                }
            },
            "generation_presets": {},
        }))
        .unwrap();
        crate::settings::save_settings(&state, document)
            .await
            .unwrap();
        (state, home)
    }

    async fn listing_changes(state: &AppState) -> Vec<swage_storage::AuditEvent> {
        state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.metadata["source"] == "model_listing")
            .collect()
    }

    /// Discovery of a saved provider writes what its listing declares onto
    /// the row, leaves the owner's own setting standing over it, keeps it in
    /// the configuration file, and records the change; a periodic refresh
    /// marks a model the listing drops without deleting it, and a listing
    /// that cannot be read changes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_is_followed_without_touching_the_owners_settings() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [{
            "id": "vision",
            "meta": {"llamaswap": {
                "input": ["text", "image"], "context": 65536, "tools": false,
                "reasoning_toggle": "enable_thinking"
            }}
        }]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, home) = configured(&base_url).await;

        let response = crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();
        assert_eq!(response.models.len(), 1);

        let row = &state.active_config().models.entries["local:vision"];
        assert_eq!(row.listed.context_window, Some(65536));
        assert_eq!(row.listed.reads_images, Some(true));
        assert_eq!(row.listed.supports_tools, Some(false));
        assert_eq!(
            row.listed.effort,
            Some(swage_core::EffortCapability::Switch)
        );
        // The owner's own answer stands over the listing's.
        assert_eq!(row.capabilities.reads_images, Some(false));
        let protocol = swage_config::Protocol::OpenAi;
        assert!(!row.reads_images(&protocol).answer);
        assert_eq!(
            row.supports_tools(&protocol).source,
            swage_config::CapabilitySource::Listing
        );

        let reloaded = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        assert_eq!(reloaded.models.entries["local:vision"].listed, row.listed);

        let changes = listing_changes(&state).await;
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].entity_id, "local");
        assert_eq!(changes[0].metadata["action"], "follow_model_listing");
        // The record holds the provider's models before and after.
        let mentions_listing = |state: &Value| state.to_string().contains("65536");
        assert!(!mentions_listing(&changes[0].metadata["prior_state"]));
        assert!(mentions_listing(&changes[0].metadata["new_state"]));

        // The same listing again writes and records nothing.
        crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();
        assert_eq!(listing_changes(&state).await.len(), 1);

        // A search follows the whole listing, so a model it filters out
        // is not marked missing.
        let searched =
            crate::settings::discover_models(&state, "local".into(), Some("nothing".into()), None)
                .await
                .unwrap();
        assert!(searched.models.is_empty());
        assert!(!state.active_config().models.entries["local:vision"].missing_from_listing);
        assert_eq!(listing_changes(&state).await.len(), 1);

        // A listing that cannot be read leaves a listed model as it stands.
        *listing.lock().unwrap() = None;
        refresh_every_listing(&state, &CancellationToken::new()).await;
        let row = &state.active_config().models.entries["local:vision"];
        assert!(!row.missing_from_listing);
        assert_eq!(row.listed.context_window, Some(65536));
        assert_eq!(listing_changes(&state).await.len(), 1);

        // A listing that no longer names the model marks it and keeps it.
        *listing.lock().unwrap() = Some(json!({"data": []}));
        refresh_every_listing(&state, &CancellationToken::new()).await;
        let row = &state.active_config().models.entries["local:vision"];
        assert!(row.missing_from_listing);
        assert_eq!(row.listed.context_window, Some(65536));
        let changes = listing_changes(&state).await;
        assert_eq!(changes.len(), 2);
        assert!(
            changes.iter().any(|change| {
                change.metadata["new_state"]
                    .to_string()
                    .contains("\"missing_from_listing\":true")
            }),
            "the record shows the model marked missing"
        );
        server.abort();
    }

    /// Discovery for a draft naming another endpoint reads that endpoint
    /// but writes nothing onto the saved provider's rows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_draft_for_another_endpoint_is_not_followed() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [{
            "id": "vision", "meta": {"llamaswap": {"tools": false}}
        }]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        let draft = serde_json::from_value(json!({
            "protocol": "openai", "base_url": base_url
        }))
        .unwrap();
        let response = crate::settings::discover_models(&state, "local".into(), None, Some(draft))
            .await
            .unwrap();
        assert_eq!(response.models[0].listed.supports_tools, Some(false));
        assert!(
            state.active_config().models.entries["local:vision"]
                .listed
                .is_empty()
        );
        assert!(listing_changes(&state).await.is_empty());
        server.abort();
    }

    /// A listing read from an endpoint the saved provider no longer reaches
    /// — the provider was edited while the listing was read — is dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_from_an_endpoint_since_replaced_is_dropped() {
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        let mut queried = state.active_config().providers.entries["local"].clone();
        queried.base_url = Some("http://127.0.0.1:10/v1".into());
        let listing = vec![DiscoveredModel {
            id: "vision".into(),
            listed: listed("Vision"),
        }];

        let changed = follow_listing(&state, "local", &queried, &listing)
            .await
            .unwrap();

        assert!(!changed);
        assert!(
            state.active_config().models.entries["local:vision"]
                .listed
                .is_empty()
        );
        assert!(listing_changes(&state).await.is_empty());
    }

    /// What a listing declared stays with the endpoint it was read from: a
    /// provider saved with another address drops it from its models.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_provider_moved_to_another_endpoint_drops_what_was_listed() {
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        let queried = state.active_config().providers.entries["local"].clone();
        let listing = vec![DiscoveredModel {
            id: "vision".into(),
            listed: listed("Vision"),
        }];
        assert!(
            follow_listing(&state, "local", &queried, &listing)
                .await
                .unwrap()
        );

        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::ModelProvider("local"),
            |document| {
                document.providers.get_mut("local").unwrap().base_url =
                    Some("http://127.0.0.1:10/v1".into());
                Ok(super::super::SettingsEdit {
                    action: "update_provider",
                    summary: "moved".into(),
                })
            },
        )
        .await
        .unwrap();

        let row = &state.active_config().models.entries["local:vision"];
        assert!(row.listed.is_empty(), "{:?}", row.listed);
        assert!(!row.missing_from_listing);
    }

    /// What a listing declared is for the model it was read for: a row
    /// saved naming another upstream model drops it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_renamed_to_another_upstream_model_drops_what_was_listed() {
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        let queried = state.active_config().providers.entries["local"].clone();
        let listing = vec![DiscoveredModel {
            id: "vision".into(),
            listed: listed("Vision"),
        }];
        assert!(
            follow_listing(&state, "local", &queried, &listing)
                .await
                .unwrap()
        );

        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::ModelProvider("local"),
            |document| {
                document.models.get_mut("local:vision").unwrap().model_id = "other".into();
                Ok(super::super::SettingsEdit {
                    action: "update_model",
                    summary: "renamed".into(),
                })
            },
        )
        .await
        .unwrap();

        let row = &state.active_config().models.entries["local:vision"];
        assert!(row.listed.is_empty(), "{:?}", row.listed);
        assert!(!row.missing_from_listing);
    }

    fn listed(name: &str) -> ListedCapabilities {
        ListedCapabilities {
            name: Some(name.into()),
            supports_tools: Some(false),
            ..ListedCapabilities::default()
        }
    }

    #[test]
    fn a_row_takes_a_changed_listing_and_is_marked_once_when_the_listing_drops_it() {
        let listing = vec![DiscoveredModel {
            id: "m".into(),
            listed: listed("M"),
        }];
        let (mut held, mut missing) = (ListedCapabilities::default(), false);
        assert_eq!(
            follow_row("m", &mut held, &mut missing, &listing),
            Some(RowChange::Declared)
        );
        assert_eq!(held, listed("M"));
        assert_eq!(follow_row("m", &mut held, &mut missing, &listing), None);

        assert_eq!(
            follow_row("m", &mut held, &mut missing, &[]),
            Some(RowChange::Missing)
        );
        assert!(missing);
        // What was last listed is kept, and the mark is made once.
        assert_eq!(held, listed("M"));
        assert_eq!(follow_row("m", &mut held, &mut missing, &[]), None);

        assert_eq!(
            follow_row("m", &mut held, &mut missing, &listing),
            Some(RowChange::Declared)
        );
        assert!(!missing);
    }
}
