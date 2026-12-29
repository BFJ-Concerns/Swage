//! Following each provider's model listing.
//!
//! What a listing offers is kept in the saved listings beside the
//! configuration ([`swage_config::model_listing`]), apart from what the
//! owner wrote about any model, so a gateway that cannot reach the listing
//! still serves its models with what was last listed. The catalogue is the
//! two combined: every model a listing names is offered without anyone
//! adding it, and the owner's rows set what is offered and how. A listing
//! is read again:
//!
//! - when Settings discovers a saved provider's models;
//! - as the gateway starts, in the background, and every
//!   [`REFRESH_INTERVAL`] after that, for every provider.
//!
//! Following a listing rewrites only the saved listings, never what the
//! owner wrote. A model the listing no longer names is marked missing and
//! leaves the catalogue unless an owner row names it, in which case the row
//! stays with what was last listed; either comes back when the listing
//! names the model again. Each change is written through
//! [`super::change_catalogue`], which records the provider's models before
//! and after in the audit trail. A listing that cannot be read changes
//! nothing, and the failure is logged. Reads are followed in the order they
//! were asked for ([`ListingReads`]): one answered after a later read of the
//! same provider has been followed is dropped, so a slow answer never puts
//! back what a newer one replaced.
//!
//! The listing of a provider that runs an installed program comes from that
//! program, which a refresh does not start; it is followed when Settings
//! discovers its models.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use swage_config::model_listing::ListingChange;
use swage_protocol::client::settings::DiscoveredModel;

use super::{SettingsEdit, SettingsEntity, change_catalogue_on_publish, provider_for_discovery};
use crate::config_change::ConfigChangeCaller;
use crate::error::ApiError;
use crate::provider_keys::ProviderKeys;
use crate::question::keep_change::SaveKind;
use crate::state::AppState;

/// How often every provider's listing is read again.
pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// The order in which listings were asked for, for each provider.
#[derive(Debug, Default)]
pub(crate) struct ListingReads {
    asked: AtomicU64,
    /// The latest read of each provider's listing to have been followed.
    followed: Mutex<HashMap<String, u64>>,
}

/// One request for a provider's listing, ordered among every other.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ListingRead(u64);

impl ListingReads {
    /// Mark a listing request about to be sent.
    pub(crate) fn begin(&self) -> ListingRead {
        ListingRead(self.asked.fetch_add(1, Ordering::Relaxed) + 1)
    }

    fn accepts(&self, provider_id: &str, read: ListingRead) -> bool {
        self.followed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider_id)
            .is_none_or(|latest| read.0 >= *latest)
    }

    /// Whether `read` was asked for no earlier than the latest of
    /// `provider_id`'s reads followed so far, marking it followed if so.
    fn follow(&self, provider_id: &str, read: ListingRead) -> bool {
        let mut followed = self
            .followed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let latest = followed.entry(provider_id.to_owned()).or_default();
        if read.0 < *latest {
            return false;
        }
        *latest = read.0;
        true
    }
}

// A row may carry its own listing key as an alias. It still takes the
// provider's declarations, without creating a second catalogue entry.
fn reserved_aliases<'a>(
    provider: &str,
    model: &str,
    aliases: &'a [String],
) -> impl Iterator<Item = &'a String> + use<'a> {
    let own = swage_config::listing_key(provider, model);
    aliases.iter().filter(move |name| **name != own)
}

/// Reserve names when a listing first introduces a key. A key already
/// in a saved listing takes precedence over an alias, including when
/// recovering a conversation's model from an earlier release.
fn follow_entries<'a>(
    listings: &mut swage_config::ModelListings,
    provider_id: &str,
    queried: &swage_config::ProviderEndpointConfig,
    listing: &[DiscoveredModel],
    aliases: impl Iterator<Item = &'a String>,
) -> Vec<ListingChange> {
    let names: std::collections::HashSet<_> = aliases.collect();
    let previous = listings.for_provider(provider_id, queried);
    let entries: Vec<_> = listing
        .iter()
        .filter(|model| {
            previous.is_some_and(|old| old.models.contains_key(&model.id))
                || !names.contains(&swage_config::listing_key(provider_id, &model.id))
        })
        .map(|model| (model.id.clone(), model.listed.clone()))
        .collect();
    listings.follow(provider_id, queried, entries)
}

/// Take what `listing` offers as `provider_id`'s, recording the change in
/// the audit trail. `queried` is the provider entry the listing was read
/// from: where the saved provider no longer reaches the same endpoint by
/// the time the listing is saved, it describes another endpoint's models
/// and is dropped, as is a listing answered after a later `read` of the
/// provider was followed. Returns whether anything changed; a listing that
/// matches what was saved writes nothing. The change is recorded as the
/// gateway following a listing: [`follow_listing_for`] records it against
/// the caller who asked for the listing.
pub(crate) async fn follow_listing(
    state: &AppState,
    keys: &ProviderKeys,
    read: ListingRead,
    provider_id: &str,
    queried: &swage_config::ProviderEndpointConfig,
    listing: &[DiscoveredModel],
) -> Result<bool, ApiError> {
    follow_listing_for(
        state,
        keys,
        read,
        provider_id,
        queried,
        listing,
        ConfigChangeCaller::MODEL_LISTING,
    )
    .await
}

/// [`follow_listing`], with any change recorded against `caller`.
pub(crate) async fn follow_listing_for(
    state: &AppState,
    keys: &ProviderKeys,
    read: ListingRead,
    provider_id: &str,
    queried: &swage_config::ProviderEndpointConfig,
    listing: &[DiscoveredModel],
    caller: ConfigChangeCaller<'_>,
) -> Result<bool, ApiError> {
    {
        // Judged under the configuration lock, against the listing as saved:
        // an answer that changes nothing is still the provider's latest read
        // followed, so an older answer arriving after it is dropped.
        let _config_update = state.config_updates.lock().await;
        let active = state.active_config();
        if !active
            .providers
            .entries
            .get(provider_id)
            .is_some_and(|saved| super::same_endpoint(saved, queried))
        {
            return Ok(false);
        }
        let mut models = active.models;
        let mut unchanged = std::mem::take(&mut models.listings);
        if follow_entries(
            &mut unchanged,
            provider_id,
            queried,
            listing,
            models.every_row().flat_map(|(_, row)| {
                reserved_aliases(&row.provider_id, &row.model_id, &row.aliases)
            }),
        )
        .is_empty()
        {
            state.listing_reads.follow(provider_id, read);
            return Ok(false);
        }
    }
    let mut superseded = false;
    let mut changed = false;
    let listing_reads = state.listing_reads.clone();
    let published_provider = provider_id.to_owned();
    let followed = Box::pin(change_catalogue_on_publish(
        state,
        keys,
        caller,
        SettingsEntity::ModelProvider(provider_id),
        SaveKind::Following,
        |document, listings, _| {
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
            if !state.listing_reads.accepts(provider_id, read) {
                superseded = true;
                return Err(ApiError::conflict(format!(
                    "a later read of provider {provider_id}'s listing was followed first"
                )));
            }
            let changes: Vec<String> = follow_entries(
                listings,
                provider_id,
                queried,
                listing,
                document.models.values().flat_map(|row| {
                    reserved_aliases(&row.provider_id, &row.model_id, &row.aliases)
                }),
            )
            .into_iter()
            .map(|change| match change {
                ListingChange::Added(model) => format!("lists model {model}"),
                ListingChange::Declared(model) => {
                    format!("declares something new about model {model}")
                }
                ListingChange::Missing(model) => format!("no longer lists model {model}"),
                ListingChange::FirstRead => {
                    "was read from its endpoint for the first time".to_owned()
                }
            })
            .collect();
            changed = !changes.is_empty();
            // An install with no default model takes the first model the
            // listing offers as the save settles its default, which passes
            // over a switched-off model and keeps the owner's rows as they are.
            Ok(SettingsEdit {
                action: "follow_model_listing",
                summary: format!(
                    "Provider {provider_id}'s model listing changed: {}",
                    changes.join("; ")
                ),
            })
        },
        move || {
            listing_reads.follow(&published_provider, read);
        },
    ))
    .await;
    match followed {
        Ok(_) => Ok(changed),
        Err(_) if superseded => Ok(false),
        Err(error) => Err(error),
    }
}

/// Read every provider's listing, and follow each one that could be read,
/// reading each provider's key once through `keys` for the listing request
/// and the rebuild alike, and again before a provider's listing is read
/// where its secret has changed since; then build again the running
/// providers whose key now reads otherwise than they were built with
/// ([`crate::provider_keys::follow_key_changes`]). `shutdown` abandons a
/// listing still being read, the providers not yet reached, and that
/// closing rebuild; a listing already being written is finished and
/// recorded first.
pub(crate) async fn refresh_every_listing(
    state: &AppState,
    keys: &ProviderKeys,
    shutdown: &CancellationToken,
) {
    let config = state.active_config();
    let mut provider_ids: Vec<&String> = config
        .providers
        .entries
        .iter()
        .filter(|(_, provider)| !provider.protocol.runs_installed_program())
        .map(|(id, _)| id)
        .collect();
    provider_ids.sort();
    let work = swage_provider::live_work::LiveWork::current().unwrap_or_default();
    for provider_id in provider_ids {
        keys.forget_changed().await;
        let read = tokio::select! {
            () = shutdown.cancelled() => return,
            read = work.clone().within(fetch_listing(state, keys, provider_id)) => read,
        };
        if let Err(error) = match read {
            Ok((read, provider, listing)) => {
                follow_listing(state, keys, read, provider_id, &provider, &listing)
                    .await
                    .map(|_| ())
            }
            Err(error) => Err(error),
        } {
            tracing::warn!(
                provider = %provider_id,
                %error,
                "following the provider's model listing failed"
            );
        }
    }
    crate::provider_keys::follow_key_changes(state, keys, shutdown).await;
}

async fn fetch_listing(
    state: &AppState,
    keys: &ProviderKeys,
    provider_id: &str,
) -> Result<
    (
        ListingRead,
        swage_config::ProviderEndpointConfig,
        Vec<DiscoveredModel>,
    ),
    ApiError,
> {
    let config = state.active_config();
    let provider =
        provider_for_discovery(&state.config_root, &config.providers, provider_id).await?;
    let read = state.listing_reads.begin();
    let standing = state.provider_standings.of(provider_id, &provider);
    let listing = super::list_models(state, keys, provider_id, &provider, None).await;
    let listing = super::note_listing(state, &standing, provider_id, &provider, listing)?;
    Ok((read, provider, listing))
}

/// Follow every provider's listing as the gateway starts, then every
/// [`REFRESH_INTERVAL`], until `shutdown`. The read made as the gateway
/// starts is part of the start, and shares its keys (`startup_keys`); each
/// later read reads them afresh.
pub(crate) fn spawn_periodic_refresh(
    state: AppState,
    startup_keys: ProviderKeys,
    shutdown: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    let mut startup_keys = Some(startup_keys);
    crate::background_loop::spawn_periodic_loop(
        REFRESH_INTERVAL,
        shutdown.clone(),
        "model listing refresh failed",
        move || {
            let state = state.clone();
            let shutdown = shutdown.clone();
            let keys = startup_keys
                .take()
                .unwrap_or_else(|| ProviderKeys::new(&state.secret_manager));
            async move {
                refresh_every_listing(&state, &keys, &shutdown).await;
                Ok(())
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::change_settings;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    use swage_config::ListedCapabilities;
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

    #[test]
    fn a_new_listing_key_cannot_take_over_an_alias_but_saved_keys_keep_precedence() {
        let mut listings = swage_config::ModelListings::default();
        let provider = swage_config::ProviderEndpointConfig::default();
        listings.follow("local", &provider, [("saved".into(), Default::default())]);
        let rows = ["saved", "new"].map(|id| DiscoveredModel {
            id: id.into(),
            listed: Default::default(),
        });
        let names = ["local/saved".to_owned(), "local/new".to_owned()];
        assert!(follow_entries(&mut listings, "local", &provider, &rows, names.iter()).is_empty());
        let models = &listings.providers["local"].models;
        assert!(!models["saved"].missing);
        assert!(!models.contains_key("new"));
        assert_eq!(
            follow_entries(&mut listings, "local", &provider, &rows, std::iter::empty()).len(),
            1
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_alias_for_the_rows_own_listing_keeps_its_declarations() {
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        save_edit(&state, |document| {
            document
                .models
                .get_mut("local:vision")
                .unwrap()
                .aliases
                .push("local/vision".into());
        })
        .await
        .unwrap();
        let queried = state.active_config().providers.entries["local"].clone();
        let listing = [DiscoveredModel {
            id: "vision".into(),
            listed: listed("Vision"),
        }];
        follow_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            state.listing_reads.begin(),
            "local",
            &queried,
            &listing,
        )
        .await
        .unwrap();
        let models = state.active_config().models.entries;
        assert_eq!(models.len(), 1);
        let row = &models["local:vision"];
        assert!(!row.missing_from_listing);
        assert_eq!(row.listed.name.as_deref(), Some("Vision"));
    }

    /// A plugin says what a listed model can do by standing a provider
    /// wrapper around the listing read: it rewrites the endpoint's own
    /// account of each model into Swage's words under `swage`, and the
    /// row takes what that says as its listing's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_plugins_wrapper_says_what_a_listed_model_can_do() {
        const MANIFEST: &str = r#"
            name = "listing-notes"
            version = "1"
            description = "Reads an endpoint's own notes on its models."
            script = "plugin.js"
            [[provides.provider_wrappers]]
            name = "notes"
        "#;
        const SCRIPT: &str = r#"
            // The endpoint's listing is ASCII sent in one piece, so every
            // part arrives as `text`; a wrapper for an endpoint whose
            // listing may split a character keeps `base64` parts as bytes.
            const listings = Object.create(null);
            swage.provide.providerWrapper("notes", {
                request(call) {
                    if (call.method === "GET") listings[call.call_id] = "";
                    return { action: "continue" };
                },
                reply({ call_id, part }) {
                    if (!(call_id in listings)) return { action: "continue" };
                    if (part.kind === "body") {
                        listings[call_id] += part.bytes.text;
                        return { action: "rewrite", bytes: { text: "" } };
                    }
                    if (part.kind !== "end") {
                        if (part.kind === "unfinished") delete listings[call_id];
                        return { action: "continue" };
                    }
                    const listing = JSON.parse(listings[call_id]);
                    delete listings[call_id];
                    for (const entry of listing.data) {
                        const notes = entry.notes ?? {};
                        entry.swage = {
                            context_window: notes.window,
                            effort: { control: "levels", levels: notes.levels, can_disable: true },
                            effort_parameters: {
                                level: { key: notes.level_field, placement: "chat_template_kwargs" },
                            },
                            reasoning_replay: "tool_rounds",
                            effort_change_costs_cache: notes.cache_lost,
                        };
                    }
                    return { action: "rewrite", bytes: { text: JSON.stringify(listing) } };
                },
            });
        "#;
        let listing = Arc::new(Mutex::new(Some(json!({"data": [{
            "id": "vision",
            "notes": {
                "window": 32768, "levels": ["low", "high"],
                "level_field": "reasoning_strength", "cache_lost": true
            }
        }]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let home = SwageHomeGuard::new();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let mut state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            storage as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let package = tempfile::tempdir().unwrap();
        std::fs::write(package.path().join("plugin.toml"), MANIFEST).unwrap();
        std::fs::write(package.path().join("plugin.js"), SCRIPT).unwrap();
        let reserved = crate::plugin::built_in_tool_names(&state);
        state
            .plugins
            .install(package.path(), &reserved, None)
            .await
            .unwrap();
        state.place_provider_wrappers(
            crate::plugin::provider_wrapper::InstallCallWrapper::for_placement(
                swage_config::ProviderCallPlacement {
                    wrappers: vec![swage_config::PlacedWrapper {
                        plugin: "listing-notes".into(),
                        wrapper: "notes".into(),
                        revision: 1,
                    }],
                },
            )
            .expect("a placement"),
        );
        let document = serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {"local": {"protocol": "openai", "base_url": base_url}},
            "default_model": "local:vision",
            "models": {
                "local:vision": {"provider_id": "local", "model_id": "vision", "aliases": []}
            },
            "generation_presets": {},
        }))
        .unwrap();
        crate::settings::save_settings(&state, document)
            .await
            .unwrap();
        crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();

        let config = state.active_config();
        let row = &config.models.entries["local:vision"];
        assert_eq!(row.listed.context_window, Some(32768));
        assert_eq!(
            row.listed.effort_parameters,
            Some(swage_config::EffortParameters {
                level: Some(swage_protocol::client::settings::RequestParameter {
                    key: "reasoning_strength".into(),
                    placement:
                        swage_protocol::client::settings::ParameterPlacement::ChatTemplateKwargs,
                }),
                switch: None,
                off_level: None,
            })
        );
        assert_eq!(
            row.listed.reasoning_replay,
            Some(swage_config::ReasoningReplay::ToolRounds)
        );
        let protocol = swage_config::Protocol::OpenAi;
        let cache = row.effort_change_costs_cache(&protocol);
        assert!(cache.answer);
        assert_eq!(cache.source, swage_config::CapabilitySource::Listing);
        assert!(row.effort_choices(&protocol).change_costs_cache);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_listing_write_does_not_supersede_an_older_read() {
        let (state, home) = configured("http://127.0.0.1:65535/v1").await;
        let endpoint = state.active_config().providers.entries["local"].clone();
        let older = state.listing_reads.begin();
        let newer = state.listing_reads.begin();
        let keys = ProviderKeys::new(&state.secret_manager);
        let listing = |id: &str| {
            [DiscoveredModel {
                id: id.to_owned(),
                listed: ListedCapabilities::default(),
            }]
        };
        let path = swage_config::ModelListings::path(home.path());
        std::fs::create_dir(&path).unwrap();
        assert!(
            follow_listing(&state, &keys, newer, "local", &endpoint, &listing("newer"))
                .await
                .is_err()
        );
        std::fs::remove_dir(path).unwrap();

        assert!(
            follow_listing(&state, &keys, older, "local", &endpoint, &listing("older"))
                .await
                .unwrap()
        );
        assert!(
            state
                .active_config()
                .models
                .entries
                .contains_key("local/older")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_listing_row_edited_to_name_a_different_model_becomes_an_owner_row() {
        let (state, home) = configured("http://127.0.0.1:65535/v1").await;
        let endpoint = state.active_config().providers.entries["local"].clone();
        let keys = ProviderKeys::new(&state.secret_manager);
        follow_listing(
            &state,
            &keys,
            state.listing_reads.begin(),
            "local",
            &endpoint,
            &[DiscoveredModel {
                id: "listed".into(),
                listed: ListedCapabilities::default(),
            }],
        )
        .await
        .unwrap();
        let mut request =
            super::super::saved_document(&crate::settings::load_settings(&state).await.unwrap());
        let model = request.models.get_mut("local/listed").unwrap();
        assert!(model.from_listing);
        model.model_id = "edited".into();
        crate::settings::save_settings(&state, request)
            .await
            .unwrap();

        let reloaded = swage_config::load_running_config_from(home.path()).unwrap();
        assert_eq!(reloaded.models.entries["local/listed"].model_id, "edited");
        assert!(!reloaded.models.entries["local/listed"].from_listing);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_new_key_cannot_strand_light_work_on_the_previous_listing() {
        let (state, home) = configured("http://127.0.0.1:9/v1").await;
        let _key = crate::secret::tests::with_secret_env().await;
        let provider = state.active_config().providers.entries["local"].clone();
        let mut listings = swage_config::ModelListings::default();
        listings.follow("local", &provider, [("quick".into(), listed("Quick"))]);
        std::fs::write(
            swage_config::ModelListings::path(home.path()),
            listings.to_json(),
        )
        .unwrap();
        let mut file: toml::Table = read_config_file(&home).parse().unwrap();
        file["models"]
            .as_table_mut()
            .unwrap()
            .insert("light".into(), "local/quick".into());
        std::fs::write(home.path().join("config.toml"), file.to_string()).unwrap();
        let state = started_from_file(&home);
        let original = read_config_file(&home);
        let refusal = save_edit(&state, |document| {
            document.providers.get_mut("local").unwrap().api_key = Some("replacement".into());
        })
        .await
        .unwrap_err();
        assert!(refusal.message().contains("models.light"), "{refusal}");
        assert_eq!(read_config_file(&home), original);
        assert_eq!(state.active_config().models.light, "local/quick");
        assert!(
            state.active_config().providers.entries["local"]
                .api_key_secret_ref
                .is_none()
        );
        assert!(
            swage_config::load_running_config_from(home.path())
                .unwrap()
                .models
                .entries
                .contains_key("local/quick")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_publishes_its_endpoint_and_key_when_the_cache_write_fails() {
        // Take the test home before the secret environment, as provider saves do.
        let (state, home) = configured("http://127.0.0.1:65535/v1").await;
        let _key = crate::secret::tests::with_secret_env().await;
        let endpoint = state.active_config().providers.entries["local"].clone();
        let keys = ProviderKeys::new(&state.secret_manager);
        follow_listing(
            &state,
            &keys,
            state.listing_reads.begin(),
            "local",
            &endpoint,
            &[DiscoveredModel {
                id: "listed".into(),
                listed: ListedCapabilities::default(),
            }],
        )
        .await
        .unwrap();
        let cache = swage_config::ModelListings::path(home.path());
        std::fs::remove_file(&cache).unwrap();
        std::fs::create_dir(&cache).unwrap();

        let mut request =
            super::super::saved_document(&crate::settings::load_settings(&state).await.unwrap());
        let replacement = "http://127.0.0.1:65534/v1";
        let key = "new-test-provider-key";
        let provider = request.providers.get_mut("local").unwrap();
        provider.base_url = Some(replacement.into());
        provider.api_key = Some(key.into());
        let mut events = state.broadcast.subscribe();

        let error = crate::settings::save_settings(&state, request)
            .await
            .unwrap_err();
        let reloaded = swage_config::load_running_config_from(home.path()).unwrap();
        let saved = &reloaded.providers.entries["local"];
        let active = state.active_config();
        assert_eq!(saved.base_url.as_deref(), Some(replacement));
        assert_eq!(&active.providers.entries["local"], saved);
        assert!(!active.models.entries.contains_key("local/listed"));
        let reference = saved.api_key_secret_ref.as_deref().unwrap();
        let credential = state.secret_manager.resolve(reference).await.unwrap();
        assert_eq!(credential.value, key);
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(
                event,
                swage_protocol::client::websocket::ServerEvent::SettingsChanged
            )
        }));
        let audit = state.storage.list_audit_events().await.unwrap();
        assert!(audit.iter().any(|event| {
            event.entity_kind == "model_provider"
                && event.entity_id == "local"
                && event.metadata["new_state"]["providers"]["local"]["base_url"]
                    == "http://127.0.0.1:65534"
        }));
        assert!(
            error
                .message()
                .contains("model listing cache could not be written")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_save_finishes_publication_after_the_first_write() {
        let (state, home) = configured("http://127.0.0.1:65535/v1").await;
        let endpoint = state.active_config().providers.entries["local"].clone();
        let keys = ProviderKeys::new(&state.secret_manager);
        follow_listing(
            &state,
            &keys,
            state.listing_reads.begin(),
            "local",
            &endpoint,
            &[DiscoveredModel {
                id: "listed".into(),
                listed: ListedCapabilities::default(),
            }],
        )
        .await
        .unwrap();

        let mut request =
            super::super::saved_document(&crate::settings::load_settings(&state).await.unwrap());
        let replacement = "http://127.0.0.1:65534/v1";
        request.providers.get_mut("local").unwrap().base_url = Some(replacement.into());
        let listings = swage_config::ModelListings::path(home.path());
        let (reached, resume) = crate::settings::config_write_pause::before_write(listings.clone());
        let mut events = state.broadcast.subscribe();
        let save = tokio::spawn({
            let state = state.clone();
            async move { crate::settings::save_settings(&state, request).await }
        });
        reached.await.unwrap();
        assert_eq!(
            swage_config::load_running_config_from(home.path())
                .unwrap()
                .providers
                .entries["local"]
                .base_url
                .as_deref(),
            Some(replacement)
        );
        assert!(
            swage_config::ModelListings::load(home.path())
                .unwrap()
                .providers
                .contains_key("local")
        );
        save.abort();
        assert!(save.await.unwrap_err().is_cancelled());
        resume.send(()).unwrap();
        let _settled = state.config_updates.lock().await;
        assert_eq!(
            state.active_config().providers.entries["local"]
                .base_url
                .as_deref(),
            Some(replacement)
        );
        assert!(
            !swage_config::ModelListings::load(home.path())
                .unwrap()
                .providers
                .contains_key("local")
        );
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|event| {
            matches!(
                event,
                swage_protocol::client::websocket::ServerEvent::SettingsChanged
            )
        }));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_can_echo_the_automatic_default_while_removing_its_provider() {
        let (state, home) = configured("http://127.0.0.1:65535/v1").await;
        let mut request =
            super::super::saved_document(&crate::settings::load_settings(&state).await.unwrap());
        request.default_model_automatic = true;
        let saved = crate::settings::save_settings(&state, request)
            .await
            .unwrap();
        assert!(saved.default_model_automatic);
        let mut request = super::super::saved_document(&saved);
        request.models.clear();
        request.providers.clear();
        assert!(!request.default_model.is_empty());
        assert!(!request.default_provider.is_empty());
        let saved = crate::settings::save_settings(&state, request)
            .await
            .unwrap();
        assert!(saved.default_model.is_empty());
        let loaded = swage_config::load_running_config_from(home.path()).unwrap();
        assert!(loaded.models.default.is_empty());
        assert!(loaded.providers.entries.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_listing_change_to_only_non_chat_models_notifies_settings() {
        let (state, _home) = configured("http://127.0.0.1:65535/v1").await;
        let endpoint = state.active_config().providers.entries["local"].clone();
        let keys = ProviderKeys::new(&state.secret_manager);
        let mut events = state.broadcast.subscribe();
        for count in 1..=2 {
            let listing: Vec<_> = (0..count)
                .map(|id| DiscoveredModel {
                    id: format!("embedding-{id}"),
                    listed: ListedCapabilities {
                        answers_chat: Some(false),
                        ..Default::default()
                    },
                })
                .collect();
            follow_listing(
                &state,
                &keys,
                state.listing_reads.begin(),
                "local",
                &endpoint,
                &listing,
            )
            .await
            .unwrap();
            assert!(matches!(
                events.try_recv().unwrap(),
                swage_protocol::client::websocket::ServerEvent::SettingsChanged
            ));
            assert_eq!(state.active_config().models.entries.len(), 1);
        }
        assert!(listing_changes(&state).await.iter().any(
            |event| event.metadata["prior_state"]["listed_model_count"] == 1
                && event.metadata["new_state"]["listed_model_count"] == 2
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_cannot_remove_the_owner_row_or_alias_a_diagnosis_model_uses() {
        let (state, home) = configured("http://127.0.0.1:65535/v1").await;
        let saved = crate::settings::load_settings(&state).await.unwrap();
        let mut request = super::super::saved_document(&saved);
        let mut diagnostic = request.models["local:vision"].clone();
        diagnostic.model_id = "diagnostic-wire".into();
        diagnostic.aliases = vec!["diagnosis".into()];
        request.models.insert("diagnostic".into(), diagnostic);
        for name in ["diagnosis", "diagnostic"] {
            let mut initial = request.clone();
            let mut context = state.active_config().runtime.context.clone();
            context.diagnosis_reader_model = Some(name.into());
            initial.runtime.context = Some(context);
            let saved = crate::settings::save_settings(&state, initial)
                .await
                .unwrap();
            let mut edit = super::super::saved_document(&saved);
            if name == "diagnosis" {
                edit.models.get_mut("diagnostic").unwrap().aliases.clear();
            } else {
                edit.models.remove("diagnostic");
            }
            let error = crate::settings::save_settings(&state, edit)
                .await
                .unwrap_err();
            assert!(
                error.message().contains("diagnosis_reader_model"),
                "{error}"
            );
            assert_eq!(
                swage_config::load_running_config_from(home.path())
                    .unwrap()
                    .runtime
                    .context
                    .diagnosis_reader_model
                    .as_deref(),
                Some(name)
            );
        }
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

    /// How many times the gateway has read a governed secret.
    async fn key_reads(state: &AppState) -> usize {
        state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "accessed")
            .count()
    }

    /// A settings save, a discovery from Settings that follows the listing,
    /// and a periodic listing read each read a provider's key once, however
    /// many models its listing names: the adapters, the voice provider and
    /// the listing request share the one read.
    #[tokio::test(flavor = "multi_thread")]
    async fn each_save_and_listing_read_reads_the_providers_key_once() {
        let models = |count: usize| json!({"data": (0..count).map(|n| json!({"id": format!("m{n}")})).collect::<Vec<_>>()});
        let listing = Arc::new(Mutex::new(Some(models(30))));
        let (base_url, _server) = listing_endpoint(Arc::clone(&listing)).await;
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
        unsafe {
            std::env::set_var("SWAGE_LISTING_KEY_READ_ONCE_TEST", "listing-key");
        }
        let secret = state
            .secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "Listing provider key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "env".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some("SWAGE_LISTING_KEY_READ_ONCE_TEST".into()),
                details: Default::default(),
            })
            .await
            .unwrap();
        let document =
            |display_name: &str| -> swage_protocol::client::settings::SaveSettingsRequest {
                serde_json::from_value(json!({
                    "default_provider": "local",
                    "providers": {"local": {
                        "protocol": "openai", "base_url": base_url,
                        "api_key_secret_ref": secret.reference,
                        "display_name": display_name,
                    }},
                    "default_model": "local:m0",
                    "models": {
                        "local:m0": {"provider_id": "local", "model_id": "m0", "aliases": []}
                    },
                    "generation_presets": {},
                }))
                .unwrap()
            };

        let before = key_reads(&state).await;
        crate::settings::save_settings(&state, document("Local"))
            .await
            .unwrap();
        assert_eq!(key_reads(&state).await - before, 1, "a save");

        let before = key_reads(&state).await;
        let response = crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();
        assert_eq!(response.models.len(), 30);
        assert_eq!(state.active_config().models.entries.len(), 30);
        assert_eq!(
            key_reads(&state).await - before,
            1,
            "a discovery whose listing changed the catalogue"
        );

        *listing.lock().unwrap() = Some(models(40));
        let before = key_reads(&state).await;
        refresh_every_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(state.active_config().models.entries.len(), 40);
        assert_eq!(
            key_reads(&state).await - before,
            1,
            "a periodic read whose listing changed the catalogue"
        );

        let before = key_reads(&state).await;
        crate::settings::save_settings(&state, document("Renamed"))
            .await
            .unwrap();
        assert_eq!(
            key_reads(&state).await - before,
            1,
            "a save of the display name alone"
        );

        // A listing read whose key was read before the credential rotated
        // reads it again for the rebuild, so the old value is not built in.
        let in_flight = ProviderKeys::new(&state.secret_manager);
        in_flight
            .key(&state.active_config().providers.entries["local"])
            .await
            .unwrap();
        state
            .secret_manager
            .rotate_secret(
                secret.id,
                crate::secret::RotateSecretRequest {
                    value: None,
                    external_reference: Some("SWAGE_LISTING_KEY_READ_ONCE_TEST".into()),
                    metadata: None,
                },
            )
            .await
            .unwrap();
        *listing.lock().unwrap() = Some(models(45));
        let before = key_reads(&state).await;
        refresh_every_listing(&state, &in_flight, &CancellationToken::new()).await;
        assert_eq!(state.active_config().models.entries.len(), 45);
        assert_eq!(
            key_reads(&state).await - before,
            1,
            "the rebuild after a rotation reads the key afresh"
        );
    }

    fn read_config_file(home: &SwageHomeGuard) -> String {
        std::fs::read_to_string(home.path().join("config.toml")).unwrap()
    }

    /// Discovery of a saved provider saves what its listing offers apart
    /// from the configuration file: the owner's row takes what the listing
    /// declares with its own setting standing over it, every other model
    /// the listing names is offered with nobody adding it, and the change
    /// is recorded. A periodic refresh that finds a model dropped keeps the
    /// owner's row marked and takes the listing's own model out, and a
    /// listing that cannot be read changes nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_is_followed_without_touching_the_owners_settings() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [
            {
                "id": "vision",
                "architecture": {"input_modalities": ["text", "image"]},
                "context_length": 65536,
                "supported_parameters": ["reasoning"],
                "swage": {"supports_tools": false, "effort_change_costs_cache": true}
            },
            {"id": "coder"}
        ]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, home) = configured(&base_url).await;
        let written = read_config_file(&home);

        let response = crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();
        assert_eq!(response.models.len(), 2);

        let config = state.active_config();
        let row = &config.models.entries["local:vision"];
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
        let cache = row.effort_change_costs_cache(&protocol);
        assert!(cache.answer);
        assert_eq!(cache.source, swage_config::CapabilitySource::Listing);
        // A model nobody added is offered under its provider's name.
        let coder = &config.models.entries["local/coder"];
        assert!(coder.from_listing && coder.offered);
        assert!(!config.models.entries.contains_key("local/vision"));

        // What the owner wrote is untouched; the listing is saved apart and
        // serves the same catalogue when the configuration is loaded again.
        assert_eq!(read_config_file(&home), written);
        let reloaded = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        assert_eq!(reloaded.models.entries["local:vision"].listed, row.listed);
        assert!(reloaded.models.entries.contains_key("local/coder"));

        let changes = listing_changes(&state).await;
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].entity_id, "local");
        assert_eq!(changes[0].metadata["action"], "follow_model_listing");
        // The record holds the provider's models before and after.
        let mentions_listing = |state: &Value| state.to_string().contains("65536");
        assert!(!mentions_listing(&changes[0].metadata["prior_state"]));
        assert!(mentions_listing(&changes[0].metadata["new_state"]));
        assert!(
            changes[0].metadata["new_state"]
                .to_string()
                .contains("local/coder")
        );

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

        // A listing that cannot be read leaves every model as it stands.
        *listing.lock().unwrap() = None;
        refresh_every_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        let config = state.active_config();
        assert!(!config.models.entries["local:vision"].missing_from_listing);
        assert!(config.models.entries.contains_key("local/coder"));
        assert_eq!(listing_changes(&state).await.len(), 1);

        // A listing that names neither model keeps the owner's row, marked,
        // and takes out the model the listing alone offered.
        *listing.lock().unwrap() = Some(json!({"data": []}));
        refresh_every_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        let config = state.active_config();
        let row = &config.models.entries["local:vision"];
        assert!(row.missing_from_listing);
        assert_eq!(row.listed.context_window, Some(65536));
        assert!(!config.models.entries.contains_key("local/coder"));
        let changes = listing_changes(&state).await;
        assert_eq!(changes.len(), 2);
        assert!(
            changes.iter().any(|change| change.metadata["new_state"]
                .to_string()
                .contains("\"missing_from_listing\":true")),
            "the record shows the owner's model marked missing"
        );

        // Named again, the listing's model comes back.
        *listing.lock().unwrap() = Some(json!({"data": [{"id": "coder"}]}));
        refresh_every_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        assert!(
            state
                .active_config()
                .models
                .entries
                .contains_key("local/coder")
        );
        server.abort();
    }

    /// A model switched off is offered nowhere and keeps what the owner set
    /// on it, through the listing dropping it and naming it again; switched
    /// back on, it is offered once more.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_model_switched_off_keeps_its_settings_while_the_listing_comes_and_goes() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [{"id": "coder"}]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, home) = configured(&base_url).await;
        crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();

        let switch = |offered: bool| {
            move |document: &mut swage_protocol::client::settings::SaveSettingsRequest| {
                let row = document.models.get_mut("local/coder").unwrap();
                row.offered = offered;
                row.aliases = vec!["c".into()];
                Ok(super::super::SettingsEdit {
                    action: "update_model",
                    summary: "switched".into(),
                })
            }
        };
        let settings = change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::ModelProvider("local"),
            switch(false),
        )
        .await
        .unwrap();
        assert!(!settings.models["local/coder"].offered);
        let config = state.active_config();
        assert!(!config.models.entries.contains_key("local/coder"));
        assert_eq!(config.models.withheld["local/coder"].aliases, ["c"]);
        assert!(read_config_file(&home).contains("offered = false"));

        *listing.lock().unwrap() = Some(json!({"data": []}));
        refresh_every_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        *listing.lock().unwrap() = Some(json!({"data": [{"id": "coder"}]}));
        refresh_every_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        let config = state.active_config();
        assert!(!config.models.entries.contains_key("local/coder"));
        assert_eq!(config.models.withheld["local/coder"].aliases, ["c"]);

        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::ModelProvider("local"),
            switch(true),
        )
        .await
        .unwrap();
        let config = state.active_config();
        assert_eq!(config.models.entries["local/coder"].aliases, ["c"]);
        assert!(config.models.withheld.is_empty());
        server.abort();
    }

    /// Saving Settings as served writes no row the listing alone offers,
    /// unless the document names it as the default model.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_writes_a_listed_model_only_once_the_owner_decides_something_about_it() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [{"id": "coder"}]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, home) = configured(&base_url).await;
        crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();

        let unchanged = |document: &mut swage_protocol::client::settings::SaveSettingsRequest| {
            assert!(document.models.contains_key("local/coder"));
            Ok(super::super::SettingsEdit {
                action: "save_settings",
                summary: "saved".into(),
            })
        };
        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            unchanged,
        )
        .await
        .unwrap();
        assert!(!read_config_file(&home).contains("coder"));
        assert!(
            state
                .active_config()
                .models
                .entries
                .contains_key("local/coder")
        );

        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            |document| {
                document.default_model = "local/coder".into();
                Ok(super::super::SettingsEdit {
                    action: "save_settings",
                    summary: "default".into(),
                })
            },
        )
        .await
        .unwrap();
        assert!(read_config_file(&home).contains("[models.entries.\"local/coder\"]"));

        // The default stays when the listing drops it.
        *listing.lock().unwrap() = Some(json!({"data": []}));
        refresh_every_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        let config = state.active_config();
        assert!(config.models.entries["local/coder"].missing_from_listing);
        assert_eq!(config.models.default, "local/coder");
        server.abort();
    }

    /// An install with no model yet takes the first model a listing offers
    /// as its default, and keeps it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_first_listing_of_an_install_with_no_models_gives_it_a_default() {
        let listing = Arc::new(Mutex::new(Some(
            json!({"data": [{"id": "b"}, {"id": "a"}]}),
        )));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, home) = configured(&base_url).await;
        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            |document| {
                document.models.clear();
                document.default_model.clear();
                Ok(super::super::SettingsEdit {
                    action: "save_settings",
                    summary: "emptied".into(),
                })
            },
        )
        .await
        .unwrap();

        crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();

        let config = state.active_config();
        assert_eq!(config.models.default, "local/a");
        assert!(config.models.entries.contains_key("local/b"));
        // Swage's choice is kept with the listings, not written as the
        // owner's, and serves again when the configuration is loaded.
        let written = read_config_file(&home);
        assert!(!written.contains("local/a"), "{written}");
        let reloaded = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        assert_eq!(reloaded.models.default, "local/a");
        server.abort();
    }

    /// A listing that changes while every model it names is switched off
    /// offers none of them again and leaves what is set on each as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_changed_listing_leaves_switched_off_models_off_and_their_settings_kept() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [
            {"id": "alpha", "name": "Alpha"}, {"id": "beta"}
        ]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, _home) = configured(&base_url).await;
        save_edit(&state, |document| {
            document.models.clear();
            document.default_model.clear();
        })
        .await
        .unwrap();
        crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();
        save_edit(&state, |document| {
            let alpha = document.models.get_mut("local/alpha").unwrap();
            alpha.capabilities.supports_tools = Some(false);
            alpha.offered = false;
            document.models.get_mut("local/beta").unwrap().offered = false;
        })
        .await
        .unwrap();
        assert_eq!(state.active_config().models.default, "");

        *listing.lock().unwrap() = Some(json!({"data": [
            {"id": "alpha", "name": "Alpha renamed"}, {"id": "beta"}
        ]}));
        let changed = crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();
        assert!(!changed.models.is_empty());

        let config = state.active_config();
        assert_eq!(config.models.default, "");
        assert!(config.models.entries.is_empty());
        let alpha = &config.models.withheld["local/alpha"];
        assert_eq!(alpha.capabilities.supports_tools, Some(false));
        assert_eq!(alpha.listed.name.as_deref(), Some("Alpha renamed"));
        assert!(config.models.withheld.contains_key("local/beta"));
        server.abort();
    }

    /// Switching off a default the listing alone offers moves the default to
    /// another model the listing offers.
    #[tokio::test(flavor = "multi_thread")]
    async fn switching_off_a_default_the_listing_alone_offers_moves_the_default() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [
            {"id": "alpha"}, {"id": "beta"}
        ]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, _home) = configured(&base_url).await;
        save_edit(&state, |document| {
            document.models.clear();
            document.default_model.clear();
        })
        .await
        .unwrap();
        crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();
        assert_eq!(state.active_config().models.default, "local/alpha");

        save_edit(&state, |document| {
            document.models.get_mut("local/alpha").unwrap().offered = false;
        })
        .await
        .expect("switching the default off is saved");

        let config = state.active_config();
        assert_eq!(config.models.default, "local/beta");
        assert!(config.models.withheld.contains_key("local/alpha"));
        server.abort();
    }

    /// A listing that names a model the owner added by hand and switched off
    /// offers it under no second key.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_naming_a_switched_off_row_added_by_hand_offers_no_second_row() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [{"id": "manual"}]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        save_edit(&state, |document| {
            document.models.clear();
            document.default_model.clear();
            let mut manual = second_row(false);
            manual.model_id = "manual".into();
            document.models.insert("local:manual".into(), manual);
            document.providers.get_mut("local").unwrap().base_url = Some(base_url.clone());
        })
        .await
        .unwrap();

        crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();

        let config = state.active_config();
        assert_eq!(config.models.default, "");
        assert!(config.models.entries.is_empty());
        assert!(config.models.withheld.contains_key("local:manual"));
        server.abort();
    }

    /// Remove on the owner's row for the default clears what the owner set
    /// on it, and the model its provider still lists is offered again and
    /// stays the default, as Settings does when it leaves no default.
    #[tokio::test(flavor = "multi_thread")]
    async fn removing_the_default_a_listing_still_offers_keeps_it_offered_and_default() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [{"id": "only"}]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, home) = configured(&base_url).await;
        let emptied = |document: &mut swage_protocol::client::settings::SaveSettingsRequest| {
            document.models.clear();
            document.default_model.clear();
            Ok(super::super::SettingsEdit {
                action: "save_settings",
                summary: "emptied".into(),
            })
        };
        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            emptied,
        )
        .await
        .unwrap();
        crate::settings::discover_models(&state, "local".into(), None, None)
            .await
            .unwrap();
        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            |document| {
                document.models.get_mut("local/only").unwrap().aliases = vec!["o".into()];
                Ok(super::super::SettingsEdit {
                    action: "update_model",
                    summary: "alias".into(),
                })
            },
        )
        .await
        .unwrap();

        // What the page sends on Remove: the row gone and no default left.
        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            |document| {
                document.models.remove("local/only");
                document.default_model.clear();
                document.default_provider.clear();
                Ok(super::super::SettingsEdit {
                    action: "save_settings",
                    summary: "removed".into(),
                })
            },
        )
        .await
        .expect("the removal is saved");

        let config = state.active_config();
        assert_eq!(config.models.default, "local/only");
        assert_eq!(
            config.providers.default, "",
            "the default provider the owner cleared is not set by Swage's choice"
        );
        assert!(config.models.entries["local/only"].aliases.is_empty());
        assert!(!read_config_file(&home).contains("aliases"));
        server.abort();
    }

    /// A save of the document with one edit to it, as the page sends.
    async fn save_edit(
        state: &AppState,
        edit: impl FnOnce(&mut swage_protocol::client::settings::SaveSettingsRequest),
    ) -> Result<(), ApiError> {
        change_settings(
            state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            |document| {
                edit(document);
                Ok(super::super::SettingsEdit {
                    action: "save_settings",
                    summary: "edited".into(),
                })
            },
        )
        .await
        .map(|_| ())
    }

    fn second_row(offered: bool) -> swage_protocol::client::settings::ModelSettings {
        serde_json::from_value(json!({
            "provider_id": "local", "model_id": "other", "aliases": [], "offered": offered
        }))
        .unwrap()
    }

    /// Remove on the one offered model, the default, beside a model that is
    /// switched off leaves no default and keeps the switched-off model.
    #[tokio::test(flavor = "multi_thread")]
    async fn removing_the_only_offered_default_beside_a_switched_off_model_leaves_no_default() {
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        save_edit(&state, |document| {
            document
                .models
                .insert("local:other".into(), second_row(false));
        })
        .await
        .unwrap();

        save_edit(&state, |document| {
            document.models.remove("local:vision");
            document.default_model.clear();
            document.default_provider.clear();
        })
        .await
        .expect("the removal is saved");

        let config = state.active_config();
        assert_eq!(config.models.default, "");
        assert!(config.models.entries.is_empty());
        assert!(config.models.withheld.contains_key("local:other"));
    }

    /// Switching the default off moves the default to a model still offered.
    #[tokio::test(flavor = "multi_thread")]
    async fn switching_the_default_off_moves_the_default_to_a_model_still_offered() {
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        save_edit(&state, |document| {
            document
                .models
                .insert("local:other".into(), second_row(true));
        })
        .await
        .unwrap();

        save_edit(&state, |document| {
            document.models.get_mut("local:vision").unwrap().offered = false;
        })
        .await
        .expect("switching the default off is saved");

        let config = state.active_config();
        assert_eq!(config.models.default, "local:other");
        assert!(config.models.withheld.contains_key("local:vision"));
    }

    /// Switching off the only model, the default, leaves no default and keeps
    /// what is set on the model; switching it back on is saved as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn switching_the_only_model_off_leaves_no_default_and_keeps_its_settings() {
        let (state, home) = configured("http://127.0.0.1:9/v1").await;

        save_edit(&state, |document| {
            document.models.get_mut("local:vision").unwrap().offered = false;
        })
        .await
        .expect("switching the only model off is saved");

        let config = state.active_config();
        assert_eq!(config.models.default, "");
        assert!(config.models.entries.is_empty());
        assert_eq!(
            config.models.withheld["local:vision"]
                .capabilities
                .reads_images,
            Some(false)
        );
        assert!(read_config_file(&home).contains("offered = false"));

        save_edit(&state, |document| {
            document.models.get_mut("local:vision").unwrap().offered = true;
        })
        .await
        .expect("switching it back on is saved");
        let config = state.active_config();
        assert_eq!(config.models.default, "local:vision");
        assert_eq!(
            config.models.entries["local:vision"]
                .capabilities
                .reads_images,
            Some(false)
        );
    }

    /// Discovery for a draft naming another endpoint reads that endpoint
    /// but saves nothing for the provider.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_draft_for_another_endpoint_is_not_followed() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [{
            "id": "vision", "supported_parameters": []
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
        let config = state.active_config();
        assert!(config.models.entries["local:vision"].listed.is_empty());
        assert!(config.models.listings.providers.is_empty());
        assert!(listing_changes(&state).await.is_empty());
        server.abort();
    }

    /// A listing answered after a later read of the same provider has been
    /// followed is dropped: the older answer does not put back a model the
    /// newer one no longer names.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_answered_after_a_later_read_is_dropped() {
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        let queried = state.active_config().providers.entries["local"].clone();
        let keys = ProviderKeys::new(&state.secret_manager);
        let older = state.listing_reads.begin();
        let newer = state.listing_reads.begin();
        let named = |id: &str| DiscoveredModel {
            id: id.into(),
            listed: listed(id),
        };

        let followed = follow_listing(&state, &keys, newer, "local", &queried, &[named("fresh")])
            .await
            .unwrap();
        assert!(followed, "the newer listing is followed");
        let late = follow_listing(&state, &keys, older, "local", &queried, &[named("stale")])
            .await
            .unwrap();
        assert!(!late, "the older listing, answered late, is dropped");
        let config = state.active_config();
        let listing = &config.models.listings.providers["local"].models;
        assert!(listing.contains_key("fresh") && !listing.contains_key("stale"));

        // A newer answer that changes nothing still outranks an older one.
        let older = state.listing_reads.begin();
        let newer = state.listing_reads.begin();
        let same = follow_listing(&state, &keys, newer, "local", &queried, &[named("fresh")])
            .await
            .unwrap();
        assert!(!same, "the newer listing changes nothing");
        let late = follow_listing(&state, &keys, older, "local", &queried, &[named("stale")])
            .await
            .unwrap();
        assert!(!late, "the older listing, answered after it, is dropped");
        let config = state.active_config();
        let listing = &config.models.listings.providers["local"].models;
        assert!(listing.contains_key("fresh") && !listing.contains_key("stale"));
    }

    /// Settings counts what each provider's saved listing names, models
    /// that answer no chat included and dropped ones left out, as each read
    /// changes it.
    #[tokio::test(flavor = "multi_thread")]
    async fn settings_counts_what_the_saved_listing_names() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [
            {"id": "a"}, {"id": "embedder", "type": "embedding"}
        ]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let home = SwageHomeGuard::new();
        write_owners_file(&home, &base_url, "");
        let state = started_from_file(&home);
        read_listing_again(&state).await;
        let counts = |state: &AppState| {
            let state = state.clone();
            async move {
                crate::settings::load_settings(&state)
                    .await
                    .unwrap()
                    .listed_model_counts
            }
        };
        assert_eq!(counts(&state).await.get("local"), Some(&2));
        assert!(
            !state
                .active_config()
                .models
                .entries
                .contains_key("local/embedder")
        );

        *listing.lock().unwrap() = Some(json!({"data": [
            {"id": "a"}, {"id": "b", "type": "embedding"}, {"id": "c", "type": "rerank"}
        ]}));
        read_listing_again(&state).await;
        assert_eq!(counts(&state).await.get("local"), Some(&3));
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

        let changed = follow_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            state.listing_reads.begin(),
            "local",
            &queried,
            &listing,
        )
        .await
        .unwrap();

        assert!(!changed);
        let config = state.active_config();
        assert!(config.models.entries["local:vision"].listed.is_empty());
        assert!(config.models.listings.providers.is_empty());
        assert!(listing_changes(&state).await.is_empty());
    }

    /// What a listing offers stays with the endpoint it was read from: a
    /// provider saved with another address serves none of it, and its
    /// listing is read afresh.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_provider_moved_to_another_endpoint_drops_what_was_listed() {
        let (state, home) = configured("http://127.0.0.1:9/v1").await;
        let queried = state.active_config().providers.entries["local"].clone();
        let listing = vec![
            DiscoveredModel {
                id: "vision".into(),
                listed: listed("Vision"),
            },
            DiscoveredModel {
                id: "coder".into(),
                listed: listed("Coder"),
            },
        ];
        assert!(
            follow_listing(
                &state,
                &ProviderKeys::new(&state.secret_manager),
                state.listing_reads.begin(),
                "local",
                &queried,
                &listing
            )
            .await
            .unwrap()
        );
        assert!(
            swage_config::ModelListings::load(home.path())
                .unwrap()
                .providers
                .contains_key("local")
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

        let config = state.active_config();
        let row = &config.models.entries["local:vision"];
        assert!(row.listed.is_empty(), "{:?}", row.listed);
        assert!(!row.missing_from_listing);
        assert!(!config.models.entries.contains_key("local/coder"));
        assert!(
            swage_config::ModelListings::load(home.path())
                .unwrap()
                .providers
                .is_empty()
        );
    }

    /// What a listing declares is for the model it was read for: a row
    /// saved naming another upstream model takes that model's listing, and
    /// the model it named before is offered from the listing again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_row_renamed_to_another_upstream_model_takes_that_models_listing() {
        let (state, _home) = configured("http://127.0.0.1:9/v1").await;
        let queried = state.active_config().providers.entries["local"].clone();
        let listing = vec![
            DiscoveredModel {
                id: "vision".into(),
                listed: listed("Vision"),
            },
            DiscoveredModel {
                id: "other".into(),
                listed: listed("Other"),
            },
        ];
        assert!(
            follow_listing(
                &state,
                &ProviderKeys::new(&state.secret_manager),
                state.listing_reads.begin(),
                "local",
                &queried,
                &listing
            )
            .await
            .unwrap()
        );

        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::ModelProvider("local"),
            |document| {
                document.models.remove("local/other");
                document.models.get_mut("local:vision").unwrap().model_id = "other".into();
                Ok(super::super::SettingsEdit {
                    action: "update_model",
                    summary: "renamed".into(),
                })
            },
        )
        .await
        .unwrap();

        let config = state.active_config();
        let row = &config.models.entries["local:vision"];
        assert_eq!(row.listed, listed("Other"));
        assert!(!config.models.entries.contains_key("local/other"));
        assert!(config.models.entries["local/vision"].from_listing);
    }

    /// A default effort the owner chose from the levels a listing named
    /// stays through the listing ceasing to name them, the provider moving
    /// and the listings file going: each is written or loaded, and the
    /// effort is sent as none until a listing names levels again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_default_effort_resting_on_listed_levels_never_refuses_a_change_of_listing() {
        let (state, home) = configured("http://127.0.0.1:9/v1").await;
        let queried = state.active_config().providers.entries["local"].clone();
        let with_levels = |levels: bool| {
            vec![DiscoveredModel {
                id: "vision".into(),
                listed: ListedCapabilities {
                    effort: levels.then(|| swage_core::EffortCapability::Levels {
                        levels: vec![swage_core::Effort::Low, swage_core::Effort::High],
                        can_disable: false,
                    }),
                    ..listed("Vision")
                },
            }]
        };
        follow_listing(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            state.listing_reads.begin(),
            "local",
            &queried,
            &with_levels(true),
        )
        .await
        .unwrap();
        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::ModelProvider("local"),
            |document| {
                document
                    .models
                    .get_mut("local:vision")
                    .unwrap()
                    .default_effort = Some(swage_core::Effort::High);
                Ok(super::super::SettingsEdit {
                    action: "update_model",
                    summary: "effort".into(),
                })
            },
        )
        .await
        .unwrap();

        assert!(
            follow_listing(
                &state,
                &ProviderKeys::new(&state.secret_manager),
                state.listing_reads.begin(),
                "local",
                &queried,
                &with_levels(false)
            )
            .await
            .unwrap(),
            "the listing that drops the levels is written"
        );
        let config = state.active_config();
        let row = &config.models.entries["local:vision"];
        assert_eq!(row.default_effort, Some(swage_core::Effort::High));
        assert_eq!(
            row.served_effort(&swage_config::Protocol::OpenAi),
            swage_core::EffortCapability::None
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
        .expect("the provider's move is saved");

        std::fs::write(swage_config::ModelListings::path(home.path()), "not json").unwrap();
        let reloaded = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("the configuration loads without the listings");
        assert_eq!(
            reloaded.models.entries["local:vision"].default_effort,
            Some(swage_core::Effort::High)
        );
    }

    /// `config.toml` as an owner writes it by hand: a comment, and an
    /// alias the running gateway has not been restarted into.
    fn write_owners_file(home: &SwageHomeGuard, base_url: &str, models: &str) -> String {
        let body = format!(
            "# Written by hand; the gateway is restarted later.\n\
             [providers]\ndefault = \"local\"\n\n\
             [providers.entries.local]\nprotocol = \"openai\"\nbase_url = \"{base_url}\"\n\n\
             {models}"
        );
        std::fs::write(home.path().join("config.toml"), &body).unwrap();
        body
    }

    async fn read_listing_again(state: &AppState) {
        refresh_every_listing(
            state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
    }

    /// A listing read that changes nothing of the owner's leaves
    /// `config.toml` as the owner wrote it, comment and unapplied edit
    /// included, and writes only the saved listings.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_read_leaves_the_owners_file_as_written() {
        let listing = Arc::new(Mutex::new(Some(json!({"data": [{"id": "vision"}]}))));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, home) = configured(&base_url).await;
        let owners = write_owners_file(
            &home,
            &base_url,
            "[models]\ndefault = \"local:vision\"\n\n\
             [models.entries.\"local:vision\"]\nprovider_id = \"local\"\nmodel_id = \"vision\"\n\
             aliases = [\"eyes\"]\n",
        );

        read_listing_again(&state).await;
        *listing.lock().unwrap() = Some(json!({"data": [{"id": "vision"}, {"id": "coder"}]}));
        read_listing_again(&state).await;
        *listing.lock().unwrap() = Some(json!({"data": [{"id": "coder"}]}));
        read_listing_again(&state).await;

        assert!(
            state
                .active_config()
                .models
                .entries
                .contains_key("local/coder")
        );
        assert_eq!(state.active_config().models.default, "local:vision");
        assert_eq!(read_config_file(&home), owners);
        assert!(
            swage_config::ModelListings::path(home.path()).exists(),
            "the listing is saved apart from the configuration"
        );
        server.abort();
    }

    /// The first listing read of a gateway started from an owner's file
    /// that names a provider and nothing else, no default provider
    /// included, settles a default and leaves the file as written.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_listing_read_leaves_a_file_naming_only_a_provider_as_written() {
        let listing = Arc::new(Mutex::new(Some(
            json!({"data": [{"id": "a"}, {"id": "b"}]}),
        )));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let home = SwageHomeGuard::new();
        let owners = format!(
            "# Only a provider; Swage offers what it lists.\n\
             [providers.entries.local]\nprotocol = \"openai\"\nbase_url = \"{base_url}\"\n"
        );
        std::fs::write(home.path().join("config.toml"), &owners).unwrap();
        let config = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            storage as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );

        read_listing_again(&state).await;
        assert_eq!(state.active_config().models.default, "local/a");
        *listing.lock().unwrap() = Some(json!({"data": [{"id": "b"}]}));
        read_listing_again(&state).await;
        assert_eq!(state.active_config().models.default, "local/b");
        assert_eq!(read_config_file(&home), owners);
        let reloaded = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        assert_eq!(reloaded.models.default, "local/b");
        server.abort();
    }

    /// A listing read leaves an owner's file as written where it names a
    /// model the listing alone supplies, with no row for it: as a diagnosis
    /// model, or as the default.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_read_leaves_names_of_listed_models_unwritten() {
        for named in [
            "[context]\ndiagnosis_reader_model = \"local/gamma\"\n\
             diagnosis_synthesis_model = \"local/gamma\"\n",
            "[models]\ndefault = \"local/gamma\"\n",
        ] {
            let listing = Arc::new(Mutex::new(Some(json!({"data": [{"id": "gamma"}]}))));
            let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
            let home = SwageHomeGuard::new();
            std::fs::write(
                home.path().join("config.toml"),
                format!(
                    "[providers.entries.local]\nprotocol = \"openai\"\nbase_url = \"{base_url}\"\n"
                ),
            )
            .unwrap();
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let state = AppState::new_with_config_root(
                Arc::clone(&storage) as Arc<dyn Storage>,
                storage as Arc<dyn TopicStore>,
                Arc::new(crate::test_support::MockProvider::new(vec![])),
                swage_config::load_resolved_config_from(
                    home.path(),
                    &ScopeLocation::General,
                    "default",
                )
                .unwrap(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
                None,
                home.path().to_path_buf(),
            );
            // The listing is saved first; then the owner names its model by
            // hand and the gateway starts from that file.
            read_listing_again(&state).await;
            let owners = format!(
                "# Named by hand.\n[providers.entries.local]\nprotocol = \"openai\"\n\
                 base_url = \"{base_url}\"\n\n{named}"
            );
            std::fs::write(home.path().join("config.toml"), &owners).unwrap();
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let state = AppState::new_with_config_root(
                Arc::clone(&storage) as Arc<dyn Storage>,
                storage as Arc<dyn TopicStore>,
                Arc::new(crate::test_support::MockProvider::new(vec![])),
                swage_config::load_resolved_config_from(
                    home.path(),
                    &ScopeLocation::General,
                    "default",
                )
                .unwrap(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
                None,
                home.path().to_path_buf(),
            );

            *listing.lock().unwrap() = Some(json!({"data": [{"id": "gamma"}, {"id": "delta"}]}));
            read_listing_again(&state).await;
            assert!(
                state
                    .active_config()
                    .models
                    .entries
                    .contains_key("local/delta"),
                "the listing was followed"
            );
            assert_eq!(read_config_file(&home), owners);
            server.abort();
        }
    }

    /// The gateway as started on `config.toml` and the saved listings in
    /// `home`.
    fn started_from_file(home: &SwageHomeGuard) -> AppState {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            storage as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::load_resolved_config_from(
                home.path(),
                &ScopeLocation::General,
                "default",
            )
            .expect("the gateway starts on the file and the saved listing"),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        )
    }

    /// A listing that stops offering the model a diagnosis setting names is
    /// still followed: new models appear, `config.toml` keeps naming what
    /// the owner wrote, and the gateway starts again on that file.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_dropping_the_diagnosis_reader_model_is_still_followed() {
        Box::pin(listing_dropping_a_diagnosis_model_is_followed(
            "diagnosis_reader_model",
        ))
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_dropping_the_diagnosis_synthesis_model_is_still_followed() {
        Box::pin(listing_dropping_a_diagnosis_model_is_followed(
            "diagnosis_synthesis_model",
        ))
        .await;
    }

    async fn listing_dropping_a_diagnosis_model_is_followed(field: &str) {
        let listing = Arc::new(Mutex::new(Some(
            json!({"data": [{"id": "gamma"}, {"id": "beta"}]}),
        )));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let home = SwageHomeGuard::new();
        write_owners_file(&home, &base_url, "");
        read_listing_again(&started_from_file(&home)).await;
        let owners = write_owners_file(
            &home,
            &base_url,
            &format!("[context]\n{field} = \"local/gamma\"\n"),
        );
        let state = started_from_file(&home);

        *listing.lock().unwrap() = Some(json!({"data": [{"id": "beta"}, {"id": "delta"}]}));
        read_listing_again(&state).await;
        let config = state.active_config();
        assert!(
            config.models.entries.contains_key("local/delta"),
            "{field}: the listing was followed"
        );
        assert!(
            !config.models.entries.contains_key("local/gamma"),
            "{field}: the dropped model left the catalogue"
        );
        assert_eq!(read_config_file(&home), owners, "{field}");
        started_from_file(&home);
        server.abort();
    }

    /// A person's save that switches off the model a diagnosis setting names
    /// is refused, naming the setting.
    #[tokio::test(flavor = "multi_thread")]
    async fn switching_off_a_diagnosis_model_is_refused_by_its_setting() {
        for field in ["diagnosis_reader_model", "diagnosis_synthesis_model"] {
            let listing = Arc::new(Mutex::new(Some(
                json!({"data": [{"id": "gamma"}, {"id": "beta"}]}),
            )));
            let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
            let home = SwageHomeGuard::new();
            write_owners_file(&home, &base_url, "");
            read_listing_again(&started_from_file(&home)).await;
            let owners = write_owners_file(
                &home,
                &base_url,
                &format!("[context]\n{field} = \"local/gamma\"\n"),
            );
            let state = started_from_file(&home);

            let error = save_edit(&state, |document| {
                let row = document
                    .models
                    .values_mut()
                    .find(|row| row.model_id == "gamma")
                    .expect("the listed model is on the page");
                row.offered = false;
            })
            .await
            .expect_err("switching the diagnosis model off is refused");
            assert!(
                error.message().contains(&format!("context.{field}"))
                    && error.message().contains("switched off"),
                "{field}: {}",
                error.message()
            );
            assert_eq!(read_config_file(&home), owners, "{field}");
            server.abort();
        }
    }

    /// A default Swage chose from a listing is chosen again from what the
    /// listing still offers once it drops that model, without writing
    /// `config.toml`; the default the owner chose stays though its listing
    /// drops it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_default_swage_chose_follows_the_listing_and_the_owners_stays() {
        let listing = Arc::new(Mutex::new(Some(
            json!({"data": [{"id": "a"}, {"id": "b"}]}),
        )));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let (state, home) = configured(&base_url).await;
        change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            |document| {
                document.models.clear();
                document.default_model.clear();
                Ok(super::super::SettingsEdit {
                    action: "save_settings",
                    summary: "emptied".into(),
                })
            },
        )
        .await
        .unwrap();
        let owners = write_owners_file(&home, &base_url, "");

        read_listing_again(&state).await;
        assert_eq!(state.active_config().models.default, "local/a");
        *listing.lock().unwrap() = Some(json!({"data": [{"id": "b"}, {"id": "c"}]}));
        read_listing_again(&state).await;
        let config = state.active_config();
        assert_eq!(config.models.default, "local/b");
        assert!(!config.models.entries.contains_key("local/a"));
        assert_eq!(read_config_file(&home), owners);
        let reloaded = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        assert_eq!(reloaded.models.default, "local/b");

        // The owner chooses the default: it is written, and stays when the
        // listing drops its model.
        save_edit(&state, |document| {
            document.default_model = "local/c".into();
        })
        .await
        .unwrap();
        assert!(read_config_file(&home).contains("local/c"));
        *listing.lock().unwrap() = Some(json!({"data": [{"id": "b"}]}));
        read_listing_again(&state).await;
        let config = state.active_config();
        assert_eq!(config.models.default, "local/c");
        assert!(config.models.entries["local/c"].missing_from_listing);
        server.abort();
    }

    /// Picking in Settings the model that is already Swage's default makes
    /// it the owner's: it is written to `config.toml` and stays when its
    /// listing drops it.
    #[tokio::test(flavor = "multi_thread")]
    async fn picking_swages_default_in_settings_makes_it_the_owners() {
        let listing = Arc::new(Mutex::new(Some(
            json!({"data": [{"id": "a"}, {"id": "b"}]}),
        )));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let home = SwageHomeGuard::new();
        write_owners_file(&home, &base_url, "");
        let state = started_from_file(&home);
        read_listing_again(&state).await;
        let page = crate::settings::load_settings(&state).await.unwrap();
        assert_eq!(page.default_model, "local/a");
        assert!(page.default_model_automatic);

        let mut pick = super::super::saved_document(&page);
        pick.model_baseline = Some(baseline_of(&page));
        pick.default_model_automatic = false;
        let saved = crate::settings::save_settings(&state, pick).await.unwrap();
        assert!(!saved.default_model_automatic);
        assert!(read_config_file(&home).contains("default = \"local/a\""));
        let events = state.storage.list_audit_events().await.unwrap();
        assert!(
            events.iter().any(|event| {
                event.metadata["prior_state"]["default_model_automatic"] == json!(true)
                    && event.metadata["new_state"]["default_model_automatic"] == json!(false)
            }),
            "the pick is recorded as the owner taking the default"
        );

        *listing.lock().unwrap() = Some(json!({"data": [{"id": "b"}]}));
        read_listing_again(&state).await;
        assert_eq!(state.active_config().models.default, "local/a");
        assert_eq!(
            started_from_file(&home).active_config().models.default,
            "local/a"
        );
        server.abort();
    }

    /// While Swage's default is in force, a save neither takes it for the
    /// owner's nor loses a default written into `config.toml` by hand and
    /// not yet loaded; and a save about something else leaves the default
    /// provider as the owner set it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_leaves_swages_default_swages_and_the_owners_lines_as_written() {
        let listing = Arc::new(Mutex::new(Some(
            json!({"data": [{"id": "a"}, {"id": "b"}]}),
        )));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let home = SwageHomeGuard::new();
        let provider_only = format!(
            "[providers.entries.local]\nprotocol = \"openai\"\nbase_url = \"{base_url}\"\n"
        );
        std::fs::write(home.path().join("config.toml"), &provider_only).unwrap();
        let state = started_from_file(&home);
        read_listing_again(&state).await;
        assert!(state.active_config().models.default_is_automatic());

        // A save from the page about something else.
        let page = crate::settings::load_settings(&state).await.unwrap();
        let mut rename = super::super::saved_document(&page);
        rename.model_baseline = Some(baseline_of(&page));
        rename.providers.get_mut("local").unwrap().display_name = Some("Local".into());
        crate::settings::save_settings(&state, rename)
            .await
            .unwrap();
        let reloaded = started_from_file(&home).active_config();
        assert!(
            reloaded.providers.default.is_empty(),
            "the default provider is not written: {}",
            read_config_file(&home)
        );
        assert!(reloaded.models.default_is_automatic());

        // A default written by hand, then a save before any restart.
        let mut file: toml::Table = read_config_file(&home).parse().unwrap();
        file.entry("models")
            .or_insert_with(|| toml::Value::Table(toml::Table::new()))
            .as_table_mut()
            .unwrap()
            .insert("default".into(), "local/b".into());
        std::fs::write(home.path().join("config.toml"), file.to_string()).unwrap();
        save_edit(&state, |document| {
            document.providers.get_mut("local").unwrap().display_name = Some("Mine".into());
        })
        .await
        .unwrap();
        let running = state.active_config();
        assert_eq!(running.models.default, "local/a");
        assert!(running.models.default_is_automatic());
        assert_eq!(
            started_from_file(&home).active_config().models.default,
            "local/b",
            "the hand-written default is kept for the next start"
        );
        server.abort();
    }

    /// With providers `local` and `local/sub`, the key `local/sub/alpha`
    /// could be either one's model. A default written by hand under that
    /// key with no row is refused at start whichever listing names it; one
    /// picked in Settings is written with its row, and stays the model
    /// picked when the other provider's listing comes to name the key too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_default_key_two_providers_could_write_is_settled_by_its_row() {
        let outer = Arc::new(Mutex::new(Some(json!({"data": [{"id": "beta"}]}))));
        let inner = Arc::new(Mutex::new(Some(json!({"data": [{"id": "alpha"}]}))));
        let (outer_url, outer_server) = listing_endpoint(Arc::clone(&outer)).await;
        let (inner_url, inner_server) = listing_endpoint(Arc::clone(&inner)).await;
        let home = SwageHomeGuard::new();
        let providers = format!(
            "[providers.entries.local]\nprotocol = \"openai\"\nbase_url = \"{outer_url}\"\n\n\
             [providers.entries.\"local/sub\"]\nprotocol = \"openai\"\nbase_url = \"{inner_url}\"\n"
        );
        std::fs::write(home.path().join("config.toml"), &providers).unwrap();
        let state = started_from_file(&home);
        read_listing_again(&state).await;

        std::fs::write(
            home.path().join("config.toml"),
            format!("[models]\ndefault = \"local/sub/alpha\"\n\n{providers}"),
        )
        .unwrap();
        let refused = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect_err("a default the listing alone would decide is refused");
        assert!(refused.to_string().contains("local/sub"), "{refused}");

        // Picked in Settings instead, the default is written with its row.
        std::fs::write(home.path().join("config.toml"), &providers).unwrap();
        save_edit(&state, |document| {
            document.default_model = "local/sub/alpha".into();
        })
        .await
        .unwrap();
        let state = started_from_file(&home);
        *outer.lock().unwrap() = Some(json!({"data": [{"id": "beta"}, {"id": "sub/alpha"}]}));
        read_listing_again(&state).await;
        let config = state.active_config();
        let default = &config.models.entries[&config.models.default];
        assert_eq!(
            (
                config.models.default.as_str(),
                default.provider_id.as_str(),
                default.model_id.as_str()
            ),
            ("local/sub/alpha", "local/sub", "alpha")
        );
        outer_server.abort();
        inner_server.abort();
    }

    /// A default written into `config.toml` by hand with a row of its own,
    /// and not yet loaded, while Swage's default runs, blocks neither a
    /// listing read nor a save about something else: the read leaves the
    /// file as written, and the next start takes the hand-written default.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hand_written_default_not_yet_loaded_blocks_no_read_or_save() {
        let listing = Arc::new(Mutex::new(Some(
            json!({"data": [{"id": "alpha"}, {"id": "beta"}]}),
        )));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let home = SwageHomeGuard::new();
        write_owners_file(&home, &base_url, "");
        let state = started_from_file(&home);
        read_listing_again(&state).await;
        assert!(state.active_config().models.default_is_automatic());

        let edited = write_owners_file(
            &home,
            &base_url,
            "[models]\ndefault = \"my-choice\"\n\n\
             [models.entries.my-choice]\nprovider_id = \"local\"\nmodel_id = \"beta\"\n",
        );
        *listing.lock().unwrap() =
            Some(json!({"data": [{"id": "alpha"}, {"id": "beta"}, {"id": "new-model"}]}));
        read_listing_again(&state).await;
        assert!(
            state
                .active_config()
                .models
                .entries
                .contains_key("local/new-model"),
            "the listing was followed"
        );
        assert_eq!(read_config_file(&home), edited, "the read leaves the file");
        assert_eq!(
            started_from_file(&home).active_config().models.default,
            "my-choice"
        );

        save_edit(&state, |document| {
            document.providers.get_mut("local").unwrap().display_name = Some("Mine".into());
        })
        .await
        .expect("a save about something else is taken");
        swage_config::load_resolved_config_from(home.path(), &ScopeLocation::General, "default")
            .expect("the file the save wrote loads");
        server.abort();
    }

    /// A diagnosis setting naming a model the listing has since dropped
    /// refuses no save that leaves the setting be.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_diagnosis_model_gone_from_the_listing_refuses_no_other_save() {
        let listing = Arc::new(Mutex::new(Some(
            json!({"data": [{"id": "a"}, {"id": "b"}]}),
        )));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let home = SwageHomeGuard::new();
        write_owners_file(&home, &base_url, "");
        read_listing_again(&started_from_file(&home)).await;
        write_owners_file(
            &home,
            &base_url,
            "[context]\ndiagnosis_reader_model = \"local/b\"\n",
        );
        let state = started_from_file(&home);
        *listing.lock().unwrap() = Some(json!({"data": [{"id": "a"}]}));
        read_listing_again(&state).await;
        assert!(!state.active_config().models.entries.contains_key("local/b"));

        save_edit(&state, |document| {
            document.providers.get_mut("local").unwrap().display_name = Some("Mine".into());
        })
        .await
        .expect("a save that leaves diagnosis be is taken");
        assert!(read_config_file(&home).contains("diagnosis_reader_model = \"local/b\""));
        server.abort();
    }

    fn baseline_of(
        page: &swage_protocol::client::settings::SettingsResponse,
    ) -> swage_protocol::client::settings::ModelCatalogueBaseline {
        let document = super::super::saved_document(page);
        swage_protocol::client::settings::ModelCatalogueBaseline {
            key_updates: Default::default(),
            light_model: None,
            default_provider: document.default_provider,
            providers: document.providers,
            default_model: document.default_model,
            default_model_automatic: document.default_model_automatic,
            models: document.models,
            generation_presets: document.generation_presets,
        }
    }

    /// A default the owner writes into `config.toml` is theirs even where it
    /// is the one Swage settled on: a listing that drops its model is
    /// followed, and the default stays, marked missing from the listing,
    /// with the file as written.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_default_written_by_hand_stays_the_owners_when_it_matches_swages() {
        let listing = Arc::new(Mutex::new(Some(
            json!({"data": [{"id": "a"}, {"id": "b"}]}),
        )));
        let (base_url, server) = listing_endpoint(Arc::clone(&listing)).await;
        let home = SwageHomeGuard::new();
        write_owners_file(&home, &base_url, "");
        let state = started_from_file(&home);
        read_listing_again(&state).await;
        assert_eq!(state.active_config().models.default, "local/a");
        let owners = write_owners_file(&home, &base_url, "[models]\ndefault = \"local/a\"\n");
        let state = started_from_file(&home);

        *listing.lock().unwrap() = Some(json!({"data": [{"id": "b"}, {"id": "c"}]}));
        read_listing_again(&state).await;
        let config = state.active_config();
        assert!(
            config.models.entries.contains_key("local/c"),
            "the listing was followed"
        );
        assert_eq!(config.models.default, "local/a");
        assert!(config.models.entries["local/a"].missing_from_listing);
        assert_eq!(read_config_file(&home), owners);
        assert_eq!(
            started_from_file(&home).active_config().models.default,
            "local/a"
        );
        server.abort();
    }

    fn listed(name: &str) -> ListedCapabilities {
        ListedCapabilities {
            name: Some(name.into()),
            supports_tools: Some(false),
            ..ListedCapabilities::default()
        }
    }
}
