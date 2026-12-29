//! Keeping what a check of a model found.
//!
//! A check sends a model on its provider a few small requests to see what
//! it does, where neither a person nor the provider's listing says. What
//! it found is kept with the saved listings beside the configuration
//! ([`swage_config::model_listing`]), and [`keep_check_findings`] is the
//! one writer of it: the findings are written through
//! [`super::change_catalogue_locked`], so the file, the running configuration, the
//! providers built from it and the audit trail change together, and the
//! next reader of the answer ([`swage_config::ModelEndpointConfig`]'s
//! accessors, which weigh a finding against a person's own answer and the
//! listing's) reads what the check found.
//!
//! A finding is one of two things for each answer the check asked for: the
//! answer, or that the check could not tell
//! ([`swage_protocol::client::settings::Checked`]). A check that could not
//! tell writes that, and never the answer it would have guessed.
//!
//! [`asking`] sends a check's requests and reads the replies, and
//! [`image_refusal`] a refusal of the one that shows a picture. [`when`]
//! decides that a model is to be asked, and what.

mod asking;
mod image_refusal;
mod when;

use crate::provider_keys::ProviderKeys;
use swage_config::{CheckedCapabilities, ModelConnection};

pub use when::{ModelChecks, check_model};
pub(crate) use when::{PendingChecks, before_use, queue_newly_chosen};

use super::{SettingsEdit, SettingsEntity, change_catalogue_locked};
use crate::config_change::ConfigChangeCaller;
use crate::error::ApiError;
use crate::question::keep_change::{self, SaveKind};
use crate::state::AppState;

/// Settle the selected model's API in the catalogue that all parts of
/// this work will read. A caller that can be stopped races this future
/// against its stop signal. The shared greeting lives on for other users.
pub(crate) async fn prepare_selected_model(
    state: &AppState,
    config: &mut swage_config::ResolvedConfig,
    sessions: Option<Vec<uuid::Uuid>>,
) -> Result<(), swage_core::ProviderError> {
    if let Some(found) = before_use(state, config, &config.models.default, sessions).await? {
        *config = *found;
    }
    Ok(())
}

/// What one check found of one model.
pub struct CheckFindings<'a> {
    pub provider_id: &'a str,
    /// Where the requests went, named from the key they carried.
    pub connection: &'a ModelConnection,
    /// The upstream provider the endpoint named as serving the requests,
    /// where it relays the model and named one.
    pub upstream: Option<&'a str>,
    /// Each answer the check asked for, found or not; an answer it did not
    /// ask for is left unset and keeps what an earlier check found.
    pub found: CheckedCapabilities,
}

/// A change to the provider's choice of API also supersedes a check,
/// although the listing at this address can still be used.
fn same_target(
    a: &swage_config::ProviderEndpointConfig,
    b: &swage_config::ProviderEndpointConfig,
) -> bool {
    a.api == b.api && super::same_endpoint(a, b)
}

#[derive(PartialEq, Eq)]
enum Kept {
    Changed,
    Unchanged,
    Superseded,
    /// The provider's key could not be read, so whose the findings are
    /// cannot be told, for this reason.
    KeyUnread(String),
}

/// Keep `findings`, recording the change in the audit trail. Returns
/// whether anything held changed: findings that match what is held, that
/// ask for no answer, or that were made on an endpoint the provider no
/// longer reaches, write nothing.
pub async fn keep_check_findings(
    state: &AppState,
    findings: CheckFindings<'_>,
) -> Result<bool, ApiError> {
    Ok(store_findings(state, findings).await? == Kept::Changed)
}

async fn store_findings(state: &AppState, findings: CheckFindings<'_>) -> Result<Kept, ApiError> {
    let CheckFindings {
        provider_id,
        connection,
        upstream,
        found,
    } = findings;
    let model_id = &connection.model;
    let guard = keep_change::writer(state).await;
    let active = state.active_config();
    let keys = ProviderKeys::new(&state.secret_manager);
    let now = match when::Target::saved(&active, provider_id, model_id, keys.clone()).await {
        Ok(Some(now)) => now,
        Ok(None) => return Ok(Kept::Superseded),
        Err(swage_core::ProviderError::KeyUnavailable { message, .. }) => {
            return Ok(Kept::KeyUnread(message));
        }
        Err(error) => return Ok(Kept::KeyUnread(error.to_string())),
    };
    // This fresh read, under the same lock as a save, also selects
    // which account's replies Settings should show after a file edit.
    state.provider_standings.key_found(
        provider_id,
        &active.providers.entries[provider_id],
        &crate::provider_keys::BuiltKey::Sent(now.connection.account.key.clone()),
    );
    if !now.connection.is_described_by(connection) {
        return Ok(Kept::Superseded);
    }
    let endpoint = &active.providers.entries[provider_id];
    let mut listings = active.models.listings;
    if found.is_empty()
        || !listings.record_check(
            provider_id,
            endpoint,
            model_id,
            upstream,
            found.clone(),
            connection.account.key.clone(),
        )
    {
        return Ok(Kept::Unchanged);
    }
    let summary = format!(
        "A check of model {model_id} on provider {provider_id}{} found: {}",
        upstream.map_or_else(String::new, |upstream| format!(" through {upstream}")),
        describe(&found)
    );
    Box::pin(change_catalogue_locked(
        guard,
        state,
        &keys,
        ConfigChangeCaller::MODEL_CHECK,
        SettingsEntity::ModelProvider(provider_id),
        SaveKind::Following,
        |_, saved, _| {
            *saved = listings;
            Ok(SettingsEdit {
                action: "keep_model_check",
                summary,
            })
        },
        || {},
    ))
    .await?;
    Ok(Kept::Changed)
}

/// Each answer the check asked for, as the audit trail names it: the
/// answer's own field name with what was found, or `not known`.
fn describe(found: &CheckedCapabilities) -> String {
    let answers = serde_json::to_value(found).expect("a check's findings serialise as JSON");
    answers
        .as_object()
        .into_iter()
        .flatten()
        // The API the answers were asked over says how they were found.
        .filter(|(_, checked)| checked.get("checked_at").is_some())
        .map(|(name, checked)| match checked.get("answer") {
            Some(answer) => format!("{name} is {answer}"),
            None if checked.get("failed").is_some() => {
                format!("{name} is not known, since asking failed")
            }
            None => format!("{name} is not known"),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
#[path = "tests.rs"]
mod asking_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use swage_config::{CapabilitySource, Checked, ModelListings};
    use swage_storage::{SqliteStorage, Storage, TopicStore};

    use super::*;
    use crate::test_support::SwageHomeGuard;

    const BASE_URL: &str = "http://127.0.0.1:9/v1";

    async fn configured() -> (AppState, SwageHomeGuard) {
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
            "providers": {"local": {"protocol": "openai", "base_url": BASE_URL}},
            "default_model": "local:chat",
            "models": {
                "local:chat": {"provider_id": "local", "model_id": "chat", "aliases": []}
            },
            "generation_presets": {},
        }))
        .unwrap();
        crate::settings::save_settings(&state, document)
            .await
            .unwrap();
        (state, home)
    }

    fn drops_earlier_reasoning(answer: Option<bool>) -> CheckedCapabilities {
        CheckedCapabilities {
            drops_earlier_reasoning: Some(Checked {
                answer,
                failed: false,
                checked_at: chrono::Utc::now(),
            }),
            asked_over: Some(swage_config::OpenAiApi::ChatCompletions),
            ..CheckedCapabilities::default()
        }
    }

    async fn keep(state: &AppState, found: CheckedCapabilities) -> bool {
        let checked_on = state.active_config().providers.entries["local"].clone();
        keep_check_findings(
            state,
            CheckFindings {
                provider_id: "local",
                connection: &ModelConnection::of(
                    &checked_on,
                    &state.active_config().models.entries["local:chat"],
                    None,
                )
                .over(swage_config::CheckApi::ChatCompletions),
                upstream: None,
                found,
            },
        )
        .await
        .unwrap()
    }

    /// The pattern every checked answer follows, end to end: what a check
    /// found is saved beside the configuration, read by the turn's own
    /// accessor, stated on the model's row with its source, and gives way
    /// to a person's own answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_s_finding_is_saved_and_read_by_a_turn_and_the_models_row() {
        let (state, home) = configured().await;
        let row = |settings: &swage_protocol::client::settings::SettingsResponse| {
            settings.models["local:chat"]
                .answers
                .clone()
                .expect("the model's provider is configured")
                .drops_earlier_reasoning
        };
        let settings = crate::settings::load_settings(&state).await.unwrap();
        assert_eq!(row(&settings).source, CapabilitySource::ProtocolDefault);
        assert!(row(&settings).answer);

        let found = drops_earlier_reasoning(Some(false));
        assert!(keep(&state, found.clone()).await);
        assert!(!keep(&state, found.clone()).await, "nothing new to keep");

        let config = state.active_config();
        let route =
            swage_config::resolve_provider_route(&config.models, &config.providers, None).unwrap();
        let read = route
            .model
            .drops_earlier_reasoning(&route.endpoint.protocol);
        assert!(!read.answer);
        assert_eq!(read.source, CapabilitySource::Check);

        let settings = crate::settings::load_settings(&state).await.unwrap();
        assert_eq!(row(&settings).source, CapabilitySource::Check);
        assert!(!row(&settings).answer);
        assert_eq!(settings.models["local:chat"].checked, found);

        let saved = ModelListings::load(home.path()).unwrap();
        assert_eq!(
            saved
                .found_of("local", &config.providers.entries["local"], "chat")
                .0,
            found
        );

        assert!(keep(&state, drops_earlier_reasoning(None)).await);
        let settings = crate::settings::load_settings(&state).await.unwrap();
        assert_eq!(row(&settings).source, CapabilitySource::NotKnown);
        assert!(
            row(&settings).answer,
            "a turn goes by the protocol's answer until a check can tell"
        );

        crate::settings::change_settings(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            SettingsEntity::Document,
            |document| {
                let model = document.models.get_mut("local:chat").unwrap();
                model.capabilities.drops_earlier_reasoning = Some(false);
                Ok(SettingsEdit {
                    action: "save_settings",
                    summary: "local:chat keeps earlier reasoning".to_owned(),
                })
            },
        )
        .await
        .unwrap();
        let settings = crate::settings::load_settings(&state).await.unwrap();
        assert_eq!(row(&settings).source, CapabilitySource::Model);
        assert!(!row(&settings).answer);
        let found = settings.models["local:chat"].found.clone().unwrap();
        assert_eq!(
            found.drops_earlier_reasoning.source,
            CapabilitySource::NotKnown,
            "the row still says what clearing the person's answer returns to"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn findings_made_on_an_endpoint_the_provider_no_longer_reaches_are_dropped() {
        let (state, _home) = configured().await;
        let mut elsewhere = state.active_config().providers.entries["local"].clone();
        elsewhere.base_url = Some("http://127.0.0.1:9/other".to_owned());
        let kept = keep_check_findings(
            &state,
            CheckFindings {
                provider_id: "local",
                connection: &ModelConnection::of(
                    &elsewhere,
                    &state.active_config().models.entries["local:chat"],
                    None,
                )
                .over(swage_config::CheckApi::ChatCompletions),
                upstream: None,
                found: drops_earlier_reasoning(Some(false)),
            },
        )
        .await
        .unwrap();
        assert!(!kept);
        assert!(state.active_config().models.listings.checks.is_empty());
    }
}
