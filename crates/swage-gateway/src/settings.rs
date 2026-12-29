use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;

use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::config_change::ConfigChangeCaller;
use crate::error::ApiError;
use crate::installed_program::{self, program::Program};
use crate::question::keep_change::{self, SaveKind};
use crate::secret::{
    CreateSecretRequest, RotateSecretRequest, parse_secret_reference, prepare_secret_creation,
    prepared_secret_reference,
};
use crate::state::AppState;

mod anthropic_discovery;
pub(crate) mod choices;
mod google_discovery;
mod listing_call;
pub(crate) mod listing_refresh;
pub mod model_check;
mod model_listing;
pub(crate) mod scope_files;
mod tool_rules;

pub use swage_protocol::client::settings::{
    DiscoveredModel, ListedCapabilities, ModelCapabilitiesConfig, ModelDiscoveryResponse,
    ModelSettings, ProtocolDefault, ProviderCapabilitiesRequest, ProviderCapabilitiesResponse,
    ProviderSettings, RestartStatusResponse, SaveProviderSettings, SaveSettingsRequest,
    SettingsResponse, SettingsRevision,
};

fn try_wire_from_config<W: DeserializeOwned, C: Serialize>(value: C) -> Result<W, ApiError> {
    serde_json::from_value(
        serde_json::to_value(value)
            .map_err(|error| ApiError::validation(format!("invalid runtime settings: {error}")))?,
    )
    .map_err(|error| ApiError::validation(format!("invalid runtime settings: {error}")))
}

#[cfg(test)]
fn wire_from_config<W: DeserializeOwned, C: Serialize>(value: C) -> W {
    try_wire_from_config(value).expect("test config and wire settings shapes match")
}

fn config_from_wire<C: DeserializeOwned, W: Serialize>(value: W) -> Result<C, ApiError> {
    serde_json::from_value(
        serde_json::to_value(value)
            .map_err(|error| ApiError::validation(format!("invalid settings: {error}")))?,
    )
    .map_err(|error| ApiError::validation(format!("invalid settings: {error}")))
}

async fn write_config_atomically(path: &std::path::Path, body: &str) -> Result<(), ApiError> {
    if path.parent().is_none() {
        return Err(ApiError::validation(
            "config path has no parent directory".to_string(),
        ));
    }
    if path.file_name().and_then(|name| name.to_str()).is_none() {
        return Err(ApiError::validation(
            "config path has no valid file name".to_string(),
        ));
    }
    #[cfg(test)]
    config_write_pause::wait(path).await;
    let path = path.to_path_buf();
    let body = body.as_bytes().to_vec();
    tokio::task::spawn_blocking(move || swage_client::runtime::write_atomically(&path, &body))
        .await
        .map_err(|error| ApiError::validation(format!("failed to write config: {error}")))?
        .map_err(|error| ApiError::validation(format!("failed to write config: {error}")))
}

pub async fn load_settings(state: &AppState) -> Result<SettingsResponse, ApiError> {
    let mut settings = settings_from_config(
        state.active_config(),
        state.gateway_run,
        state.restart_required().await?,
        state.can_restart(),
    )?;
    read_provider_state(state, &mut settings).await;
    Ok(settings)
}

/// Add what the configuration does not hold of each provider: when its key
/// was last changed, and what last stopped the gateway using it.
async fn read_provider_state(state: &AppState, settings: &mut SettingsResponse) {
    settings.provider_problems = state
        .active_config()
        .providers
        .entries
        .iter()
        .filter_map(|(id, endpoint)| {
            let problem = state.provider_standings.problem(id, endpoint)?;
            Some((id.clone(), problem))
        })
        .collect();
    // A rotation keeps its reference. Compare the store's change time without
    // reading the key itself. Missing metadata must not prevent repairing a key.
    for provider in settings.providers.values_mut() {
        if let Some(reference) = &provider.api_key_secret_ref
            && let Ok(id) = parse_secret_reference(reference)
            && let Ok(updated) = state.secret_manager.last_changed(id).await
        {
            provider.key_updated_at = Some(updated.to_rfc3339());
        }
    }
}

fn settings_from_config(
    config: swage_config::ResolvedConfig,
    gateway_run: uuid::Uuid,
    restart_required: bool,
    can_restart: bool,
) -> Result<SettingsResponse, ApiError> {
    let providers = config
        .providers
        .entries
        .iter()
        .map(|(id, provider)| -> Result<_, ApiError> {
            Ok((
                id.clone(),
                ProviderSettings {
                    adapter: provider.adapter.clone(),
                    display_name: provider.display_name.clone(),
                    protocol: try_wire_from_config(provider.protocol.clone())?,
                    api: provider.api,
                    worker_staleness_threshold_ms: provider.worker_staleness_threshold_ms,
                    base_url: provider.base_url.clone(),
                    api_key_secret_ref: provider.api_key_secret_ref.clone(),
                    api_key_env: provider.api_key_env.clone(),
                    key_updated_at: None,
                    has_credential: provider.api_key_secret_ref.is_some()
                        || provider.api_key_env.is_some(),
                    command: provider.command.clone(),
                    state_dir: provider.state_dir.clone(),
                    program_setup: provider.program_setup,
                    plaintext_credentials: Some(try_wire_from_config(
                        provider.plaintext_credentials,
                    )?),
                },
            ))
        })
        .collect::<Result<_, _>>()?;

    // Every row, offered or switched off: each is shown and edited here.
    let models = config
        .models
        .every_row()
        .map(|(id, model)| {
            let mut row = ModelSettings::from(model.clone());
            // The answers a turn on the model reads, and what stands
            // without the person's own, so that the page states them and
            // weighs no source for itself.
            if let Some(provider) = config.providers.entries.get(&model.provider_id) {
                row.answers = Some(model.answers(&provider.protocol));
                row.found = Some(model.found_answers(&provider.protocol));
            }
            (id.clone(), row)
        })
        .collect();

    let model_effort_choices = config
        .models
        .every_row()
        .map(|(id, model)| {
            let choices = config
                .providers
                .entries
                .get(&model.provider_id)
                .map_or_else(
                    || swage_core::EffortCapability::None.choices(),
                    |provider| model.effort_choices(&provider.protocol),
                );
            (id.clone(), choices)
        })
        .collect();
    let listed_model_counts = config
        .providers
        .entries
        .iter()
        .filter_map(|(id, provider)| {
            let listing = config.models.listings.for_provider(id, provider)?;
            let named = listing
                .models
                .values()
                .filter(|model| !model.missing)
                .count();
            Some((id.clone(), u32::try_from(named).unwrap_or(u32::MAX)))
        })
        .collect();
    let agent_set_addresses = config
        .service_endpoints()
        .into_iter()
        .filter(|(setting, address)| config.endpoint_chosen_by(setting, address).by_an_agent())
        .map(|(setting, _)| setting)
        .collect();
    Ok(SettingsResponse {
        revision: SettingsRevision {
            gateway_run,
            number: config.revision,
        },
        agent_set_addresses,
        rules_renamed: Vec::new(),
        rules_taking_hold: Vec::new(),
        provider_problems: Default::default(),
        providers,
        listed_model_counts,
        model_effort_choices,
        default_provider: config.providers.default.clone(),
        models,
        default_model: config.models.default.clone(),
        default_model_automatic: config.models.default_is_automatic(),
        light_model: config.models.light.clone(),
        generation_presets: config.generation.presets.clone(),
        sandbox: config.sandbox.clone(),
        runtime: config.runtime,
        restart_required,
        can_restart,
    })
}

/// Provider information suitable for tool results and resource audit records.
#[derive(Serialize)]
pub(crate) struct ProviderOverview<'a> {
    display_name: Option<&'a str>,
    protocol: &'a swage_protocol::client::settings::ProviderProtocol,
    base_url: Option<String>,
    has_credential: bool,
}

pub(crate) fn provider_overview(provider: &ProviderSettings) -> ProviderOverview<'_> {
    ProviderOverview {
        display_name: provider.display_name.as_deref(),
        protocol: &provider.protocol,
        base_url: provider.base_url.as_deref().and_then(told_base_url),
        has_credential: provider.has_credential,
    }
}

/// The Settings document as an agent reads it: each provider's Base URL,
/// and every other setting holding an address
/// ([`swage_protocol::client::runtime_settings::address_fields`]), by its
/// origin alone, and a provider's key by `has_credential` alone, as records
/// and tool listings tell them. So no key reaches a model's context from a
/// URL's path, user, password or query, or by where the key or a sign-in
/// is kept.
pub(crate) fn as_told_to_an_agent(mut settings: SettingsResponse) -> SettingsResponse {
    for provider in settings.providers.values_mut() {
        provider.base_url = provider.base_url.as_deref().and_then(told_base_url);
        provider.api_key_env = None;
        provider.api_key_secret_ref = None;
        provider.key_updated_at = None;
        provider.state_dir = None;
    }
    let mut runtime =
        serde_json::to_value(&settings.runtime).expect("the runtime settings serialise");
    for path in swage_protocol::client::runtime_settings::address_fields() {
        let address = path
            .iter()
            .try_fold(&mut runtime, |level, part| level.get_mut(part.as_str()));
        if let Some(address) = address.filter(|address| address.is_string()) {
            let told = address.as_str().and_then(told_base_url).unwrap_or_default();
            *address = Value::String(told);
        }
    }
    settings.runtime = serde_json::from_value(runtime)
        .expect("the runtime settings read back with an address cut to its origin");
    settings
}

/// A Base URL as records and listings tell it: its origin alone, since some
/// providers take a key in the URL's path, user, password or query.
pub(crate) fn told_base_url(url: &str) -> Option<String> {
    url::Url::parse(url.trim())
        .ok()
        .map(|parsed| parsed.origin().ascii_serialization())
}

pub(crate) fn configured_provider_protocol(
    protocol: &swage_protocol::client::settings::ProviderProtocol,
) -> Result<swage_config::Protocol, ApiError> {
    config_from_wire(protocol)
}

/// A global save can name an assembly used only in a topic or agent scope.
/// Accept it when any known scope keeps it; turn-time resolution still
/// chooses the assembly for the particular session's scope and agent.
async fn validate_context_assembly(state: &AppState, name: &str) -> Result<(), ApiError> {
    let name = name.trim();
    if choices::keeps_context_assembly(state, name).await? {
        return Ok(());
    }
    Err(ApiError::validation(format!(
        "unknown context assembly '{name}': no assembly resolves in any known scope"
    )))
}

/// The entity a change to the Settings document is recorded against: the
/// whole document, or the one entity of a registered configuration resource
/// that the change addressed. Its state before and after the change is the
/// record's prior and new state.
#[derive(Clone, Copy)]
pub enum SettingsEntity<'a> {
    /// Install settings and any affected providers from a Settings page save.
    Document,
    /// One model provider, by its id, with the models it serves.
    ModelProvider(&'a str),
}

/// The resource kind of a record made against the whole Settings document.
pub(crate) const SETTINGS_DOCUMENT_KIND: &str = "settings";

type CredentialRotation = (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>);

fn provider_snapshot(
    settings: &SettingsResponse,
    id: &str,
    include_default: bool,
    credential: Option<String>,
) -> Option<serde_json::Value> {
    let models: std::collections::BTreeMap<_, _> = settings
        .models
        .iter()
        .filter(|(_, model)| model.provider_id == id)
        .collect();
    let provider = settings.providers.get(id);
    if provider.is_none() && models.is_empty() {
        return None;
    }
    let mut view = json!({ "models": models });
    // What is in force for a model is worked out from the settings here, so
    // it is no setting of its own for a record to say was changed.
    for (_, model) in view["models"].as_object_mut().into_iter().flatten() {
        let model = model
            .as_object_mut()
            .expect("a model serialises as an object");
        model.remove("answers");
        model.remove("found");
    }
    if let Some(count) = settings.listed_model_counts.get(id) {
        view["listed_model_count"] = json!(count);
    }
    if let Some(provider) = provider {
        let mut visible = json!(provider);
        visible
            .as_object_mut()
            .expect("provider object")
            .remove("key_updated_at");
        visible["base_url"] = json!(provider_overview(provider).base_url);
        if let Some(credential) = credential {
            visible["api_key"] = json!(credential);
        }
        view["providers"] = json!({ (id): visible });
    }
    if include_default {
        view["default_model"] = json!(settings.default_model);
        // Whose choice the default is: making Swage's choice the owner's
        // changes this alone.
        view["default_model_automatic"] = json!(settings.default_model_automatic);
    }
    Some(view)
}

fn install_snapshot(
    settings: &SettingsResponse,
    include_default: bool,
) -> Result<serde_json::Value, ApiError> {
    let mut value = serde_json::to_value(settings)
        .map_err(|error| ApiError::validation(format!("failed to snapshot settings: {error}")))?;
    let fields = value
        .as_object_mut()
        .expect("settings serialise as an object");
    for key in [
        "providers",
        "models",
        "model_effort_choices",
        "listed_model_counts",
        "provider_problems",
        "default_provider",
        "can_restart",
        "restart_required",
        "revision",
    ] {
        fields.remove(key);
    }
    if !include_default {
        fields.remove("default_model");
        fields.remove("default_model_automatic");
    }
    Ok(value)
}

struct SettingsAudit<'a> {
    before: &'a SettingsResponse,
    after: &'a SettingsResponse,
    action: &'static str,
    summary: &'a str,
    source: &'a str,
    session_id: Option<uuid::Uuid>,
    rotations: &'a HashMap<String, CredentialRotation>,
}

impl SettingsAudit<'_> {
    async fn record_changes(
        &self,
        state: &AppState,
        entity: SettingsEntity<'_>,
    ) -> Result<(), ApiError> {
        let mut changed = self.record(state, entity).await?;
        // Moving the default model can also change the provider that lost it.
        let addressed = match entity {
            SettingsEntity::Document => None,
            SettingsEntity::ModelProvider(id) => Some(id),
        };
        let providers: std::collections::BTreeSet<_> = [self.before, self.after]
            .into_iter()
            .flat_map(|settings| {
                settings
                    .providers
                    .keys()
                    .chain(settings.models.values().map(|model| &model.provider_id))
            })
            .filter(|id| Some(id.as_str()) != addressed)
            .collect();
        for id in providers {
            changed |= self
                .record(state, SettingsEntity::ModelProvider(id))
                .await?;
        }
        if changed {
            let _ = state
                .broadcast
                .send(swage_protocol::client::websocket::ServerEvent::SettingsChanged);
        }
        Ok(())
    }

    async fn record(&self, state: &AppState, entity: SettingsEntity<'_>) -> Result<bool, ApiError> {
        let default_provider = self
            .after
            .models
            .get(&self.after.default_model)
            .map(|model| model.provider_id.as_str());
        let (kind, id, prior_state, new_state) = match entity {
            SettingsEntity::Document => (
                SETTINGS_DOCUMENT_KIND,
                "global",
                Some(install_snapshot(self.before, default_provider.is_none())?),
                Some(install_snapshot(self.after, default_provider.is_none())?),
            ),
            SettingsEntity::ModelProvider(id) => {
                // A provider that gains or loses the default model shows it
                // on both sides: the model it replaced, or the one that
                // replaced it.
                let lost_default = self
                    .before
                    .models
                    .get(&self.before.default_model)
                    .is_some_and(|model| model.provider_id == id);
                let include_default = lost_default || default_provider == Some(id);
                let rotation = self.rotations.get(id);
                let mut prior = provider_snapshot(
                    self.before,
                    id,
                    include_default,
                    rotation.map(|pair| format!("Stored {}", pair.0.to_rfc3339())),
                )
                .or_else(|| {
                    include_default.then(|| {
                        json!({
                            "default_model": self.before.default_model,
                            "default_model_automatic": self.before.default_model_automatic,
                        })
                    })
                });
                let mut new = provider_snapshot(
                    self.after,
                    id,
                    include_default,
                    rotation.map(|pair| format!("Replaced {}", pair.1.to_rfc3339())),
                );
                if let (Some(before), Some(after), Some(prior), Some(new)) = (
                    self.before.providers.get(id),
                    self.after.providers.get(id),
                    prior.as_mut(),
                    new.as_mut(),
                ) && before.base_url != after.base_url
                    && prior["providers"][id]["base_url"] == new["providers"][id]["base_url"]
                {
                    // The visible endpoint stayed the same. Record the change
                    // without retaining the hidden URL details.
                    let visible = new["providers"][id]["base_url"].as_str();
                    new["providers"][id]["base_url"] = json!(match visible {
                        Some(url) => format!("{url} (redacted details changed)"),
                        None => "Redacted URL details changed".to_owned(),
                    });
                }
                // A provider that gains or loses the Light work model shows
                // it on both sides, as it does the default model.
                let serves = |settings: &SettingsResponse, key: &str| {
                    settings
                        .models
                        .get(key)
                        .is_some_and(|model| model.provider_id == id)
                };
                if self.before.light_model != self.after.light_model
                    && (serves(self.before, &self.before.light_model)
                        || serves(self.after, &self.after.light_model))
                {
                    let prior = prior.get_or_insert_with(|| json!({}));
                    prior["light_model"] = json!(self.before.light_model);
                    let new = new.get_or_insert_with(|| json!({}));
                    new["light_model"] = json!(self.after.light_model);
                }
                (
                    swage_tool::configuration::MODEL_PROVIDER.kind(),
                    id,
                    prior,
                    new,
                )
            }
        };
        if prior_state == new_state {
            return Ok(false);
        }
        crate::config_change::record_config_change(
            state,
            crate::config_change::ConfigChange {
                entity_kind: kind,
                entity_id: id,
                action: self.action,
                source: self.source,
                session_id: self.session_id,
                summary: self.summary,
                prior_state,
                new_state,
            },
        )
        .await?;
        Ok(true)
    }
}

/// What one edit of the Settings document did, in the settings surface's
/// terms, for its record.
pub struct SettingsEdit {
    /// The operation, as `configuration_change` records name one.
    pub action: &'static str,
    /// One line naming each setting the edit changed and its new value.
    pub summary: String,
}

/// The Settings document as it stands, in the form a save takes. No
/// credential is pasted and no runtime section is given, so saving it back
/// unedited leaves both as they are.
pub(crate) fn saved_document(settings: &SettingsResponse) -> SaveSettingsRequest {
    SaveSettingsRequest {
        model_baseline: None,
        runtime_baseline: None,
        renamed_bundles: None,
        default_provider: settings.default_provider.clone(),
        providers: settings
            .providers
            .iter()
            .map(|(id, provider)| {
                (
                    id.clone(),
                    SaveProviderSettings {
                        display_name: provider.display_name.clone(),
                        protocol: provider.protocol.clone(),
                        api: provider.api,
                        worker_staleness_threshold_ms: provider.worker_staleness_threshold_ms,
                        base_url: provider.base_url.clone(),
                        api_key_secret_ref: provider.api_key_secret_ref.clone(),
                        api_key_env: provider.api_key_env.clone(),
                        api_key: None,
                        command: provider.command.clone(),
                        adapter: provider.adapter.clone(),
                        state_dir: provider.state_dir.clone(),
                        program_setup: Some(provider.program_setup),
                        plaintext_credentials: provider.plaintext_credentials,
                    },
                )
            })
            .collect(),
        default_model: settings.default_model.clone(),
        default_model_automatic: settings.default_model_automatic,
        light_model: Some(settings.light_model.clone()),
        models: settings.models.clone().into_iter().collect(),
        generation_presets: settings.generation_presets.clone(),
        runtime: Default::default(),
    }
}

/// The default model a save leaves, and whether it is the owner's.
///
/// A default the save names and does not leave to Swage
/// (`automatic`) is the owner's, the model already in force included, and
/// is kept whatever its listing says of it; a switched-off model the save
/// newly names is left for validation to refuse, since only the person
/// switches a model back on. Swage chooses the default instead where the
/// save names none, leaves it to Swage, or switches the owner's default
/// off, by [`swage_config::ModelCatalogConfig::settle_automatic_default`]
/// over what the save offers: a default left to Swage stands while it is
/// offered. Swage's choice is recorded in `listings` and never written as
/// the owner's.
fn settle_default_model(
    default_model: String,
    automatic: bool,
    default_provider: &str,
    requested_models: &mut HashMap<String, swage_protocol::client::settings::ModelSettings>,
    providers: &HashMap<String, swage_config::ProviderEndpointConfig>,
    listings: &mut swage_config::ModelListings,
    previous: &swage_config::ModelCatalogConfig,
) -> (String, bool) {
    let mut offered = swage_config::ModelCatalogConfig {
        light: String::new(),
        default: String::new(),
        // The rows as the save writes them: one that sets anything of its
        // own, being switched off included, is the owner's, so the listing
        // does not offer its model again under the row's key.
        entries: requested_models
            .iter()
            .map(|(id, model)| {
                let mut row = swage_config::ModelEndpointConfig::from(model.clone());
                row.from_listing &= row.sets_nothing_of_its_own();
                (id.clone(), row)
            })
            .collect(),
        withheld: HashMap::new(),
        listings: listings.clone(),
    };
    offered.serve(&swage_config::ProviderCatalogConfig {
        default: default_provider.to_owned(),
        entries: providers.clone(),
    });
    let switched_off_by_save =
        default_model == previous.default && offered.withheld.contains_key(&default_model);
    if !automatic && !default_model.is_empty() && !switched_off_by_save {
        listings.settled_default = None;
        return (default_model, true);
    }
    offered.listings.settled_default =
        Some(default_model).filter(|name| automatic && !name.is_empty());
    let chosen = offered
        .settle_automatic_default(previous.entries.get(&previous.default))
        .map(str::to_owned);
    listings.settled_default.clone_from(&chosen);
    let Some(key) = chosen else {
        return (String::new(), false);
    };
    let row = offered
        .entries
        .remove(&key)
        .expect("the chosen key is offered");
    requested_models
        .entry(key.clone())
        .or_insert_with(|| row.into());
    (key, false)
}

/// Resolve a proposed install with the listings it will have. Like a
/// full load, choose afresh if no saved choice is still offered.
fn resolve_catalogue(
    mut partial: swage_config::PartialConfig,
    listings: &swage_config::ModelListings,
) -> swage_config::ResolvedConfig {
    partial.model_listings = Some(listings.clone());
    let mut config = swage_config::merge::resolve(partial);
    if config.models.default.is_empty() {
        config.models.settle_automatic_default(None);
    }
    config
}

/// What `config.toml` holds of the catalogue: the owner's providers, the
/// default the owner chose, the owner's model rows and the generation
/// presets.
struct OwnerCatalogue<'a> {
    default_provider: &'a str,
    providers: &'a HashMap<String, swage_config::ProviderEndpointConfig>,
    default_model: &'a str,
    light_model: &'a str,
    models: &'a HashMap<String, swage_config::ModelEndpointConfig>,
    generation_presets: &'a HashMap<String, swage_config::GenerationPresetConfig>,
}

/// Set the sections of `partial` that hold `catalogue`.
fn write_owner_catalogue(partial: &mut swage_config::PartialConfig, catalogue: OwnerCatalogue<'_>) {
    partial.providers = Some(swage_config::merge::PartialProviderCatalogConfig {
        default: Some(catalogue.default_provider.to_owned()),
        entries: Some(catalogue.providers.clone()),
    });
    partial.models = Some(swage_config::merge::PartialModelCatalogConfig {
        default: Some(catalogue.default_model.to_owned()),
        light: (!catalogue.light_model.is_empty()).then(|| catalogue.light_model.to_owned()),
        default_model_id: None,
        entries: Some(catalogue.models.clone()),
    });
    partial.generation = (!catalogue.generation_presets.is_empty()).then(|| {
        swage_config::merge::PartialGenerationConfig {
            presets: Some(catalogue.generation_presets.clone()),
        }
    });
}

/// Apply the same row edits to the file as to a page that has been left
/// open. A row added by hand remains on disk, out of the running catalogue.
fn update_file_catalogue(
    file: &mut swage_config::PartialConfig,
    file_default: &str,
    before: swage_config::PartialConfig,
    after: &swage_config::PartialConfig,
) -> Result<(), ApiError> {
    let old = before.providers.unwrap_or_default();
    let new = after
        .providers
        .as_ref()
        .expect("owner catalogue includes providers");
    let providers = file.providers.get_or_insert_default();
    if old.default != new.default {
        providers.default.clone_from(&new.default);
    }
    providers.entries = file_rows(
        "Provider",
        old.entries,
        &new.entries,
        providers.entries.take(),
    )?;

    let old = before.models.unwrap_or_default();
    let new = after
        .models
        .as_ref()
        .expect("owner catalogue includes models");
    let models = file.models.get_or_insert_default();
    // default_model_id overrides the row's upstream ID on load. When
    // changing either the default or that ID, move the file's effective
    // ID onto its row before applying the edit. Otherwise it would follow
    // the new default, be lost, or mask the edited ID on the next start.
    let id_of = |catalogue: &swage_config::merge::PartialModelCatalogConfig| {
        catalogue
            .entries
            .as_ref()?
            .get(file_default)
            .map(|row| row.model_id.clone())
    };
    if (old.default != new.default || id_of(&old) != id_of(new))
        && let Some(model_id) = models.default_model_id.take()
    {
        let row = models
            .entries
            .get_or_insert_default()
            .entry(file_default.to_owned())
            .or_default();
        row.model_id = model_id;
        models.default = Some(file_default.to_owned());
    }
    if old.default != new.default {
        models.default.clone_from(&new.default);
    }
    if old.light != new.light {
        models.light.clone_from(&new.light);
    }
    models.entries = file_rows("Model", old.entries, &new.entries, models.entries.take())?;

    let presets = file_rows(
        "Generation preset",
        before.generation.and_then(|section| section.presets),
        &after
            .generation
            .as_ref()
            .and_then(|section| section.presets.clone()),
        file.generation.take().and_then(|section| section.presets),
    )?;
    file.generation = presets.map(|presets| swage_config::merge::PartialGenerationConfig {
        presets: Some(presets),
    });
    if providers.entries.is_none() && providers.default.is_none() {
        file.providers = None;
    }
    if models.entries.is_none()
        && models.default.is_none()
        && models.light.is_none()
        && models.default_model_id.is_none()
    {
        file.models = None;
    }
    Ok(())
}

fn file_rows<Row: Clone + Serialize + DeserializeOwned>(
    entity: &str,
    before: Option<HashMap<String, Row>>,
    after: &Option<HashMap<String, Row>>,
    file: Option<HashMap<String, Row>>,
) -> Result<Option<HashMap<String, Row>>, ApiError> {
    let present = file.is_some();
    let rows = apply_catalogue_edits(
        entity,
        before.unwrap_or_default(),
        after.clone().unwrap_or_default(),
        &file.unwrap_or_default(),
    )
    .map_err(|error| ApiError::validation(format!("Check config.toml. {}", error.message())))?;
    Ok((present || !rows.is_empty()).then_some(rows))
}

/// `partial` as a TOML value, which compares its tables by content.
fn toml_value(partial: &swage_config::PartialConfig) -> Result<toml::Value, ApiError> {
    toml::Value::try_from(partial)
        .map_err(|error| ApiError::validation(format!("failed to serialise settings: {error}")))
}

/// `next`, where it names something other than `previous`.
fn newly_named<'a>(next: Option<&'a String>, previous: Option<&String>) -> Option<&'a String> {
    next.filter(|name| Some(*name) != previous)
}

/// What this save does to a diagnosis setting that the catalogue it leaves
/// cannot serve. A save is judged on what it changes: a diagnosis model it
/// newly names must be in the catalogue and offered, and a model a setting
/// names that was offered must not be switched off by the save. A name that
/// left the catalogue earlier, whether a listing dropped it or the file was
/// edited by hand since it was loaded, refuses no save that leaves it be;
/// its reader reports it when diagnosis runs.
fn diagnosis_models_the_save_breaks(
    resolved: &swage_config::ResolvedConfig,
    next: &swage_config::ContextConfig,
    previous_config: &swage_config::ResolvedConfig,
    path: &std::path::Path,
) -> Vec<swage_config::ConfigProblem> {
    let previous = &previous_config.runtime.context;
    [
        (
            "diagnosis_reader_model",
            &next.diagnosis_reader_model,
            &previous.diagnosis_reader_model,
        ),
        (
            "diagnosis_synthesis_model",
            &next.diagnosis_synthesis_model,
            &previous.diagnosis_synthesis_model,
        ),
    ]
    .into_iter()
    .filter_map(|(field, next, previous)| {
        let name = next.as_ref()?;
        let newly_named = newly_named(Some(name), previous.as_ref()).is_some();
        // A name two providers could have written as a listing key, with no
        // row of the owner's, is refused where the save names it or makes
        // it so, such as by adding the second provider.
        if let Some(readings) = swage_config::validation::ambiguous_listing_name(name, resolved)
            && (newly_named
                || swage_config::validation::ambiguous_listing_name(name, previous_config)
                    .is_none())
        {
            return Some(swage_config::ConfigProblem {
                file_path: path.to_path_buf(),
                field_path: Some(format!("context.{field}")),
                kind: swage_config::ConfigProblemKind::SemanticError {
                    message: format!(
                        "context.{field} '{name}' could name {readings}; add a \
                         [models.entries.\"{name}\"] row naming its provider_id and model_id, \
                         or name the model by its row's key or alias"
                    ),
                },
            });
        }
        let models = &resolved.models;
        if swage_config::validation::model_catalogue_contains(models, name) {
            return None;
        }
        let switched_off =
            swage_config::validation::diagnosis_model_is_switched_off(resolved, name);
        let was_offered =
            swage_config::validation::model_catalogue_contains(&previous_config.models, name);
        let owner_row_removed = previous_config
            .models
            .entries
            .iter()
            .any(|(key, row)| !row.from_listing && (key == name || row.aliases.contains(name)));
        let message = if switched_off
            && (newly_named
                || owner_row_removed
                || (was_offered && models.withheld.contains_key(name)))
        {
            format!(
                "context.{field} names model '{name}', which is switched off; choose another \
                 model for context.{field}, or clear it, before switching this one off"
            )
        } else if newly_named || owner_row_removed {
            format!(
                "context.{field} references '{name}', which is neither a model entry nor an \
                 alias of one"
            )
        } else {
            return None;
        };
        Some(swage_config::ConfigProblem {
            file_path: path.to_path_buf(),
            field_path: Some(format!("context.{field}")),
            kind: swage_config::ConfigProblemKind::SemanticError { message },
        })
    })
    .collect()
}

/// A default effort this save sets or changes on a model that is served no
/// effort control as the catalogue now stands. Loading the configuration
/// judges only what a row's own effort setting contradicts, since a listing
/// changes without the owner; a default effort written now over no control
/// is refused here instead, so it is never taken silently.
fn unserved_new_default_efforts(
    resolved: &swage_config::ResolvedConfig,
    previous: &swage_config::ModelCatalogConfig,
    path: &std::path::Path,
) -> Vec<swage_config::ConfigProblem> {
    resolved
        .models
        .every_row()
        .filter_map(|(key, row)| {
            let level = row.default_effort?;
            let unchanged = previous
                .every_row()
                .any(|(earlier, model)| earlier == key && model.default_effort == Some(level));
            let protocol = &resolved.providers.entries.get(&row.provider_id)?.protocol;
            let control = row.served_effort(protocol);
            (!unchanged
                && control.validate().is_ok()
                && swage_core::served_effort_level(level, &control).is_none())
            .then(|| swage_config::ConfigProblem {
                file_path: path.to_path_buf(),
                field_path: Some(format!("models.entries.{key}.default_effort")),
                kind: swage_config::ConfigProblemKind::SemanticError {
                    message: format!(
                        "no request to model '{key}' \
                             would carry a default effort of {level}; remove the setting"
                    ),
                },
            })
        })
        .collect()
}

// A newly selected reference needs the same destination checks as a paste,
// even though it writes nothing to the credential store.
fn supplies_provider_key(
    edited: &SaveProviderSettings,
    previous_reference: Option<&str>,
    previous_env: Option<&str>,
) -> bool {
    edited.api_key.as_deref().is_some_and(|key| !key.is_empty())
        || (edited.api_key_secret_ref.is_some()
            && edited.api_key_secret_ref.as_deref() != previous_reference)
        || (edited.api_key_env.is_some() && edited.api_key_env.as_deref() != previous_env)
}

/// Save the install's settings. A catalogue baseline lets a page apply its
/// provider, model and default edits over the configuration under the write
/// lock, and a runtime baseline does the same for the settings of each
/// runtime section it names ([`apply_runtime_edits`]): either way a setting
/// the page did not change stays as the gateway holds it, whoever changed
/// it since the page read it.
pub async fn save_settings(
    state: &AppState,
    request: SaveSettingsRequest,
) -> Result<SettingsResponse, ApiError> {
    let names = keep_change::named_on_a_page(&request);
    change_document(
        state,
        ConfigChangeCaller::OPERATOR_HTTP,
        SaveKind::Edit {
            names: &names,
            adopting: &[],
        },
        |document, _, prior| {
            let mut request = request;
            if let Some(baseline) = request.runtime_baseline.take() {
                request.runtime = apply_runtime_edits(
                    &state.active_config().runtime,
                    &baseline,
                    &request.runtime,
                    request.renamed_bundles.as_ref(),
                )?;
            }
            if let Some(baseline) = request.model_baseline.take() {
                // The default is the page's to change only where the page
                // changed it; the provider follows a default the owner
                // picked, and is otherwise as the owner set it.
                let picked = request.default_model != baseline.default_model
                    || request.default_model_automatic != baseline.default_model_automatic;
                if !picked && request.default_provider == baseline.default_provider {
                    request.default_model.clone_from(&document.default_model);
                    request.default_model_automatic = document.default_model_automatic;
                    request
                        .default_provider
                        .clone_from(&document.default_provider);
                }
                // So is the Light work model.
                if request.light_model.is_none() || request.light_model == baseline.light_model {
                    request.light_model.clone_from(&document.light_model);
                }
                // The key and its destination are a single choice. Check the
                // page's reading under the write lock, before the field merge
                // can pair a pasted or selected key with another address.
                for (id, edited) in &request.providers {
                    let (Some(before), Some(live)) =
                        (baseline.providers.get(id), document.providers.get(id))
                    else {
                        continue;
                    };
                    let destination_changed = |row: &SaveProviderSettings| {
                        row.base_url != before.base_url || row.adapter != before.adapter
                            || json!(row.protocol) != json!(before.protocol)
                    };
                    let supplies_key = |row| supplies_provider_key(
                        row, before.api_key_secret_ref.as_deref(), before.api_key_env.as_deref(),
                    );
                    let key_replaced = live.api_key_secret_ref.is_some()
                        && prior.providers[id].key_updated_at.as_ref() != baseline.key_updates.get(id);
                    if (supplies_key(edited) && destination_changed(live))
                        || (destination_changed(edited) && (supplies_key(live) || key_replaced))
                    {
                        return Err(ApiError::conflict(format!(
                            "The address or key for provider '{id}' changed elsewhere. Check both before saving."
                        )));
                    }
                }
                request.providers = apply_catalogue_edits(
                    "Provider",
                    baseline.providers,
                    request.providers,
                    &document.providers,
                )?;
                request.models = apply_catalogue_edits(
                    "Model",
                    baseline.models,
                    request.models,
                    &document.models,
                )?;
                request.generation_presets = apply_catalogue_edits(
                    "Generation preset",
                    baseline.generation_presets,
                    request.generation_presets,
                    &document.generation_presets,
                )?;
                if picked
                    && !request.default_model_automatic
                    && let Some(model) = request.models.get(&request.default_model)
                {
                    request.default_provider.clone_from(&model.provider_id);
                }
            }
            *document = request;
            Ok(SettingsEdit {
                action: "save_settings",
                summary: "saved settings".into(),
            })
        },
    )
    .await
}

/// Change the settings `change` names and keep the rest as they stand: the
/// sibling of [`save_settings`] for a caller that knows what it changes and
/// not the whole document, as an agent does
/// ([`swage_protocol::client::settings::SettingsChangeRequest`]).
///
/// The change is laid over the document read under the configuration write
/// lock. A runtime section it names is first filled with the section's
/// running values, so naming one setting of a section keeps the others.
/// The result is then checked, saved, applied and recorded as a save of the
/// whole is, attributed to `caller`. A change that names something it could
/// not have changed is refused ([`refuse_what_a_change_cannot_carry`]), so
/// one that succeeds took whole. Choosing the default model moves the
/// default provider with it, as choosing it on the Settings page does.
pub async fn apply_settings_change(
    state: &AppState,
    caller: ConfigChangeCaller<'_>,
    made_by: ChangeMadeBy,
    change: serde_json::Map<String, Value>,
) -> Result<SettingsResponse, ApiError> {
    apply_settings_change_expecting(state, caller, made_by, change, None).await
}

/// [`apply_settings_change`] for a change that holds only for the settings
/// as its caller read them: `expecting` names what the caller read of each
/// setting the change was made for, and where the gateway holds any of them
/// otherwise once the change is applied under the configuration lock,
/// nothing is changed and the refusal names the setting. So a yes to an
/// address, sent as a change naming that address, takes the address the
/// person was shown and never puts it back over a later one.
pub async fn apply_settings_change_expecting(
    state: &AppState,
    caller: ConfigChangeCaller<'_>,
    made_by: ChangeMadeBy,
    change: serde_json::Map<String, Value>,
    expecting: Option<serde_json::Map<String, Value>>,
) -> Result<SettingsResponse, ApiError> {
    if change.is_empty() {
        return Err(ApiError::validation(
            "The change names no setting. Name each setting to change under its section, as \
             get_settings shows it."
                .to_owned(),
        ));
    }
    // What the person names is theirs, even one an agent set first.
    let (names, adopting) = match made_by {
        ChangeMadeBy::Agent => {
            refuse_private_endpoints_an_agent_names(state, &change).await?;
            (BTreeSet::new(), Vec::new())
        }
        ChangeMadeBy::Person => (
            keep_change::named_in(&change),
            endpoints_named(&change)
                .into_iter()
                .map(|(setting, _)| setting)
                .collect(),
        ),
    };
    let kind = SaveKind::Edit {
        names: &names,
        adopting: &adopting,
    };
    change_document(state, caller, kind, |document, listings, _| {
        lay_change_over(
            state,
            document,
            listings,
            made_by,
            &change,
            expecting.as_ref(),
        )
    })
    .await
}

/// Put settings back that an agent changed, by saving `change` under
/// `writer`, the settings writer lock its caller holds. Each address setting
/// in `agents_addresses` goes back to one an agent had chosen before, and
/// stays theirs.
pub(crate) async fn put_settings_back(
    state: &AppState,
    writer: keep_change::Writer,
    change: serde_json::Map<String, Value>,
    agents_addresses: &[String],
) -> Result<(), ApiError> {
    let keys = crate::provider_keys::ProviderKeys::new(&state.secret_manager);
    Box::pin(change_catalogue_locked(
        writer,
        state,
        &keys,
        ConfigChangeCaller::NOT_KEPT,
        SettingsEntity::Document,
        SaveKind::PuttingBack { agents_addresses },
        |document, listings, _| {
            lay_change_over(
                state,
                document,
                listings,
                ChangeMadeBy::Person,
                &change,
                None,
            )
        },
        || {},
    ))
    .await
    .map(drop)
}

/// Lay `change` over the document a save starts from, unless the document
/// holds a setting `expecting` names otherwise than it says.
fn lay_change_over(
    state: &AppState,
    document: &mut SaveSettingsRequest,
    listings: &mut swage_config::ModelListings,
    made_by: ChangeMadeBy,
    change: &serde_json::Map<String, Value>,
    expecting: Option<&serde_json::Map<String, Value>>,
) -> Result<SettingsEdit, ApiError> {
    let named: Vec<String> = change.keys().cloned().collect();
    let mut base = serde_json::to_value(&*document)
        .map_err(|error| ApiError::validation(error.to_string()))?;
    let config = state.active_config();
    let running = serde_json::to_value(&config.runtime)
        .map_err(|error| ApiError::validation(error.to_string()))?;
    refuse_what_a_change_cannot_carry(&config, &base, &running, change)?;
    let general = swage_protocol::client::runtime_settings::general_save_fields();
    for section in named
        .iter()
        .chain(expecting.iter().flat_map(|read| read.keys()))
    {
        if let Some(fields) = general.get(section) {
            let values: serde_json::Map<String, Value> = fields
                .iter()
                .filter_map(|field| {
                    running[section.as_str()]
                        .get(field)
                        .map(|value| (field.clone(), value.clone()))
                })
                .collect();
            base[section.as_str()] = Value::Object(values);
        }
    }
    if let Some(read) = expecting
        && let Some(setting) = held_otherwise(&base, read)
    {
        return Err(ApiError::conflict(format!(
            "Nothing was changed. `{}` has been changed since it was read, and this change \
             was made for what it held then. Read the settings again to see what it holds \
             now.",
            setting.join(".")
        )));
    }
    let mut changed = base.clone();
    swage_protocol::client::settings_change::lay_over(&mut changed, change.clone());
    if made_by == ChangeMadeBy::Agent {
        refuse_what_an_agent_may_not_reach(&base, &changed, change)?;
    }
    *document = serde_json::from_value(changed).map_err(|error| {
        ApiError::validation(format!(
            "The change does not fit the Settings document: {error}."
        ))
    })?;
    clear_what_a_save_would_keep(document, change)?;
    let taken_over =
        made_by == ChangeMadeBy::Agent && document.default_model != config.models.default;
    settle_the_named_default(document, listings, change, taken_over)?;
    Ok(SettingsEdit {
        action: "change_settings",
        summary: format!("changed {}", named.join(", ")),
    })
}

/// The path of the first setting `document` holds otherwise than `read`
/// says, part by part; none where it holds each as read. `read` names only
/// the settings its caller relies on, in the shape of the document, and a
/// setting read as `null` is one the document does not hold.
fn held_otherwise(document: &Value, read: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
    read.iter().find_map(|(name, expected)| {
        let held = document.get(name).unwrap_or(&Value::Null);
        match expected {
            Value::Object(fields) => held_otherwise(held, fields).map(|mut path| {
                path.insert(0, name.clone());
                path
            }),
            _ => (held != expected).then(|| vec![name.clone()]),
        }
    })
}

/// What a model entry of the Settings document tells of the provider's
/// listing. The gateway writes these, and a save ignores them.
const LISTING_REPORTS: [&str; 3] = ["listed", "missing_from_listing", "from_listing"];

/// What a model entry tells of what Swage found by asking the model, and of
/// the answers in force for it. A save ignores these too.
const FOUND_REPORTS: [&str; 3] = ["checked", "answers", "found"];

/// Refuse a change that names something laying it over the document would
/// not change: a name the document has no place for, such as a misspelt
/// setting or one the reading only reports; what a model's listing says of
/// it; and `null` for what is not there to remove.
fn refuse_what_a_change_cannot_carry(
    config: &swage_config::ResolvedConfig,
    document: &Value,
    running: &Value,
    change: &serde_json::Map<String, Value>,
) -> Result<(), ApiError> {
    let refuse = |message: String| Err(ApiError::validation(message));
    if let Some(path) = swage_protocol::client::settings_change::name_without_a_setting(change) {
        let named = path.join(".");
        let saved_by_security = path[0] == "sandbox"
            || path
                .iter()
                .try_fold(running, |level, part| level.get(part.as_str()))
                .is_some();
        return refuse(if saved_by_security {
            format!(
                "`{named}` is one of the security settings, which are read and changed as \
                 those and not with these settings."
            )
        } else {
            format!(
                "`{named}` is not a setting a change can name. Name each setting under its \
                 section, as get_settings shows it; what that reading only reports, such as \
                 `has_credential`, cannot be set."
            )
        });
    }
    for field in ["model_baseline", "runtime_baseline", "renamed_bundles"] {
        if change.contains_key(field) {
            return refuse(format!(
                "`{field}` belongs to a save of the whole document. A change names only what \
                 it changes."
            ));
        }
    }
    for (section, value) in change {
        if value.is_null() && running.get(section).is_some() {
            return refuse(format!(
                "`{section}` is a whole section, which `null` cannot remove. Name the settings \
                 in it to change."
            ));
        }
    }
    for (map, entry) in [
        ("providers", "provider"),
        ("models", "model"),
        ("generation_presets", "generation preset"),
    ] {
        for (id, value) in change
            .get(map)
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
        {
            let held = document[map].get(id);
            if value.is_null() && held.is_none() {
                return refuse(format!("There is no {entry} '{id}' in `{map}` to remove."));
            }
            if map != "models" {
                continue;
            }
            if value.is_null()
                && config
                    .models
                    .every_row()
                    .any(|(key, row)| key == id && row.from_listing)
            {
                return refuse(format!(
                    "Model '{id}' is offered by its provider's listing and has nothing of its \
                     own to remove. Set its `offered` to false to stop offering it."
                ));
            }
            // What the entry already holds may be named again, as a row
            // copied from a reading names it.
            let names_anew = |field: &&str| {
                value.get(*field).is_some_and(|given| {
                    held.and_then(|held| held.get(*field))
                        .map_or_else(|| !says_nothing(given), |held| held != given)
                })
            };
            if let Some(field) = FOUND_REPORTS.into_iter().find(names_anew) {
                return refuse(format!(
                    "`models.{id}.{field}` is what Swage works out about the model and cannot \
                     be set. What the model can do is set in its `capabilities`."
                ));
            }
            if let Some(field) = LISTING_REPORTS.into_iter().find(names_anew) {
                return refuse(format!(
                    "`models.{id}.{field}` is read from the provider's model listing and cannot \
                     be set. What the model can do is set in its `capabilities`, and whether it \
                     is offered by `offered`."
                ));
            }
        }
    }
    Ok(())
}

/// Whether `value` is what a field left out reads as.
fn says_nothing(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => true,
        Value::Object(fields) => fields.is_empty(),
        Value::Array(entries) => entries.is_empty(),
        _ => false,
    }
}

/// Clear each setting `change` gives `null` that a save takes the absence
/// of as leaving it be: the Light work model, and what a provider says of
/// plaintext credentials and of its program's own setup, which return to
/// their defaults.
fn clear_what_a_save_would_keep(
    document: &mut SaveSettingsRequest,
    change: &serde_json::Map<String, Value>,
) -> Result<(), ApiError> {
    if change.get("light_model").is_some_and(Value::is_null) {
        document.light_model = Some(String::new());
    }
    for (id, provider) in change
        .get("providers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let Some(saved) = document.providers.get_mut(id) else {
            continue;
        };
        let clears = |field: &str| provider.get(field).is_some_and(Value::is_null);
        if clears("plaintext_credentials") {
            saved.plaintext_credentials = Some(try_wire_from_config(
                swage_config::PlaintextCredentialPolicy::default(),
            )?);
        }
        if clears("program_setup") {
            saved.program_setup = Some(false);
        }
    }
    Ok(())
}

/// Finish the choice of a default model that `change` names, as the
/// Settings page does when the person picks one: it is a choice, though it
/// names the model Swage had chosen, and the default provider is the one
/// serving it. A change that says outright that the choice is Swage's leaves
/// it Swage's, so a default an agent took over can be handed back; an agent
/// that names another default than the one in force has chosen it, whatever it
/// says (`taken_over`).
fn settle_the_named_default(
    document: &mut SaveSettingsRequest,
    listings: &mut swage_config::ModelListings,
    change: &serde_json::Map<String, Value>,
    taken_over: bool,
) -> Result<(), ApiError> {
    let Some(named) = change
        .get("default_model")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    else {
        return Ok(());
    };
    if taken_over || !change.contains_key("default_model_automatic") {
        document.default_model_automatic = false;
    }
    if document.default_model_automatic {
        listings.settled_default = Some(named.to_owned());
        return Ok(());
    }
    // A name no row has is refused where the save is validated.
    let Some(serving) = document.models.get(named).or_else(|| {
        document
            .models
            .values()
            .find(|model| model.aliases.iter().any(|alias| alias == named))
    }) else {
        return Ok(());
    };
    if let Some(provider) = change.get("default_provider").and_then(Value::as_str)
        && provider != serving.provider_id
    {
        return Err(ApiError::validation(format!(
            "`default_model` '{named}' is served by provider '{}', and `default_provider` names \
             '{provider}'. Name `default_model` alone: the default provider follows it.",
            serving.provider_id
        )));
    }
    document.default_provider.clone_from(&serving.provider_id);
    Ok(())
}

/// Who asked for a settings change, which bounds the credentials it may
/// reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeMadeBy {
    /// The person at a client, who may name anything the install holds.
    Person,
    /// An agent through its granted tool.
    Agent,
}

/// A provider's fields that name a credential or a program the install
/// already holds, rather than carry one the caller gives.
const HELD_CREDENTIAL_FIELDS: [&str; 4] =
    ["api_key_env", "api_key_secret_ref", "command", "state_dir"];

/// Those of them that say which program runs a provider's turns and where that
/// keeps its sign-in. Without one the provider's agents would run on another
/// program, or signed in as another, so clearing it is choosing too.
const PROGRAM_FIELDS: [&str; 2] = ["command", "state_dir"];

/// A provider's fields that say where and how its requests, and its key,
/// are sent: its endpoint, and whether a key may travel unencrypted.
const KEY_TRANSPORT_FIELDS: [&str; 4] =
    ["base_url", "protocol", "adapter", "plaintext_credentials"];

/// Refuse an agent's change that would reach beyond what the agent holds:
/// a setting that lets the gateway act on its own host past what holds a
/// turn back, such as a program it runs outside any sandbox or a host its
/// browser may reach past the private-address checks
/// ([`swage_protocol::client::runtime_settings::host_reach_fields`]), or a
/// credential the agent was never given sent wherever it chooses.
///
/// `changed` is `document` with `change` laid over it. A setting of the
/// first kind is judged by whether the two hold different values for it, so
/// clearing what the person chose is refused as setting it is, whether the
/// change names the setting or a section holding it.
fn refuse_what_an_agent_may_not_reach(
    document: &Value,
    changed: &Value,
    change: &serde_json::Map<String, Value>,
) -> Result<(), ApiError> {
    for path in swage_protocol::client::runtime_settings::host_reach_fields() {
        let held_in = |document: &Value| {
            path.iter()
                .try_fold(document, |level, part| level.get(part.as_str()))
                .filter(|value| !says_nothing(value))
                .cloned()
        };
        if held_in(document) != held_in(changed) {
            let setting = path.join(".");
            return Err(ApiError::validation(
                if setting == "tools.browser.allow_hosts" {
                    // A security check, so the grant that changes it is the one
                    // that changes the others.
                    format!(
                        "Nothing was saved, because this change would alter `{setting}`, the sites \
                         the browser opens without asking. That list is changed with the \
                         `security_settings` tool, as `browser_hosts`. If you do not have that \
                         tool, tell the person which site they want added or removed: they can do \
                         it in Settings, under Security, or give you the tool."
                    )
                } else {
                    format!(
                        "An agent cannot change `{setting}`: it lets the gateway act on its own host \
                     past what holds a turn back. The person sets it in the gateway's \
                     `config.toml`."
                    )
                },
            ));
        }
    }
    refuse_credentials_an_agent_does_not_hold(document, change)
}

/// Refuse an agent's change that would send a credential the agent was
/// never given to wherever the agent chooses: naming an environment
/// variable, a stored secret or a program as a provider's key, or changing
/// where or how a provider that holds a key sends it: its endpoint, or
/// whether the key may travel unencrypted. A key the agent gives
/// itself, as `api_key`, reaches nothing it did not already have. What the
/// person chose for the program ([`PROGRAM_FIELDS`]) is not the agent's to
/// clear either.
fn refuse_credentials_an_agent_does_not_hold(
    document: &Value,
    change: &serde_json::Map<String, Value>,
) -> Result<(), ApiError> {
    let Some(providers) = change.get("providers").and_then(Value::as_object) else {
        return Ok(());
    };
    for (id, entry) in providers {
        // `null` removes the provider, which reaches nothing.
        let Some(entry) = entry.as_object() else {
            continue;
        };
        let held = &document["providers"][id.as_str()];
        let given = |field: &str| entry.get(field).is_some_and(|value| !value.is_null());
        // The page has a field for the command of the one program a person may
        // start through another of their own.
        let on_the_page = |field: &str| {
            let protocol = entry.get("protocol").unwrap_or(&held["protocol"]);
            field == "command" && *protocol == "claude-subscription"
        };
        if let Some(field) = PROGRAM_FIELDS
            .into_iter()
            .find(|field| !held[*field].is_null() && entry.get(*field).is_some_and(Value::is_null))
        {
            let place = if on_the_page(field) {
                "on the Providers page"
            } else {
                "in the gateway's `config.toml`"
            };
            return Err(ApiError::validation(format!(
                "An agent cannot clear `{field}` on provider '{id}': the person chose with it what \
                 the provider's turns run on. Ask the person to clear it {place}."
            )));
        }
        if let Some(field) = HELD_CREDENTIAL_FIELDS
            .into_iter()
            .find(|field| given(field))
        {
            let the_person = if field == "api_key_secret_ref" {
                "ask the person to choose the stored secret on the Providers page"
            } else if on_the_page(field) {
                "ask the person to set it on the Providers page"
            } else {
                "ask the person to set it in the gateway's `config.toml`"
            };
            return Err(ApiError::validation(format!(
                "An agent cannot set `{field}` on provider '{id}': it names a credential or a \
                 program this install already holds. Give the provider's key itself as \
                 `api_key`, or {the_person}."
            )));
        }
        let holds_a_credential = HELD_CREDENTIAL_FIELDS
            .into_iter()
            .chain(["api_key"])
            .any(|field| !held[field].is_null());
        if !holds_a_credential {
            continue;
        }
        if let Some(field) = KEY_TRANSPORT_FIELDS.into_iter().find(|field| {
            entry
                .get(*field)
                .is_some_and(|value| *value != held[*field])
        }) {
            return Err(ApiError::validation(format!(
                "Provider '{id}' holds a key, and changing its `{field}` would change where or \
                 how that key is sent. Ask the person to change it on the Providers page, or add a \
                 provider of your own with the key it needs as `api_key`."
            )));
        }
    }
    Ok(())
}

/// The endpoints a settings document names: each provider's `base_url` and
/// each setting marked `x-settings-address`
/// ([`swage_protocol::client::runtime_settings::address_fields`]), each with
/// its dotted path.
fn endpoints_named(document: &serde_json::Map<String, Value>) -> Vec<(String, &str)> {
    let providers = document
        .get("providers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(id, entry)| {
            let url = entry.get("base_url")?.as_str()?;
            Some((format!("providers.{id}.base_url"), url))
        });
    let addresses = swage_protocol::client::runtime_settings::address_fields()
        .iter()
        .filter_map(|path| {
            let (field, sections) = path.split_last()?;
            let section = sections
                .iter()
                .try_fold(document, |level, section| level.get(section)?.as_object())?;
            Some((path.join("."), section.get(field)?.as_str()?))
        });
    providers.chain(addresses).collect()
}

/// Refuse an agent's change that points a service the gateway calls, a
/// provider or the search backend, at a private, loopback, link-local or
/// metadata address or one this machine holds, as `url_fetch` and the
/// browser refuse to reach one.
/// An origin the person has already given one of those services is theirs
/// to have chosen and stays open to the agent, so it can add a model
/// provider beside a local one the person runs, and so does one at which an
/// agent has moved the person's own service.
///
/// This tells the agent at once. What holds every later call to the
/// address, wherever it resolves or redirects then, is the record the save
/// keeps of it ([`agent_set_endpoints_after`],
/// [`swage_provider::endpoint_reach`]).
async fn refuse_private_endpoints_an_agent_names(
    state: &AppState,
    change: &serde_json::Map<String, Value>,
) -> Result<(), ApiError> {
    let named = endpoints_named(change);
    if named.is_empty() {
        return Ok(());
    }
    let config = state.active_config();
    for (path, url) in named {
        let parsed = reqwest::Url::parse(url)
            .map_err(|error| ApiError::validation(format!("`{path}` is not a URL: {error}.")))?;
        if config.owner_calls_origin_of(url) {
            continue;
        }
        if let Err(error) =
            crate::tool::url_fetch::ensure_url_target_is_safe(&parsed, "settings").await
        {
            let reason = match error {
                swage_core::ToolError::ExecutionFailed { message, .. }
                | swage_core::ToolError::InvalidParameters { message, .. } => message,
                other => other.to_string(),
            };
            return Err(ApiError::validation(format!(
                "An agent cannot point `{path}` at {}: {reason}. An agent may point a service \
                 only at a public address, or at one the person has already given a service. \
                 Ask the person to set it on the Settings page.",
                parsed.origin().ascii_serialization()
            )));
        }
    }
    Ok(())
}

/// The runtime sections `draft` names, each as a save is to take it: the
/// section as it runs, with the settings `draft` holds otherwise than
/// `baseline` laid over it. `baseline` is the section as the caller read it
/// before editing, so a setting changed since by someone else, and not by
/// the caller, stays as it runs. A section `baseline` does not hold is
/// taken as `draft` gives it.
///
/// The caller's edits are laid over as a change naming them is
/// ([`apply_settings_change`]): a table within a section is merged setting
/// by setting, an entry `draft` no longer holds is removed, and a list carries
/// the choices added and removed.
fn apply_runtime_edits(
    running: &swage_protocol::client::runtime_settings::RuntimeSettings,
    baseline: &swage_protocol::client::runtime_settings::RuntimeSettingsUpdate,
    draft: &swage_protocol::client::runtime_settings::RuntimeSettingsUpdate,
    said: Option<&std::collections::BTreeMap<String, String>>,
) -> Result<swage_protocol::client::runtime_settings::RuntimeSettingsUpdate, ApiError> {
    fn value(of: &impl Serialize) -> Result<Value, ApiError> {
        serde_json::to_value(of).map_err(|error| ApiError::validation(error.to_string()))
    }
    if let (Some(read), Some(edit)) = (&baseline.tools, &draft.tools) {
        tool_rules::check_bundle_edits(
            &read.permissions.bundles,
            &edit.permissions.bundles,
            &running.tools.permissions.bundles,
            said,
        )?;
    }
    let (running, baseline) = (value(running)?, value(baseline)?);
    let Value::Object(draft) = value(draft)? else {
        return Err(ApiError::validation(
            "runtime settings must serialise as an object".to_owned(),
        ));
    };
    let general = swage_protocol::client::runtime_settings::general_save_fields();
    let mut document = serde_json::Map::new();
    let mut edits = serde_json::Map::new();
    for (section, edited) in draft {
        if edited.is_null() {
            continue;
        }
        let read = &baseline[section.as_str()];
        if read.is_null() {
            document.insert(section, edited);
            continue;
        }
        // The section as a save takes it: the settings Security saves are
        // no part of it.
        let held: serde_json::Map<String, Value> = general
            .get(&section)
            .into_iter()
            .flatten()
            .filter_map(|field| {
                running[section.as_str()]
                    .get(field)
                    .map(|value| (field.clone(), value.clone()))
            })
            .collect();
        document.insert(section.clone(), Value::Object(held));
        if let Some(edit) = edits_between(read, &edited, &document[&section]) {
            edits.insert(section, edit);
        }
    }
    let mut document = Value::Object(document);
    swage_protocol::client::settings_change::lay_over(&mut document, edits);
    serde_json::from_value(document).map_err(|error| {
        ApiError::validation(format!(
            "The edited settings do not fit the Settings document: {error}."
        ))
    })
}

/// The merge patch that turns `read` into `edited`, or none where the two
/// are alike: each field of an object that differs, a `null` for one
/// `edited` no longer holds, and list edits applied to the running list.
fn edits_between(read: &Value, edited: &Value, running: &Value) -> Option<Value> {
    field_edits(&[], read, edited, running)
}

fn field_edits(path: &[&str], read: &Value, edited: &Value, running: &Value) -> Option<Value> {
    use swage_protocol::client::settings_change::{edited_choices, edits_members};
    if read == edited {
        return None;
    }
    // Only a top-level bundles table contains tool lists. Other maps
    // can have arbitrary keys, including a target agent called bundles.
    let members = match path {
        [name] => edits_members(name),
        ["bundles", _] | ["browser", "allow_hosts"] => true,
        _ => false,
    };
    if members && let (Value::Array(items), Value::Array(held)) = (edited, running) {
        let original = read.as_array().map(Vec::as_slice).unwrap_or_default();
        return Some(Value::Array(edited_choices(original, items, held)));
    }
    let (Value::Object(read), Value::Object(edited)) = (read, edited) else {
        return Some(edited.clone());
    };
    let mut patch = serde_json::Map::new();
    for (key, value) in edited {
        if let Some(edit) = field_edits(
            &[path, &[key.as_str()]].concat(),
            read.get(key).unwrap_or(&Value::Null),
            value,
            &running[key],
        ) {
            patch.insert(key.clone(), edit);
        }
    }
    for key in read.keys() {
        if !edited.contains_key(key) {
            patch.insert(key.clone(), Value::Null);
        }
    }
    Some(Value::Object(patch))
}

// Each capability has its own control on the page. A preset's metadata,
// by contrast, is one field even when its value happens to be an object.
fn merge_row_fields(
    fields: &mut serde_json::Map<String, Value>,
    before: &serde_json::Map<String, Value>,
    after: &serde_json::Map<String, Value>,
) {
    for key in before
        .keys()
        .chain(after.keys().filter(|key| !before.contains_key(*key)))
    {
        if before.get(key) == after.get(key) {
            continue;
        }
        if key == "capabilities" {
            let mut current = fields
                .remove(key)
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let empty = serde_json::Map::new();
            merge_row_fields(
                &mut current,
                before.get(key).and_then(Value::as_object).unwrap_or(&empty),
                after.get(key).and_then(Value::as_object).unwrap_or(&empty),
            );
            if !current.is_empty() {
                fields.insert(key.clone(), Value::Object(current));
            }
        } else if let Some(value) = after.get(key) {
            fields.insert(key.clone(), value.clone());
        } else {
            fields.remove(key);
        }
    }
}

fn apply_catalogue_edits<Row: Clone + Serialize + DeserializeOwned>(
    entity: &str,
    baseline: HashMap<String, Row>,
    draft: HashMap<String, Row>,
    live: &HashMap<String, Row>,
) -> Result<HashMap<String, Row>, ApiError> {
    let mut merged = live.clone();
    for (id, original) in &baseline {
        if !draft.contains_key(id) {
            merged.remove(id);
            continue;
        }
        let (before, after) = (json!(original), json!(&draft[id]));
        if before == after {
            continue;
        }
        let Some(current) = merged.get_mut(id) else {
            return Err(ApiError::conflict(format!(
                "{entity} '{id}' was removed while Settings was open. Check your draft against the current catalogue."
            )));
        };
        let (Value::Object(before), Value::Object(after), Value::Object(mut fields)) =
            (before, after, json!(current))
        else {
            return Err(ApiError::validation(format!(
                "{entity} settings must serialise as an object"
            )));
        };
        merge_row_fields(&mut fields, &before, &after);
        *current = serde_json::from_value(Value::Object(fields))
            .map_err(|error| ApiError::validation(error.to_string()))?;
    }
    for (id, row) in draft {
        if !baseline.contains_key(&id) {
            if merged.contains_key(&id) {
                return Err(ApiError::conflict(format!(
                    "{entity} '{id}' was added while Settings was open. Check your draft against the current catalogue."
                )));
            }
            merged.insert(id, row);
        }
    }
    Ok(merged)
}

/// Change the install's settings: the one entry point for every surface
/// that does, the Settings page and a granted tool alike.
///
/// `edit` receives the document as it stands, read under the configuration
/// write lock, and changes what it addresses; a surface that addresses one
/// setting therefore never carries the rest of the document, and cannot
/// overwrite a change made since it last read. The edited document is then
/// validated, written and applied exactly as a save of the whole is: the
/// configuration first, then each pasted credential, a credential that
/// cannot be stored leaving the configuration saved and being named in the
/// error. A change to `entity` is recorded once, attributed to `caller`,
/// with the entity's state before and after; an edit that leaves the entity
/// as it was records nothing.
pub async fn change_settings(
    state: &AppState,
    caller: ConfigChangeCaller<'_>,
    entity: SettingsEntity<'_>,
    edit: impl FnOnce(&mut SaveSettingsRequest) -> Result<SettingsEdit, ApiError>,
) -> Result<SettingsResponse, ApiError> {
    // Boxed: the save holds the whole configuration across its writes, too
    // large to sit inline in every caller's future.
    Box::pin(change_catalogue(state, caller, entity, |document, _| {
        edit(document)
    }))
    .await
}

/// [`change_settings`] for an edit that may also change what the
/// providers' listings offer: `edit` receives the saved listings with the
/// document, and both are written, applied and recorded together.
pub(crate) async fn change_catalogue(
    state: &AppState,
    caller: ConfigChangeCaller<'_>,
    entity: SettingsEntity<'_>,
    edit: impl FnOnce(
        &mut SaveSettingsRequest,
        &mut swage_config::ModelListings,
    ) -> Result<SettingsEdit, ApiError>,
) -> Result<SettingsResponse, ApiError> {
    let keys = crate::provider_keys::ProviderKeys::new(&state.secret_manager);
    // Boxed: the change is a large future, and every settings surface
    // awaits it.
    Box::pin(change_catalogue_with_keys(
        state, &keys, caller, entity, edit,
    ))
    .await
}

/// [`change_catalogue`] within an operation that has already read provider
/// keys, such as a listing read, so applying the change reads none of them
/// again. A credential the change writes, or that the keys read and has
/// changed since, is read afresh.
pub(crate) async fn change_catalogue_with_keys(
    state: &AppState,
    keys: &crate::provider_keys::ProviderKeys,
    caller: ConfigChangeCaller<'_>,
    entity: SettingsEntity<'_>,
    edit: impl FnOnce(
        &mut SaveSettingsRequest,
        &mut swage_config::ModelListings,
    ) -> Result<SettingsEdit, ApiError>,
) -> Result<SettingsResponse, ApiError> {
    Box::pin(change_catalogue_on_publish(
        state,
        keys,
        caller,
        entity,
        SaveKind::Edit {
            names: &BTreeSet::new(),
            adopting: &[],
        },
        |document, listings, _| edit(document, listings),
        || {},
    ))
    .await
}

/// [`change_catalogue_on_publish`] for an edit of the whole document.
async fn change_document(
    state: &AppState,
    caller: ConfigChangeCaller<'_>,
    kind: SaveKind<'_>,
    edit: impl FnOnce(
        &mut SaveSettingsRequest,
        &mut swage_config::ModelListings,
        &SettingsResponse,
    ) -> Result<SettingsEdit, ApiError>,
) -> Result<SettingsResponse, ApiError> {
    let keys = crate::provider_keys::ProviderKeys::new(&state.secret_manager);
    Box::pin(change_catalogue_on_publish(
        state,
        &keys,
        caller,
        SettingsEntity::Document,
        kind,
        edit,
        || {},
    ))
    .await
}

/// The save every settings change goes through. Beside the document it
/// keeps the record of the service addresses agents set: an address a
/// change from an agent sets is recorded as the agent's, one the person
/// sets or names is theirs ([`SaveKind::Edit`]), and an entry the saved
/// configuration no longer bears out is dropped. What an agent changes of
/// what answers the person is noted before it is saved and asked about after
/// ([`keep_change::Save`]).
pub(super) async fn change_catalogue_on_publish(
    state: &AppState,
    keys: &crate::provider_keys::ProviderKeys,
    caller: ConfigChangeCaller<'_>,
    entity: SettingsEntity<'_>,
    kind: SaveKind<'_>,
    edit: impl FnOnce(
        &mut SaveSettingsRequest,
        &mut swage_config::ModelListings,
        &SettingsResponse,
    ) -> Result<SettingsEdit, ApiError>,
    published: impl FnOnce() + Send + 'static,
) -> Result<SettingsResponse, ApiError> {
    // Serialise with every other writer of the configuration: settings
    // saves, security saves and permanent approvals. Owned, so the task
    // that installs the change holds it however this caller ends.
    let config_update = keep_change::writer(state).await;
    Box::pin(change_catalogue_locked(
        config_update,
        state,
        keys,
        caller,
        entity,
        kind,
        edit,
        published,
    ))
    .await
}

/// Continue a catalogue change under the lock that protected its reads.
/// A model check has to compare the key it sent with the current one
/// without another save slipping between the comparison and publication.
async fn change_catalogue_locked(
    config_update: keep_change::Writer,
    state: &AppState,
    keys: &crate::provider_keys::ProviderKeys,
    caller: ConfigChangeCaller<'_>,
    entity: SettingsEntity<'_>,
    kind: SaveKind<'_>,
    edit: impl FnOnce(
        &mut SaveSettingsRequest,
        &mut swage_config::ModelListings,
        &SettingsResponse,
    ) -> Result<SettingsEdit, ApiError>,
    published: impl FnOnce() + Send + 'static,
) -> Result<SettingsResponse, ApiError> {
    let prior_settings = load_settings(state).await?;
    let mut request = saved_document(&prior_settings);
    let previous_config = state.active_config();
    let mut save = keep_change::Save::of_settings(state, &previous_config, &caller, kind).await?;
    let mut listings = previous_config.models.listings.clone();
    let SettingsEdit { action, summary } = edit(&mut request, &mut listings, &prior_settings)?;
    // An agent that goes back to the default its unsettled change replaced
    // is undoing that, whoever had chosen it. Any other is the agent's.
    if (&request.default_model, request.default_model_automatic)
        != (
            &prior_settings.default_model,
            prior_settings.default_model_automatic,
        )
        && let Some(before) = save.default_before()
    {
        if request.default_model != before.model {
            // One that names no model leaves the choice to Swage.
            request.default_model_automatic &= request.default_model.is_empty();
        } else if before.automatic {
            request.default_model_automatic = true;
            listings.settled_default = Some(before.model);
            request.default_provider = before.provider;
        } else {
            request.default_model_automatic = false;
        }
    }
    let automatic = request.default_model_automatic
        && (request.default_model.is_empty()
            || request.default_model == prior_settings.default_model
            || listings.settled_default.as_ref() == Some(&request.default_model));
    if automatic && !request.providers.contains_key(&request.default_provider) {
        request.default_provider.clear();
    }
    validate_settings_request(&request, automatic)?;
    if let Some(context) = &request.runtime.context {
        validate_context_assembly(state, &context.assembly).await?;
    }
    let SaveSettingsRequest {
        model_baseline: _,
        runtime_baseline: _,
        renamed_bundles,
        default_provider,
        providers: requested_providers,
        default_model,
        default_model_automatic: _,
        light_model,
        models: mut requested_models,
        generation_presets,
        runtime,
    } = request;

    // A save that does not speak of the Light work model leaves it be.
    let light_model = light_model.unwrap_or_else(|| previous_config.models.light.clone());
    let mut providers = HashMap::new();
    for (provider_id, provider) in &requested_providers {
        providers.insert(
            provider_id.clone(),
            swage_config::ProviderEndpointConfig {
                adapter: provider.adapter.clone(),
                display_name: provider.display_name.clone(),
                worker_staleness_threshold_ms: provider.worker_staleness_threshold_ms,
                protocol: config_from_wire(provider.protocol.clone())?,
                api: provider.api,
                api_key_secret_ref: provider.api_key_secret_ref.clone(),
                api_key_env: provider.api_key_env.clone(),
                base_url: provider.base_url.clone(),
                command: provider.command.clone(),
                state_dir: provider.state_dir.clone(),
                program_setup: provider.program_setup.unwrap_or_else(|| {
                    // A save that does not speak of it leaves it be.
                    previous_config
                        .providers
                        .entries
                        .get(provider_id)
                        .is_some_and(|entry| entry.program_setup)
                }),
                // A save that does not speak of the policy leaves it as it
                // stands; a new provider starts at the default.
                plaintext_credentials: match provider.plaintext_credentials {
                    Some(policy) => config_from_wire(policy)?,
                    None => previous_config
                        .providers
                        .entries
                        .get(provider_id)
                        .map(|entry| entry.plaintext_credentials)
                        .unwrap_or_default(),
                },
            },
        );
    }

    let path = global_config_path(&state.config_root);
    let on_disk = read_partial_config(&path).await?;
    let original = toml_value(&on_disk)?;
    // Decide the final credential references before matching any listing.
    let mut credentials = Vec::new();
    for (provider_id, provider) in &requested_providers {
        let replacing_agent_key = caller.made_by_an_agent()
            && prior_settings
                .providers
                .get(provider_id)
                .is_some_and(|prior| prior.api_key_secret_ref == provider.api_key_secret_ref);
        // A turn or model check already under way keeps its endpoint and
        // resolves its reference again. Rotating that reference for another
        // address would give the old endpoint the new key. A key that can go
        // back is kept too.
        let needs_own_key = |id| {
            let shared = |other: &str, named: &swage_config::ProviderEndpointConfig| {
                other != provider_id
                    && named
                        .api_key_secret_ref
                        .as_deref()
                        .and_then(|name| parse_secret_reference(name).ok())
                        == Some(id)
            };
            save.keeps_the_key_of(provider_id)
                || !previous_config
                    .providers
                    .entries
                    .get(provider_id)
                    .is_some_and(|before| same_endpoint(before, &providers[provider_id]))
                || providers.iter().any(|(other, named)| shared(other, named))
                || previous_config
                    .providers
                    .entries
                    .iter()
                    .any(|(other, named)| shared(other, named))
                || on_disk
                    .providers
                    .as_ref()
                    .and_then(|section| section.entries.as_ref())
                    .is_some_and(|entries| {
                        entries.iter().any(|(other, named)| shared(other, named))
                    })
                || scope_files::may_share_provider_key(&state.config_root, id)
        };
        let Some(write) = provider_credential_write(
            state,
            provider_id,
            provider,
            replacing_agent_key,
            needs_own_key,
        )
        .await?
        else {
            continue;
        };
        if let CredentialWrite::Create(record) = &write {
            providers
                .get_mut(provider_id)
                .expect("requested provider was collected")
                .api_key_secret_ref = Some(prepared_secret_reference(record));
        }
        credentials.push((provider_id.clone(), write));
    }

    // A listing describes the endpoint it was read from: one whose
    // provider is gone or now reaches another endpoint is read afresh.
    listings.retain_current(&providers);

    for (key, row) in &mut requested_models {
        row.from_listing = previous_config
            .models
            .entries
            .get(key)
            .is_some_and(|served| {
                served.from_listing
                    && served.provider_id == row.provider_id
                    && served.model_id == row.model_id
            });
    }
    let (default_model, owners_default) = settle_default_model(
        default_model,
        automatic,
        &default_provider,
        &mut requested_models,
        &providers,
        &mut listings,
        &previous_config.models,
    );
    // The owner's default as the running configuration has it; none where
    // Swage's is in force.
    let previous_owners_default =
        (!previous_config.models.default_is_automatic()).then_some(&previous_config.models.default);
    // A row the listing alone offers, saved as it was served, is the
    // listing's and not written; the owner's rows are, and so is a row this
    // save names as the owner's default or a diagnosis model. A name the
    // document already held writes nothing new, so a save that leaves it
    // alone, such as a listing read, leaves `config.toml` as it was. A
    // default Swage chose is not the owner's: it is kept with the listings.
    let mut next_runtime = previous_config.runtime.clone();
    runtime.apply(&mut next_runtime);
    let named_by_document = [
        newly_named(
            owners_default.then_some(&default_model),
            previous_owners_default,
        ),
        newly_named(
            Some(&light_model).filter(|name| !name.is_empty()),
            Some(&previous_config.models.light),
        ),
        newly_named(
            next_runtime.context.diagnosis_reader_model.as_ref(),
            previous_config
                .runtime
                .context
                .diagnosis_reader_model
                .as_ref(),
        ),
        newly_named(
            next_runtime.context.diagnosis_synthesis_model.as_ref(),
            previous_config
                .runtime
                .context
                .diagnosis_synthesis_model
                .as_ref(),
        ),
    ];
    let models: HashMap<String, swage_config::ModelEndpointConfig> = requested_models
        .iter()
        .map(|(id, model)| {
            (
                id.clone(),
                swage_config::ModelEndpointConfig::from(model.clone()),
            )
        })
        .filter(|(id, model)| {
            !(model.from_listing
                && model.sets_nothing_of_its_own()
                && !named_by_document.contains(&Some(id)))
        })
        // Every row written is the owner's, whatever the document says of
        // where it was served from.
        .map(|(id, model)| {
            (
                id,
                swage_config::ModelEndpointConfig {
                    from_listing: false,
                    ..model
                },
            )
        })
        .collect();

    // What `config.toml` held as the running configuration had it, beside
    // what it is to hold: the file is written only where they differ, so an
    // edit that changes nothing of the owner's, such as a listing read,
    // leaves the file as the owner has it.
    let before = {
        let mut unchanged = swage_config::PartialConfig::default();
        write_owner_catalogue(
            &mut unchanged,
            OwnerCatalogue {
                default_provider: &previous_config.providers.default,
                providers: &previous_config.providers.entries,
                default_model: previous_owners_default.map_or("", String::as_str),
                light_model: &previous_config.models.light,
                models: &previous_config
                    .models
                    .every_row()
                    .filter(|(_, row)| !row.from_listing)
                    .map(|(key, row)| (key.clone(), row.clone()))
                    .collect(),
                generation_presets: &previous_config.generation.presets,
            },
        );
        unchanged
    };
    let listings_changed = listings != previous_config.models.listings;
    let saved_listings = swage_config::ModelListings::load(&state.config_root).unwrap_or_default();
    let prior_file = resolve_catalogue(on_disk.clone(), &saved_listings);
    let mut partial = swage_config::PartialConfig::default();
    write_owner_catalogue(
        &mut partial,
        OwnerCatalogue {
            default_provider: &default_provider,
            providers: &providers,
            default_model: if owners_default { &default_model } else { "" },
            light_model: &light_model,
            models: &models,
            generation_presets: &generation_presets,
        },
    );
    // The first file has no rows to merge into. Establish the catalogue
    // when it changes, leaving a no-op save without a file as before.
    let mut file = on_disk;
    if toml_value(&before)? != toml_value(&partial)? {
        if path.exists() {
            update_file_catalogue(&mut file, &prior_file.models.default, before, &partial)?;
        } else {
            file = partial.clone();
        }
    }
    // A rule in the file can wait for a restart, so the file's lists follow
    // a renamed bundle as well as those in force.
    let renames = tool_rules::Renames::between(
        state,
        &previous_config.runtime.tools.permissions.bundles,
        &next_runtime.tools.permissions.bundles,
        renamed_bundles.as_ref(),
    )
    .await?;
    renames.follow(&mut next_runtime.tools.permissions.allow);
    renames.follow(&mut next_runtime.tools.permissions.deny);
    file.runtime
        .write_changes(&previous_config.runtime, &next_runtime);
    if let Some(tools) = &mut file.runtime.tools {
        let rules = &mut tools.permissions;
        for list in [&mut rules.allow, &mut rules.deny].into_iter().flatten() {
            renames.follow(list);
        }
    }
    let write_settings = toml_value(&file)? != original;
    // Validate the running catalogue independently: a pending file edit
    // must neither hide a bad change nor become active before restart.
    let validate = |candidate: &swage_config::PartialConfig,
                    offered: &swage_config::ModelListings|
     -> Result<_, ApiError> {
        let body = toml::to_string_pretty(candidate).map_err(|error| {
            ApiError::validation(format!("failed to serialise settings: {error}"))
        })?;
        let checked =
            swage_config::validation::parse_and_validate(&body, &path).map_err(|problems| {
                ApiError::validation(format!("invalid config.toml: {problems:?}"))
            })?;
        let config = resolve_catalogue(checked, offered);
        // Diagnosis settings may already name a model that disappeared.
        // Check below whether this save broke either assignment.
        let problems =
            swage_config::validation::validate_resolved_catalog_references(&config, &path)
                .into_iter()
                .filter(|problem| {
                    !problem
                        .field_path
                        .as_deref()
                        .is_some_and(|field| field.starts_with("context.diagnosis_"))
                })
                .collect::<Vec<_>>();
        Ok((body, config, problems))
    };
    let (_, resolved, mut problems) = validate(&partial, &listings)?;
    let restart_listings = if listings_changed {
        &listings
    } else {
        &saved_listings
    };
    let (body, written, file_problems) = validate(&file, restart_listings)?;
    refuse_a_name_two_models_would_share(&previous_config.models, &resolved.models)?;
    refuse_a_name_two_models_would_share(&prior_file.models, &written.models)
        .map_err(|error| ApiError::validation(format!("Check config.toml. {}", error.message())))?;
    problems.extend(file_problems);
    problems.extend(diagnosis_models_the_save_breaks(
        &written,
        &written.runtime.context,
        &prior_file,
        &path,
    ));
    for (id, edited) in &requested_providers {
        let previous = previous_config.providers.entries.get(id);
        let moved = previous.is_some_and(|old| {
            let next = &providers[id];
            old.base_url != next.base_url
                || old.adapter != next.adapter
                || old.protocol != next.protocol
        });
        if !moved
            && !supplies_provider_key(
                edited,
                previous.and_then(|old| old.api_key_secret_ref.as_deref()),
                previous.and_then(|old| old.api_key_env.as_deref()),
            )
        {
            continue;
        }
        if !written
            .providers
            .entries
            .get(id)
            .is_some_and(|entry| same_endpoint(entry, &providers[id]))
        {
            return Err(ApiError::validation(format!(
                "The address or key for provider '{id}' in config.toml differs from the running provider. Reload the file before replacing its key."
            )));
        }
    }
    problems.extend(unserved_new_default_efforts(
        &resolved,
        &previous_config.models,
        &path,
    ));
    problems.extend(diagnosis_models_the_save_breaks(
        &resolved,
        &next_runtime.context,
        &previous_config,
        &path,
    ));
    if !problems.is_empty() {
        // Everything the change would break is named at once: the
        // install's own file, and each topic's or agent's beside it.
        let next = next_runtime_config(
            &previous_config,
            NextCatalogue {
                default_provider: default_provider.clone(),
                providers: providers.clone(),
                default_model: default_model.clone(),
                light_model: light_model.clone(),
                models: models.clone(),
                listings: listings.clone(),
                generation_presets: generation_presets.clone(),
                runtime: next_runtime.clone(),
            },
        );
        let mut reasons: Vec<String> = problems.iter().map(ToString::to_string).collect();
        reasons.sort();
        reasons.dedup();
        let refused = scope_files::refusals(
            &state.config_root,
            (&previous_config, &next),
            (&prior_file, &written),
        );
        if !refused.is_empty() {
            reasons.push(scope_files::describe(&refused));
        }
        return Err(ApiError::validation(format!(
            "invalid settings: {}",
            reasons.join("; ")
        )));
    }
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            ApiError::validation(format!("failed to create config directory: {error}"))
        })?;
    }
    let mut runtime_config = next_runtime_config(
        &previous_config,
        NextCatalogue {
            default_provider,
            providers,
            default_model,
            light_model,
            models,
            listings,
            generation_presets,
            runtime: next_runtime,
        },
    );

    runtime_config.agent_set_endpoints = agent_set_endpoints_after(
        &previous_config,
        &runtime_config,
        caller.made_by_an_agent(),
        kind,
    );
    let record_changed = runtime_config.agent_set_endpoints != previous_config.agent_set_endpoints;
    // Written before the configuration, holding what was recorded before
    // as well as after: whichever file a stopped save leaves, every
    // address an agent gave a setting, the old one and the new, stays the
    // agent's. An entry for an address the configuration does not hold
    // says nothing, and the record is trimmed once the file is written.
    let record_while_writing = previous_config
        .agent_set_endpoints
        .including(&runtime_config.agent_set_endpoints);
    let record_path = swage_config::AgentSetEndpoints::path(&state.config_root);
    let mut response = settings_from_config(
        runtime_config.clone(),
        state.gateway_run,
        state.restart_required().await?,
        state.can_restart(),
    )?;
    let state = state.clone();
    let keys = keys.clone();
    let entity_id = match entity {
        SettingsEntity::Document => None,
        SettingsEntity::ModelProvider(id) => Some(id.to_owned()),
    };

    let voice_route_unchanged = crate::startup::voice_route(&runtime_config)
        == crate::startup::voice_route(&previous_config)
        && crate::startup::voice_endpoint_chosen_by(&runtime_config)
            == crate::startup::voice_endpoint_chosen_by(&previous_config);
    let (source, session_id) = caller.audit_fields();
    let source = source.to_owned();
    let credential_caller = crate::config_change::HeldConfigChangeCaller::from(caller);
    let requesting = crate::work_behind::requesting_change(&state, &caller).await;
    // The caller still owns the save through the last check, including
    // any wait for an installation to release the plugin catalogue.
    // Settle any earlier cleanup failure before admitting a key again.
    let previous_keys = previous_config.models.keys_with_settings();
    if runtime_config
        .models
        .keys_with_settings()
        .iter()
        .any(|key| !previous_keys.contains(key))
    {
        state
            .plugins
            .prune_model_settings(&previous_config.models)
            .await
            .map_err(|error| {
                ApiError::internal(format!(
                    "Could not discard settings for removed models: {error}"
                ))
            })?;
    }
    #[cfg(test)]
    if write_settings {
        config_write_pause::wait(&path).await;
    }
    let (catalogue, mut rule_changes) = tool_rules::check_tool_rules(
        &state,
        &previous_config.runtime.tools.permissions,
        &runtime_config.runtime.tools.permissions,
        &prior_file.runtime.tools.permissions,
        &written.runtime.tools.permissions,
        renamed_bundles.as_ref(),
    )
    .await?;
    let refused = scope_files::refusals(
        &state.config_root,
        (&previous_config, &runtime_config),
        (&prior_file, &written),
    );
    if !refused.is_empty() {
        return Err(ApiError::validation(format!(
            "invalid settings: {}",
            scope_files::describe(&refused)
        )));
    }

    if (write_settings || !credentials.is_empty())
        && toml_value(&read_partial_config(&path).await?)? != original
    {
        return Err(ApiError::conflict(
            "config.toml changed while saving. Check the file and try again.".into(),
        ));
    }
    for (provider, write) in &credentials {
        if let CredentialWrite::Rotate { id, .. } = write
            && scope_files::may_share_provider_key(&state.config_root, *id)
        {
            return Err(ApiError::conflict(format!(
                "A topic or agent may now share the key for '{provider}'. Nothing was saved. \
                 Try again to give this provider a separate key."
            )));
        }
    }

    // If the endpoint record goes first, read each rule file only
    // after that write. Otherwise the first rule read can still stop.
    if !record_changed {
        rule_changes.prepare_first_write().await?;
    }

    use tracing::Instrument;
    use tracing::instrument::WithSubscriber;
    // Once a write begins, finish publishing and recording it even if its
    // caller disconnects. Hold the writer lock until publication is settled.
    let changes = state.committed_changes.clone();
    changes.spawn(
        async move {
            let writer = config_update;
            let state = &state;
            let keys = &keys;
            let entity = entity_id
                .as_deref()
                .map_or(SettingsEntity::Document, SettingsEntity::ModelProvider);
            save.begin(state, &previous_config, &runtime_config).await?;
            let written = async {
                // A listing belongs to the endpoint that supplied it. Publish the
                // configuration before discarding the old endpoint's listing, so either
                // configuration can still start if the save is interrupted.
                if record_changed {
                    write_config_atomically(&record_path, &record_while_writing.to_json()).await?;
                }
                rule_changes.name_both(state).await?;
                if write_settings && let Err(error) = write_config_atomically(&path, &body).await {
                    rule_changes.undo(state).await;
                    return Err(error);
                }
                drop(catalogue);
                // Trimming the record to what the written file holds is
                // cleanup: what it was written as covers both files. Where the
                // file was written, the change is published and recorded
                // whatever the trim does, and a failed trim is reported after.
                let mut record_trim_error = None;
                if record_changed
                    && record_while_writing != runtime_config.agent_set_endpoints
                    && let Err(error) = write_config_atomically(
                        &record_path,
                        &runtime_config.agent_set_endpoints.to_json(),
                    )
                    .await
                {
                    if !write_settings {
                        return Err(error);
                    }
                    record_trim_error = Some(error);
                }
                let mut listing_write_error = None;
                if listings_changed
                    && let Err(error) = write_config_atomically(
                        &swage_config::ModelListings::path(&state.config_root),
                        &runtime_config.models.listings.to_json(),
                    )
                    .await
                {
                    if !write_settings {
                        return Err(error);
                    }
                    // The file now names the new settings. Publish them and their
                    // credentials even if the derived cache could not be replaced.
                    listing_write_error = Some(error);
                }
                Ok::<_, ApiError>((record_trim_error, listing_write_error))
            }
            .await;
            let (record_trim_error, listing_write_error) = match written {
                Ok(written) => written,
                Err(error) => {
                    save.abandon(state).await;
                    return Err(error);
                }
            };
            let cleanup = if previous_keys
                .iter()
                .any(|key| !runtime_config.models.keys_with_settings().contains(key))
            {
                state
                    .plugins
                    .prune_model_settings(&runtime_config.models)
                    .await
            } else {
                Ok(())
            };
            // An existing credential is rotated only once the configuration naming
            // it is written; a failed write leaves it as it was.
            let mut failed_credentials = Vec::new();
            let mut rotations = HashMap::new();
            let wrote_credentials = !credentials.is_empty();
            for (provider_id, write) in credentials {
                match write.apply(state, credential_caller.caller()).await {
                    Ok(Some(rotation)) => {
                        rotations.insert(provider_id, rotation);
                    }
                    Ok(None) => {}
                    Err(error) => failed_credentials.push(format!(
                        "{provider_id} ({})",
                        ApiError::from(error).message()
                    )),
                }
            }
            // Keys read before this change waited for the lock, or before the
            // credentials above were written, are read again where their secret has
            // changed since, here or anywhere else; the rest are reused, by this
            // change and by the operation that holds them.
            keys.forget_changed().await;
            for provider_id in rotations.keys() {
                if let Some(endpoint) = runtime_config.providers.entries.get(provider_id) {
                    state.provider_standings.key_changed(provider_id, endpoint);
                }
            }
            crate::provider_keys::note_keys_found(state, keys, &runtime_config).await;
            if keys.retain_current_findings(&mut runtime_config).await {
                response = settings_from_config(
                    runtime_config.clone(),
                    state.gateway_run,
                    response.restart_required,
                    state.can_restart(),
                )?;
            }
            let provider =
                crate::startup::create_state_provider(state, &runtime_config, keys).await;
            let tool_dispatcher =
                crate::startup::build_tool_dispatcher(&runtime_config, state.storage.clone());
            // Keep observed speech failures until the voice route changes, its
            // key reads otherwise than it was built with, or a speech retry
            // succeeds; an unrelated settings save is not a voice check.
            let voice_provider = if voice_route_unchanged
                && crate::provider_keys::voice_key_unchanged(state, keys, &runtime_config).await
            {
                None
            } else {
                Some(
                    crate::startup::create_voice_provider(
                        &runtime_config,
                        keys,
                        state.storage.as_ref(),
                        state.provider_call_wrapper(),
                    )
                    .await,
                )
            };
            let built = keys.built().await;
            let before = state.keys_built();
            state
                .browser_runtime
                .apply_launch(crate::browser::BrowserConfig::from_tool_config(
                    &runtime_config.runtime.tools.browser,
                    &state.config_root,
                ))
                .await;
            // A turn under way follows a key this build found changed, whether
            // the change wrote it or it changed where the gateway did not see.
            let key_changed = wrote_credentials
                || built.chat.iter().any(|(provider_id, key)| {
                    before.chat.get(provider_id).is_some_and(|was| was != key)
                });
            state.replace_runtime(runtime_config, provider, tool_dispatcher);
            model_check::queue_newly_chosen(
                state,
                &previous_config,
                &state.active_config(),
                &requesting,
            )
            .await;
            published();
            state.note_chat_keys_built(built.chat);
            if let Some(voice_provider) = voice_provider {
                state.replace_voice_provider(voice_provider);
                state.note_voice_key_built(built.voice);
            }
            if key_changed {
                state.note_provider_keys_changed();
            }
            let rules_renamed = rule_changes
                .settle(state, credential_caller.caller())
                .await;

            let audit = SettingsAudit {
                before: &prior_settings,
                after: &response,
                action,
                summary: &summary,
                source: &source,
                session_id,
                rotations: &rotations,
            };
            let recorded = audit.record_changes(state, entity).await;
            // Even an audit or cleanup failure leaves the new model or voice live.
            save.finish(state, writer).await?;
            recorded?;
            cleanup.map_err(|error| ApiError::internal(format!(
                "Settings saved, but overrides for removed models could not be discarded from storage: {error}"
            )))?;
            if !failed_credentials.is_empty() {
                return Err(ApiError::new(
                    swage_protocol::client::error::ErrorCode::InternalError,
                    format!(
                        "Settings saved, but the API key for {} was not stored. Paste it again to retry.",
                        failed_credentials.join(", ")
                    ),
                ));
            }
            if let Some(error) = listing_write_error {
                return Err(ApiError::internal(format!(
                    "Settings saved and applied, but the model listing cache could not be written: {}",
                    error.message()
                )));
            }
            if let Some(error) = record_trim_error {
                return Err(ApiError::internal(format!(
                    "Settings saved and applied, but the record of the service addresses agents \
                     set could not be brought up to date, so it still holds an address the \
                     settings no longer name: {}",
                    error.message()
                )));
            }
            response.rules_renamed = rules_renamed?;
            response.rules_taking_hold = rule_changes.withheld;
            read_provider_state(state, &mut response).await;
            Ok(response)
        }
        .in_current_span()
        .with_current_subscriber(),
    )
    .await
    .map_err(|error| ApiError::internal(format!("Settings publication failed: {error}")))?
}

/// The models a provider's listing names, with what it declares of each,
/// filtered to those whose id or name holds `query`.
///
/// Where the provider asked is the saved one — no draft, or a draft naming
/// the saved endpoint and credential — its listing is also followed: each
/// catalogue row on the provider takes what the listing now declares
/// (`listing_refresh`), recorded as the gateway following a listing. A
/// draft for another endpoint changes nothing.
pub async fn discover_models(
    state: &AppState,
    provider_id: String,
    query: Option<String>,
    draft_provider: Option<SaveProviderSettings>,
) -> Result<ModelDiscoveryResponse, ApiError> {
    discover_models_for(
        state,
        provider_id,
        query,
        draft_provider,
        ConfigChangeCaller::MODEL_LISTING,
    )
    .await
}

/// [`discover_models`], with a listing it follows recorded against
/// `caller`.
pub async fn discover_models_for(
    state: &AppState,
    provider_id: String,
    query: Option<String>,
    draft_provider: Option<SaveProviderSettings>,
    caller: ConfigChangeCaller<'_>,
) -> Result<ModelDiscoveryResponse, ApiError> {
    let config = state.active_config();
    let names_saved_endpoint = |draft: &swage_config::ProviderEndpointConfig| {
        config
            .providers
            .entries
            .get(&provider_id)
            .is_some_and(|saved| same_endpoint(saved, draft))
    };
    let (provider, draft_api_key) = match draft_provider {
        Some(provider) => {
            let key = provider
                .api_key
                .clone()
                .filter(|value| !value.trim().is_empty());
            // What a draft does not speak of is judged by the running
            // provider, as a save would keep it.
            let speaks_of_policy = provider.plaintext_credentials.is_some();
            let speaks_of_setup = provider.program_setup.is_some();
            let mut endpoint = save_provider_into_endpoint_config(provider)?;
            if let Some(running) = config.providers.entries.get(&provider_id) {
                if !speaks_of_policy {
                    endpoint.plaintext_credentials = running.plaintext_credentials;
                }
                if !speaks_of_setup {
                    endpoint.program_setup = running.program_setup;
                }
            }
            (endpoint, key)
        }
        None => (
            provider_for_discovery(&state.config_root, &config.providers, &provider_id).await?,
            None,
        ),
    };
    // Listing a program's models runs it, so only the one saved is asked.
    let runs_unsaved = Program::of(&provider.protocol).is_some_and(|program| {
        let runs = |provider: &swage_config::ProviderEndpointConfig| {
            (
                provider.protocol.clone(),
                installed_program::account::command(program, provider),
                installed_program::account::on_own_setup(program, provider),
            )
        };
        !config
            .providers
            .entries
            .get(&provider_id)
            .is_some_and(|saved| runs(saved) == runs(&provider))
    });
    if runs_unsaved {
        return Err(ApiError::validation(
            "save this provider before its models are listed: its program is asked for them"
                .to_owned(),
        ));
    }
    let follows_listing = draft_api_key.is_none() && names_saved_endpoint(&provider);

    // The listing request and the rebuild that follows it share one read
    // of the provider's key.
    let keys = crate::provider_keys::ProviderKeys::new(&state.secret_manager);
    let read = state.listing_reads.begin();
    let standing = follows_listing.then(|| state.provider_standings.of(&provider_id, &provider));
    let listing = list_models(state, &keys, &provider_id, &provider, draft_api_key).await;
    let mut models = match standing {
        Some(standing) => note_listing(&keys, &standing, &provider, listing).await?,
        None => listing?,
    };
    if follows_listing {
        listing_refresh::follow_listing_for(
            state,
            &keys,
            read,
            &provider_id,
            &provider,
            &models,
            caller,
        )
        .await?;
    }

    if let Some(query) = query.filter(|q| !q.trim().is_empty()) {
        let needle = query.to_lowercase();
        models.retain(|model| {
            model.id.to_lowercase().contains(&needle)
                || model
                    .listed
                    .name
                    .as_ref()
                    .is_some_and(|name| name.to_lowercase().contains(&needle))
        });
    }

    Ok(ModelDiscoveryResponse {
        provider_id,
        models,
    })
}

/// Note what `listing`, read from `provider`, says of sending it a message,
/// and give the listing back. A refusal of a key that messages are answered
/// with is told as a listing kept from it.
///
/// `keys` are those the listing was read through, so the key found there is
/// the one it was sent with.
async fn note_listing<T>(
    keys: &crate::provider_keys::ProviderKeys,
    standing: &crate::provider_standing::ProviderStanding,
    provider: &swage_config::ProviderEndpointConfig,
    listing: Result<T, ApiError>,
) -> Result<T, ApiError> {
    let key = crate::provider_keys::BuiltKey::of(&keys.key(provider).await);
    standing.listing(listing_call::outcome(&listing), &key);
    listing.map_err(|error| {
        if error.code() == swage_protocol::client::error::ErrorCode::ProviderRefusedKey
            && standing.listing_refuses_a_good_key(&key)
        {
            return listing_call::listing_failure(
                "The provider answers messages but does not list its models for this request. \
                 Add the ones you use by their ids"
                    .to_owned(),
            );
        }
        error
    })
}

/// Whether two provider entries reach the same listing.
pub(crate) fn same_endpoint(
    a: &swage_config::ProviderEndpointConfig,
    b: &swage_config::ProviderEndpointConfig,
) -> bool {
    swage_config::ListingEndpoint::of(a) == swage_config::ListingEndpoint::of(b)
}

/// Every model `provider`'s listing names, with what it declares of each,
/// read with `draft_api_key` where one was pasted and the stored
/// credential otherwise.
pub(crate) async fn list_models(
    state: &AppState,
    keys: &crate::provider_keys::ProviderKeys,
    provider_id: &str,
    provider: &swage_config::ProviderEndpointConfig,
    draft_api_key: Option<String>,
) -> Result<Vec<DiscoveredModel>, ApiError> {
    if provider.protocol.runs_installed_program() {
        return read_models(state, provider_id, provider, None).await;
    }
    let key = discovery_credential_for_endpoint(
        state,
        keys,
        provider_id,
        provider,
        provider.request_base_url(),
        draft_api_key,
    )
    .await?;
    // Use the mark of this very request, even for a draft or a key
    // replaced while a page was in flight.
    let mark = key.as_deref().map(crate::model_connection::key_mark);
    let account = swage_config::ProviderAccount::of(provider, mark.clone());
    let checks = model_check::PendingChecks::new(&state.model_checks, account);
    let work = checks.work();
    if let Some(error) = work.refusal() {
        return Err(adapter_listing_failure(&error, true));
    }
    let listing = work
        .clone()
        .within(read_models(state, provider_id, provider, key.as_deref()))
        .await;
    // A server can withhold its catalogue without rejecting the key, and a
    // listing held back here was refused by no server.
    if matches!(
        listing_call::outcome(&listing),
        crate::provider_standing::ListingOutcome::KeyRefused
    ) && !listing_call::held_back(&listing)
        && !state
            .provider_standings
            .of(provider_id, provider)
            .listing_refuses_a_good_key(&crate::provider_keys::BuiltKey::Sent(mark))
    {
        let error = swage_core::ProviderError::Auth {
            provider: provider_id.to_owned(),
            model: None,
        };
        work.refused(&error);
        checks.failed(&error);
    }
    listing
}

async fn read_models(
    state: &AppState,
    provider_id: &str,
    provider: &swage_config::ProviderEndpointConfig,
    api_key: Option<&str>,
) -> Result<Vec<DiscoveredModel>, ApiError> {
    let models = match provider.protocol {
        swage_config::Protocol::OpenAi
        | swage_config::Protocol::OpenAiResponses
        | swage_config::Protocol::OpenRouter => {
            discover_openai_compatible_models(
                provider,
                api_key,
                listing_call(state, provider_id, provider)?,
            )
            .await?
        }
        swage_config::Protocol::Plugin => {
            let adapter = provider
                .adapter
                .as_deref()
                .and_then(crate::plugin::provider::AdapterRef::parse)
                .ok_or_else(|| {
                    ApiError::validation(
                        "a plugin provider names its adapter as 'providers.<function>' or '<plugin>/<provider>'".to_owned(),
                    )
                })?;
            let base_url = provider
                .base_url
                .as_deref()
                .filter(|url| !url.trim().is_empty())
                .ok_or_else(|| {
                    ApiError::validation(
                        "a plugin provider needs the base URL of the endpoint it speaks for"
                            .to_owned(),
                    )
                })?;
            crate::plugin::provider::discover_models(
                state,
                provider_id,
                &adapter,
                &state.active_config().experimentation,
                state
                    .active_config()
                    .provider_endpoint_chosen_by(provider_id, provider),
                base_url,
                api_key,
                listing_wrapper(state, provider_id, provider),
            )
            .await
            .map_err(|error| adapter_listing_failure(&error, api_key.is_some()))?
        }
        swage_config::Protocol::Anthropic => {
            anthropic_discovery::discover_models(
                provider,
                api_key,
                listing_call(state, provider_id, provider)?,
            )
            .await?
        }
        swage_config::Protocol::Google => {
            google_discovery::discover_models(
                provider,
                api_key,
                listing_call(state, provider_id, provider)?,
            )
            .await?
        }
        swage_config::Protocol::Antigravity => {
            program_models(state, Program::Antigravity, provider).await?
        }
        swage_config::Protocol::ClaudeSubscription => {
            program_models(state, Program::ClaudeCode, provider).await?
        }
        swage_config::Protocol::Codex => program_models(state, Program::Codex, provider).await?,
    };
    named_models(models)
}

/// A listing a plugin's adapter reads, as [`listing_call`] tells one: a
/// refusal where nothing was sent, and the call's failure otherwise. `keyed`
/// says whether the request carried a key: a server that forbids one without
/// is asking for one.
fn adapter_listing_failure(error: &swage_core::ProviderError, keyed: bool) -> ApiError {
    use swage_core::ProviderError;

    match error {
        ProviderError::KeyUnavailable { .. } => ApiError::new(
            swage_protocol::client::error::ErrorCode::ProviderKeyUnavailable,
            error.to_string(),
        ),
        ProviderError::InvalidConfig { .. } | ProviderError::ClientUnavailable { .. } => {
            ApiError::validation(error.to_string())
        }
        ProviderError::CallStopped { sent: false, .. } => {
            ApiError::validation(error.to_string()).caused_by(error.clone())
        }
        ProviderError::HttpError { status, body }
            if swage_provider::http::key_refused(*status, body) =>
        {
            listing_call::key_refused("the provider's server", format_args!("HTTP {status}"))
        }
        ProviderError::HttpError { status: 403, .. } => {
            let told = if keyed {
                listing_call::listing_withheld("The provider's server", "HTTP 403")
            } else {
                listing_call::key_refused("the provider's server", "HTTP 403")
            };
            told.caused_by(ProviderError::HttpError {
                status: 403,
                body: String::new(),
            })
        }
        ProviderError::KeyRefusedBefore { .. } => listing_call::refused_before(error.clone()),
        ProviderError::Auth { provider, .. } => {
            listing_call::key_refused(&format!("provider {provider}"), "its adapter said so")
        }
        ProviderError::NotConnected(_) => listing_call::unreachable(error.to_string()),
        _ => listing_call::listing_failure(error.to_string()),
    }
}

/// What a settings save makes of the catalogue and runtime settings.
struct NextCatalogue {
    default_provider: String,
    providers: HashMap<String, swage_config::ProviderEndpointConfig>,
    default_model: String,
    light_model: String,
    models: HashMap<String, swage_config::ModelEndpointConfig>,
    listings: swage_config::ModelListings,
    generation_presets: HashMap<String, swage_config::GenerationPresetConfig>,
    runtime: swage_protocol::client::runtime_settings::RuntimeSettings,
}

/// The record of the service addresses agents set, once `next` replaces
/// `previous`: each address the change sets is the agent's where
/// `by_an_agent` or where it goes back to one that was, and the person's
/// otherwise, as is each address they name; an entry `next` no longer bears
/// out is dropped.
/// A service of the person's that an agent moves along its own server is
/// kept within reach
/// ([`swage_config::AgentSetEndpoints::keep_owners_origins`]).
fn agent_set_endpoints_after(
    previous: &swage_config::ResolvedConfig,
    next: &swage_config::ResolvedConfig,
    by_an_agent: bool,
    kind: SaveKind<'_>,
) -> swage_config::AgentSetEndpoints {
    let (adopting, agents_addresses): (&[String], &[String]) = match kind {
        SaveKind::Edit { adopting, .. } => (adopting, &[]),
        SaveKind::PuttingBack { agents_addresses } => (&[], agents_addresses),
        SaveKind::Following => (&[], &[]),
    };
    let mut record = previous.agent_set_endpoints.clone();
    let before = previous.service_endpoints();
    for (setting, address) in next.service_endpoints() {
        let set = !before
            .iter()
            .any(|(held, at)| *held == setting && *at == address);
        if by_an_agent || agents_addresses.contains(&setting) {
            if set {
                record.agent_set(setting, address);
            }
        } else if set || adopting.contains(&setting) {
            record.forget(&setting);
        }
    }
    if by_an_agent {
        record.keep_owners_origins(previous, next);
    }
    record.retain_current(next);
    record
}

/// The running configuration a save of `next` over `previous` produces.
fn next_runtime_config(
    previous: &swage_config::ResolvedConfig,
    next: NextCatalogue,
) -> swage_config::ResolvedConfig {
    let mut config = previous.clone();
    config.revision += 1;
    config.providers.default = next.default_provider;
    config.providers.entries = next.providers;
    config.models = swage_config::ModelCatalogConfig {
        light: next.light_model,
        default: next.default_model,
        entries: next.models,
        withheld: HashMap::new(),
        listings: next.listings,
    };
    config.models.serve(&config.providers);
    config.generation.presets = next.generation_presets;
    config.runtime = next.runtime;
    config
}

/// The models an installed program offers the person signed in to it.
async fn program_models(
    state: &AppState,
    program: Program,
    provider: &swage_config::ProviderEndpointConfig,
) -> Result<Vec<DiscoveredModel>, ApiError> {
    installed_program::account::models(state, program, provider)
        .await
        .map_err(|error| {
            ApiError::from(swage_core::GatewayError::ProviderRuntimeUnavailable(error))
        })
}

/// The models a listing names by an id that is not blank. A listing that
/// gave models and named none of them says nothing of which models are
/// present, so it is refused rather than taken as a listing of none, which
/// would mark every model found before as missing.
fn named_models(models: Vec<DiscoveredModel>) -> Result<Vec<DiscoveredModel>, ApiError> {
    let given = models.len();
    let named: Vec<DiscoveredModel> = models
        .into_iter()
        .filter(|model| !model.id.trim().is_empty())
        .collect();
    if given > 0 && named.is_empty() {
        return Err(listing_call::listing_failure(
            "model discovery answered with models none of which is named by an id",
        ));
    }
    Ok(named)
}

/// What a turn on a provider of `request.protocol` does with each model
/// row: the effort levels it is served at as asked (from the row's own
/// effort control, else its listing's), whether its earlier reasoning can
/// be sent back, and the protocol's defaults for what neither says. The Settings page asks this of rows it has
/// not saved yet, and reads the same answers a turn does.
pub fn describe_provider_capabilities(
    request: ProviderCapabilitiesRequest,
) -> Result<ProviderCapabilitiesResponse, ApiError> {
    let protocol = configured_provider_protocol(&request.protocol)?;
    let protocol_default = |(answer, grounds): (bool, &str)| ProtocolDefault {
        answer,
        grounds: grounds.to_owned(),
    };
    let effort_change_costs_cache = request
        .models
        .iter()
        .map(|(key, model)| {
            (
                key.clone(),
                protocol_default(protocol.effort_change_costs_cache(&model.model_id)),
            )
        })
        .collect();
    let effort_choices = request
        .models
        .into_iter()
        .map(|(key, model)| {
            let choices = swage_config::ModelEndpointConfig {
                model_id: model.model_id,
                served_api: model.api.map(swage_config::Sourced::protocol),
                capabilities: ModelCapabilitiesConfig {
                    effort: model.effort,
                    effort_parameters: model.effort_parameters,
                    ..ModelCapabilitiesConfig::default()
                },
                listed: ListedCapabilities {
                    effort: model.listed_effort,
                    effort_parameters: model.listed_effort_parameters,
                    default_effort: model.listed_default_effort,
                    ..ListedCapabilities::default()
                },
                ..swage_config::ModelEndpointConfig::default()
            }
            .effort_choices(&protocol);
            (key, choices)
        })
        .collect();
    Ok(ProviderCapabilitiesResponse {
        sends_earlier_reasoning: protocol.supports_reasoning_replay(),
        effort_choices,
        accepts_supplied_reasoning: protocol_default(protocol.accepts_supplied_reasoning()),
        drops_earlier_reasoning: protocol_default(protocol.drops_earlier_reasoning()),
        effort_change_costs_cache,
        carries_images: protocol.carries_images(),
        reads_images: protocol_default(protocol.reads_images()),
        supports_tools: protocol_default(protocol.supports_tools()),
        carries_effort_parameters: protocol.carries_effort_parameters(),
    })
}

fn save_provider_into_endpoint_config(
    provider: SaveProviderSettings,
) -> Result<swage_config::ProviderEndpointConfig, ApiError> {
    Ok(swage_config::ProviderEndpointConfig {
        adapter: provider.adapter,
        display_name: provider.display_name.clone(),
        worker_staleness_threshold_ms: provider.worker_staleness_threshold_ms,
        protocol: configured_provider_protocol(&provider.protocol)?,
        api: provider.api,
        base_url: provider.base_url,
        api_key_secret_ref: provider.api_key_secret_ref,
        api_key_env: provider.api_key_env,
        command: provider.command,
        state_dir: provider.state_dir,
        program_setup: provider.program_setup.unwrap_or_default(),
        plaintext_credentials: provider
            .plaintext_credentials
            .map(config_from_wire)
            .transpose()?
            .unwrap_or_default(),
    })
}

#[cfg(test)]
fn settings_response_from_saved_config(
    state: &AppState,
    default_provider: String,
    providers: &HashMap<String, swage_config::ProviderEndpointConfig>,
    default_model: String,
    models: HashMap<String, ModelSettings>,
    generation_presets: HashMap<String, swage_config::GenerationPresetConfig>,
    sandbox: swage_config::SandboxConfig,
) -> SettingsResponse {
    let active_config = state.active_config();
    let providers = providers
        .iter()
        .map(|(id, provider)| {
            (
                id.clone(),
                ProviderSettings {
                    adapter: provider.adapter.clone(),
                    display_name: provider.display_name.clone(),
                    protocol: wire_from_config(provider.protocol.clone()),
                    api: provider.api,
                    worker_staleness_threshold_ms: provider.worker_staleness_threshold_ms,
                    base_url: provider.base_url.clone(),
                    api_key_secret_ref: provider.api_key_secret_ref.clone(),
                    api_key_env: provider.api_key_env.clone(),
                    key_updated_at: None,
                    has_credential: provider.api_key_secret_ref.is_some()
                        || provider.api_key_env.is_some(),
                    command: provider.command.clone(),
                    state_dir: provider.state_dir.clone(),
                    program_setup: provider.program_setup,
                    plaintext_credentials: Some(wire_from_config(provider.plaintext_credentials)),
                },
            )
        })
        .collect();

    SettingsResponse {
        revision: SettingsRevision {
            gateway_run: state.gateway_run,
            number: active_config.revision,
        },
        providers,
        default_provider,
        models: models.into_iter().collect(),
        model_effort_choices: Default::default(),
        default_model,
        default_model_automatic: false,
        light_model: String::new(),
        listed_model_counts: Default::default(),
        generation_presets: wire_from_config(generation_presets),
        sandbox: wire_from_config(sandbox),
        runtime: active_config.runtime,
        restart_required: true,
        can_restart: state.can_restart(),
        agent_set_addresses: Vec::new(),
        rules_renamed: Vec::new(),
        rules_taking_hold: Vec::new(),
        provider_problems: Default::default(),
    }
}

async fn provider_for_discovery(
    config_root: &std::path::Path,
    providers: &swage_config::ProviderCatalogConfig,
    provider_id: &str,
) -> Result<swage_config::ProviderEndpointConfig, ApiError> {
    if let Some(provider) = providers.entries.get(provider_id) {
        return Ok(provider.clone());
    }

    {
        let partial = read_partial_config(&global_config_path(config_root)).await?;
        if let Some(providers) = partial.providers
            && let Some(entries) = providers.entries
            && let Some(provider) = entries.get(provider_id)
        {
            return Ok(provider.clone());
        }
    }

    Err(ApiError::not_found_str("provider", provider_id))
}

pub async fn restart_status(state: &AppState) -> Result<RestartStatusResponse, ApiError> {
    let restart_required = state.restart_required().await?;
    Ok(RestartStatusResponse {
        restart_required,
        can_restart: state.can_restart(),
        guidance: match (restart_required, state.can_restart()) {
            (false, _) => "Every saved setting is in force.",
            (true, true) => {
                "The wrappers around provider calls were changed, and the gateway goes on using the ones it started with. Restart it to use the saved ones. A restart ends every running turn."
            }
            (true, false) => {
                "The wrappers around provider calls were changed, and the gateway goes on using the ones it started with. Stop it and start it again to use the saved ones."
            }
        }
        .to_owned(),
    })
}

/// Stop the gateway and start it again. What a start reads is checked
/// first, so that a restart is refused, and the gateway goes on, where the
/// fresh start would fail on it.
pub async fn restart_gateway(
    state: &AppState,
    caller: Option<&crate::config_change::AgentCaller>,
) -> Result<RestartStatusResponse, ApiError> {
    let Some(fresh_start) = state.fresh_start.clone() else {
        return Err(ApiError::validation(
            "this gateway cannot start itself again; stop it and start it where it was started"
                .to_owned(),
        ));
    };
    // A save under way finishes, and none begins before the stop.
    let _config_update = state.config_updates.lock().await;
    let root = state.config_root.clone();
    tokio::task::spawn_blocking(move || fresh_start.check(&root))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map_err(|reason| {
            ApiError::validation(format!(
                "the gateway was not restarted, since it could not start again: {reason}"
            ))
        })?;
    let answer = restart_status(state).await?;
    // The turn that asked, where one did, for it to end as completed.
    let requester = match caller.and_then(|agent| Some((agent.session_id, agent.turn_id?))) {
        Some((session_id, turn_id)) => match state.storage.get_turn(turn_id).await {
            Ok(turn) => turn.map(|turn| crate::state::RestartRequester {
                session_id,
                thread_id: turn.thread_id,
                turn_id,
                agent_id: turn.agent_id,
            }),
            Err(error) => {
                tracing::warn!(%turn_id, %error, "could not read the turn that asked for a restart");
                None
            }
        },
        None => None,
    };
    // Nothing is waited for from here on, or a stop asked for meanwhile
    // would be turned into a restart.
    if state.shutdown_signal.is_cancelled() {
        return Err(ApiError::conflict(
            "the gateway is already stopping".to_owned(),
        ));
    }
    if let Some(requester) = requester {
        state.set_restart_requester(requester);
    }
    state.begin_restart();
    Ok(answer)
}

/// Refuse a name the change gives a model where another model has it, as
/// its catalogue key or as a name it answers to: a name two models share
/// says which of them nowhere it is used. The models' names are their
/// `aliases`, the first being the one shown in place of the key. A name a
/// model already had is left alone, so a configuration written by hand with
/// a shared name can still be saved over, and mended one model at a time.
fn refuse_a_name_two_models_would_share(
    prior: &swage_config::ModelCatalogConfig,
    next: &swage_config::ModelCatalogConfig,
) -> Result<(), ApiError> {
    let prior: HashMap<_, _> = prior.every_row().collect();
    let next: std::collections::BTreeMap<_, _> = next.every_row().collect();
    for (&key, row) in &next {
        let held = prior.get(key).map_or(&[][..], |model| &model.aliases);
        for name in row.aliases.iter().filter(|name| {
            !held.contains(name) || (next.contains_key(*name) && !prior.contains_key(*name))
        }) {
            if name.trim().is_empty() {
                return Err(ApiError::validation(format!(
                    "models.{key}.aliases: a model's name cannot be empty. Leave it out and the \
                     model is called by its key."
                )));
            }
            let taken_by = next.iter().find_map(|(&other, model)| {
                (other != key && (other == name || model.aliases.contains(name))).then_some(other)
            });
            if let Some(other) = taken_by {
                let how = if other == name {
                    "the key of another model".to_owned()
                } else {
                    format!("a name the model '{other}' already has")
                };
                return Err(ApiError::validation(format!(
                    "models.{key}.aliases: '{name}' is {how}. Two models cannot share a name, \
                     since the name would no longer say which is meant: give this one another."
                )));
            }
        }
    }
    Ok(())
}

fn validate_settings_request(
    request: &SaveSettingsRequest,
    automatic: bool,
) -> Result<(), ApiError> {
    for (id, provider) in &request.providers {
        if let Some(endpoint) = provider.base_url.as_deref() {
            let endpoint = endpoint.trim().to_ascii_lowercase();
            if !endpoint.is_empty()
                && !endpoint.starts_with("http://")
                && !endpoint.starts_with("https://")
            {
                return Err(ApiError::validation(format!(
                    "providers.{id}.base_url: Base URL must start with http:// or https://"
                )));
            }
        }
    }
    if !request.default_provider.is_empty()
        && !request.providers.contains_key(&request.default_provider)
    {
        return Err(ApiError::validation(
            "default provider does not exist".to_string(),
        ));
    }
    // An empty default is settled by the save, from the models offered.
    if !automatic
        && !request.default_model.is_empty()
        && !request.models.contains_key(&request.default_model)
    {
        return Err(ApiError::validation(
            "default model does not exist".to_string(),
        ));
    }
    if let Some(light) = request.light_model.as_deref()
        && !light.is_empty()
        && !request.models.contains_key(light)
    {
        return Err(ApiError::validation(format!(
            "Light work model '{light}' does not exist"
        )));
    }
    // An empty preset is one the configuration loader takes, so a save may
    // carry it back; only its name is required.
    if request
        .generation_presets
        .keys()
        .any(|id| id.trim().is_empty())
    {
        return Err(ApiError::validation(
            "generation presets must be named".to_string(),
        ));
    }
    // Only enabled Python needs its configured executable. The declaration
    // checks the path text, and the gateway checks its own filesystem.
    if let Some(runtime_path) = request
        .runtime
        .tools
        .as_ref()
        .map(|tools| &tools.python_execute)
        .filter(|python| python.enabled)
        .and_then(|python| python.runtime_path.as_deref())
        && !runtime_path.trim().is_empty()
        && !PathBuf::from(runtime_path).exists()
    {
        return Err(ApiError::validation(format!(
            "tools.python_execute.runtime_path: the Python runtime {runtime_path} does not exist"
        )));
    }
    // Declared sections carry their own semantic check: the same rule the
    // config file loader applies, so the API never admits what a file would
    // refuse.
    let problems = request.runtime.problems();
    if !problems.is_empty() {
        return Err(ApiError::validation(problems.join("; ")));
    }
    Ok(())
}

/// A pasted API key, ready to store once the configuration is written.
enum CredentialWrite {
    Create(Box<swage_storage::NewSecretRecord>),
    Rotate {
        id: uuid::Uuid,
        value: String,
        prior_updated_at: chrono::DateTime<chrono::Utc>,
    },
}

impl CredentialWrite {
    /// Store the key as `caller`'s change, so its record names them and an
    /// agent's new value keeps a secret it owns its own.
    async fn apply(
        self,
        state: &AppState,
        caller: ConfigChangeCaller<'_>,
    ) -> Result<Option<CredentialRotation>, swage_core::GatewayError> {
        let secrets = state.secret_manager.made_for(caller);
        match self {
            Self::Create(record) => secrets.create_prepared(*record).await.map(|_| None),
            Self::Rotate {
                id,
                value,
                prior_updated_at,
            } => secrets
                .rotate_secret(
                    id,
                    RotateSecretRequest {
                        value: Some(value),
                        external_reference: None,
                        metadata: None,
                    },
                )
                .await
                .map(|rotated| Some((prior_updated_at, rotated.updated_at))),
        }
    }
}

/// What a key pasted for a provider is listed as wherever saved credentials
/// are: a name a person would give it, after the provider as its page names
/// it, and a line saying what it is.
fn provider_key_words(provider_id: &str, display_name: Option<&str>) -> (String, String) {
    let provider = display_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(provider_id);
    (
        format!("{provider} API key"),
        format!("The key Swage sends to {provider} to run its models."),
    )
}

/// What a provider's pasted key asks to store: a rotation of the managed
/// credential it names, or a new managed credential. Only rotate a key
/// owned and used solely by this provider at the same endpoint. A new endpoint or a
/// shared credential needs a separate key so an earlier address cannot
/// receive the replacement. A key pasted over a credential read
/// from elsewhere is refused, naming where it is read from.
async fn provider_credential_write(
    state: &AppState,
    provider_id: &str,
    provider: &SaveProviderSettings,
    replacing_agent_key: bool,
    needs_own_key: impl FnOnce(uuid::Uuid) -> bool,
) -> Result<Option<CredentialWrite>, ApiError> {
    let Some(value) = provider
        .api_key
        .as_deref()
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    if let Some(reference) = provider.api_key_secret_ref.as_deref() {
        let id = parse_secret_reference(reference)?;
        let existing = state.secret_manager.get_secret(id).await?;
        if existing.backend_kind != crate::secret::MANAGED_BACKEND {
            let source = match existing.backend_kind.as_str() {
                crate::secret::ENV_BACKEND => "environment variable",
                crate::secret::FILE_BACKEND => "file",
                _ => "external source",
            };
            return Err(ApiError::validation(format!(
                "This credential is read from its {source}. Update it there instead of pasting a replacement key."
            )));
        }
        // An agent-created key the person assigned to this provider has
        // no provider tag. Keep its identity and rotation audit when the
        // agent replaces it, but never rotate a different provider's key.
        let own = match existing.metadata["provider_id"].as_str() {
            Some(owner) => owner == provider_id,
            None => replacing_agent_key && existing.owner_kind == crate::secret::AGENT_OWNER,
        };
        if own && !needs_own_key(id) {
            crate::secret::validate_resolved_material(&existing.material_kind, value)?;
            return Ok(Some(CredentialWrite::Rotate {
                id,
                value: value.to_string(),
                prior_updated_at: existing.updated_at,
            }));
        }
    }
    let (name, description) = provider_key_words(provider_id, provider.display_name.as_deref());
    Ok(Some(CredentialWrite::Create(Box::new(
        prepare_secret_creation(CreateSecretRequest {
            name,
            material_kind: "provider_key".into(),
            owner_kind: "provider".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: Some(json!({ "provider_id": provider_id, "description": description })),
            value: Some(value.to_string()),
            external_reference: None,
            details: Default::default(),
        })?,
    ))))
}

fn global_config_path(config_root: &std::path::Path) -> PathBuf {
    config_root.join("config.toml")
}

async fn read_partial_config(
    path: &std::path::Path,
) -> Result<swage_config::PartialConfig, ApiError> {
    if !path.exists() {
        return Ok(swage_config::PartialConfig::default());
    }
    let body = tokio::fs::read_to_string(path)
        .await
        .map_err(|error| ApiError::validation(format!("failed to read config: {error}")))?;
    swage_config::validation::parse_and_validate(&body, path)
        .map_err(|problems| ApiError::validation(format!("invalid settings: {problems:?}")))
}

async fn discovery_credential_for_endpoint(
    state: &AppState,
    keys: &crate::provider_keys::ProviderKeys,
    provider_id: &str,
    provider: &swage_config::ProviderEndpointConfig,
    base_url: &str,
    draft_api_key: Option<String>,
) -> Result<Option<String>, ApiError> {
    let api_key = match draft_api_key {
        Some(key) => Some(key),
        None => {
            let key = keys
                .key(provider)
                .await
                .map_err(|error| adapter_listing_failure(&error, true))?;
            if key.is_some() && provider.api_key_secret_ref.is_some() {
                crate::provider_keys::check_key_destination(state, provider)
                    .map_err(|error| ApiError::validation(error.to_string()))?;
            }
            key
        }
    };
    let verdict = swage_provider::PlaintextCredentialVerdict::judge(
        swage_provider::PlaintextExposure::of_request(base_url, api_key.is_some()),
        provider.plaintext_credentials,
    );
    crate::provider_credential_exposure::judge(state.storage.as_ref(), provider_id, verdict)
        .await
        .map_err(ApiError::validation)?;
    Ok(api_key)
}

/// The listing of `provider`'s models as `state` sends it, under
/// [`listing_wrapper`].
fn listing_call(
    state: &AppState,
    provider_id: &str,
    provider: &swage_config::ProviderEndpointConfig,
) -> Result<listing_call::ListingCall, ApiError> {
    listing_call::ListingCall::for_provider(
        provider_id,
        provider,
        listing_wrapper(state, provider_id, provider),
    )
}

/// What stands around a listing of `provider`'s models, whatever reads it:
/// what the install has placed around its provider calls, reaching only a
/// public peer where an agent set the provider's address
/// ([`swage_provider::endpoint_reach`]). Who set it is asked of the running
/// configuration, which holds an agent's address once the change that set
/// it is saved.
fn listing_wrapper(
    state: &AppState,
    provider_id: &str,
    provider: &swage_config::ProviderEndpointConfig,
) -> Option<std::sync::Arc<dyn swage_provider::CallWrapper>> {
    let chosen_by = state
        .active_config()
        .provider_endpoint_chosen_by(provider_id, provider);
    swage_provider::endpoint_reach::around_calls(chosen_by, state.provider_call_wrapper())
}

async fn discover_openai_compatible_models(
    provider: &swage_config::ProviderEndpointConfig,
    api_key: Option<&str>,
    call: listing_call::ListingCall,
) -> Result<Vec<DiscoveredModel>, ApiError> {
    let url = listing_url(provider)?;
    let endpoint = call.endpoint();
    let client = call.client(&url, reqwest::redirect::Policy::default)?;
    let mut request = client.get(url);
    if let Some(api_key) = api_key {
        request = request.bearer_auth(api_key);
    }
    let body: serde_json::Value = call.page(request, api_key.is_some()).await?;
    let models = model_listing::read_listing(&body).ok_or_else(|| {
        listing_call::listing_failure(format!(
            "model discovery at {endpoint} answered without a list of models"
        ))
    })?;
    // OpenRouter gives its list of models to anyone, whatever key the
    // request carries, so alone among these listings a list read says
    // nothing of the key. Its own account of a key does.
    if provider.protocol == swage_config::Protocol::OpenRouter
        && let Some(api_key) = api_key
        && let Some(refusal) = openrouter_key_refusal(provider, api_key, &call).await
    {
        return Err(refusal);
    }
    Ok(models)
}

/// The refusal of `api_key` by OpenRouter, asked at the address where it
/// describes the key a request carries (`/key`), which answers HTTP 401 to
/// one it does not know. Only a key refusal counts: an address that
/// speaks OpenRouter's protocol without that path, or does not answer, says
/// nothing against the key, and the listing stands as read.
async fn openrouter_key_refusal(
    provider: &swage_config::ProviderEndpointConfig,
    api_key: &str,
    call: &listing_call::ListingCall,
) -> Option<ApiError> {
    let url = reqwest::Url::parse(&format!("{}/key", provider.request_base_url().trim())).ok()?;
    let client = call.client(&url, reqwest::redirect::Policy::default).ok()?;
    call.page::<serde_json::Value>(client.get(url).bearer_auth(api_key), true)
        .await
        .err()
        .filter(|failure| {
            failure.code() == swage_protocol::client::error::ErrorCode::ProviderRefusedKey
        })
}

/// The model listing for `provider`, at the address its turns' requests
/// share (`swage_provider::model_listing_url`).
pub(super) fn listing_url(
    provider: &swage_config::ProviderEndpointConfig,
) -> Result<reqwest::Url, ApiError> {
    let invalid = || ApiError::validation("the provider's Base URL is not a valid address".into());
    let url = swage_provider::model_listing_url(&provider.protocol, provider.request_base_url())
        .ok_or_else(invalid)?;
    let url = reqwest::Url::parse(url.trim()).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid());
    }
    Ok(url)
}

/// An endpoint named by its origin alone, as a discovery error tells it:
/// a key some providers take in the path or query stays out of the message.
pub(crate) fn endpoint_origin(url: &reqwest::Url) -> String {
    url.origin().ascii_serialization()
}

#[cfg(test)]
mod tests {
    mod bundle_tests;
    use crate::secret::CreateSecretRequest;
    use crate::test_support::SwageHomeGuard;
    use swage_core::ScopeLocation;
    use swage_storage::store::SecretStore;

    /// Whatever protocol's reader gave them, models with a blank id name
    /// nothing: they are left out, and a listing of nothing but such models
    /// is refused rather than read as a listing of none.
    #[test]
    fn a_listing_whose_models_have_blank_ids_names_none() {
        let model = |id: &str| super::DiscoveredModel {
            id: id.to_owned(),
            listed: super::ListedCapabilities::default(),
        };
        let named = super::named_models(vec![model(""), model("kept"), model("  ")]).unwrap();
        assert_eq!(
            named
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["kept"]
        );
        assert!(super::named_models(vec![model(""), model(" ")]).is_err());
        assert!(super::named_models(Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn settings_project_effort_levels_from_the_serving_protocol_and_catalogue() {
        use swage_config::{ModelEndpointConfig, Protocol, ProviderEndpointConfig, ResolvedConfig};
        use swage_core::{Effort, EffortCapability};

        let mut config = ResolvedConfig::default();
        config.providers.entries.insert(
            "provider".into(),
            ProviderEndpointConfig {
                protocol: Protocol::OpenAiResponses,
                ..Default::default()
            },
        );
        for (key, model_id, effort) in [
            ("gpt", "gpt-6.2-sol", None),
            ("plain", "plain-model", None),
            (
                "declared",
                "custom-model",
                Some(EffortCapability::Levels {
                    levels: vec![Effort::High, Effort::Low],
                    can_disable: false,
                }),
            ),
        ] {
            let mut entry = ModelEndpointConfig {
                provider_id: "provider".into(),
                model_id: model_id.into(),
                ..Default::default()
            };
            entry.capabilities.effort = effort;
            config.models.entries.insert(key.into(), entry);
        }

        let settings = settings_from_config(config, uuid::Uuid::nil(), false, false).unwrap();
        assert_eq!(
            settings.model_effort_choices["gpt"].levels,
            [
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::Xhigh,
                Effort::Max,
            ]
        );
        assert_eq!(
            settings.model_effort_choices["declared"].levels,
            [Effort::Low, Effort::High]
        );
        assert!(settings.model_effort_choices["plain"].levels.is_empty());
        assert!(settings.models["gpt"].capabilities.effort.is_none());
        assert!(
            !install_snapshot(&settings, false)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("model_effort_choices")
        );
    }

    #[test]
    fn provider_capabilities_answer_draft_rows_as_a_turn_would_serve_them() {
        use swage_core::{Effort, EffortCapability};
        use swage_protocol::client::settings::{ModelCapabilitiesDraft, ProviderProtocol};

        let row = |model_id: &str, effort: Option<EffortCapability>| ModelCapabilitiesDraft {
            api: None,
            model_id: model_id.into(),
            effort,
            effort_parameters: None,
            listed_effort: None,
            listed_effort_parameters: None,
            listed_default_effort: None,
        };
        let budget = EffortCapability::Budget {
            min_tokens: 128,
            max_tokens: 4096,
            can_disable: false,
        };
        let anthropic = describe_provider_capabilities(ProviderCapabilitiesRequest {
            protocol: ProviderProtocol::Anthropic,
            models: [
                ("added".to_string(), row("claude-opus-5-5", None)),
                (
                    "budgeted".to_string(),
                    row("claude-opus-5-5", Some(budget.clone())),
                ),
            ]
            .into(),
        })
        .unwrap();
        assert!(anthropic.sends_earlier_reasoning);
        assert_eq!(
            anthropic.effort_choices["added"].levels,
            [
                Effort::Low,
                Effort::Medium,
                Effort::High,
                Effort::Xhigh,
                Effort::Max
            ]
        );
        assert!(anthropic.effort_choices["budgeted"].levels.is_empty());

        let plugin = describe_provider_capabilities(ProviderCapabilitiesRequest {
            protocol: ProviderProtocol::Plugin,
            models: [
                ("declared".to_string(), row("claude-opus-5-5", Some(budget))),
                ("undeclared".to_string(), row("claude-opus-5-5", None)),
            ]
            .into(),
        })
        .unwrap();
        assert!(!plugin.sends_earlier_reasoning);
        // A plugin's adapter is handed the resolved control whatever its
        // shape, and documents none of its own.
        assert!(
            plugin.effort_choices["declared"]
                .levels
                .contains(&Effort::Xhigh)
        );
        assert!(plugin.effort_choices["undeclared"].levels.is_empty());

        // A row that sets neither reasoning answer takes its protocol's,
        // and the page is told what each rests on.
        let (accepts, accepts_grounds) =
            swage_config::Protocol::Anthropic.accepts_supplied_reasoning();
        assert_eq!(anthropic.accepts_supplied_reasoning.answer, accepts);
        assert_eq!(
            anthropic.accepts_supplied_reasoning.grounds,
            accepts_grounds
        );
        let (drops, drops_grounds) = swage_config::Protocol::Plugin.drops_earlier_reasoning();
        assert_eq!(plugin.drops_earlier_reasoning.answer, drops);
        assert_eq!(plugin.drops_earlier_reasoning.grounds, drops_grounds);
        // Whether a change of effort costs the cache is answered per row:
        // a Claude model relayed by OpenRouter reads Anthropic's cache.
        assert!(anthropic.effort_change_costs_cache["added"].answer);
        let routed = describe_provider_capabilities(ProviderCapabilitiesRequest {
            protocol: ProviderProtocol::OpenRouter,
            models: [
                (
                    "claude".to_string(),
                    row("anthropic/claude-sonnet-5-5", None),
                ),
                ("gpt".to_string(), row("openai/gpt-5.5", None)),
            ]
            .into(),
        })
        .unwrap();
        assert!(routed.effort_change_costs_cache["claude"].answer);
        assert!(routed.effort_choices["claude"].change_costs_cache);
        assert!(!routed.effort_change_costs_cache["gpt"].answer);
        assert_eq!(
            routed.effort_change_costs_cache["gpt"].grounds,
            swage_config::Protocol::OpenRouter
                .effort_change_costs_cache("openai/gpt-5.5")
                .1
        );

        let chat = describe_provider_capabilities(ProviderCapabilitiesRequest {
            protocol: ProviderProtocol::OpenAi,
            models: std::collections::BTreeMap::new(),
        })
        .unwrap();
        assert!(chat.accepts_supplied_reasoning.answer);
        assert!(!anthropic.accepts_supplied_reasoning.answer);

        // Whether a row may read images is bounded by the adapter, and a row
        // that sets nothing takes the protocol's answer.
        assert!(chat.carries_images && chat.reads_images.answer);
        assert!(!plugin.carries_images && !plugin.reads_images.answer);
        assert_eq!(
            plugin.reads_images.grounds,
            swage_config::Protocol::Plugin.reads_images().1
        );
        assert!(chat.supports_tools.answer);
        assert!(chat.carries_effort_parameters && !anthropic.carries_effort_parameters);

        // A row's listed effort control is served where the row declares
        // none: a switch, over Chat Completions, with the field it goes in.
        let switch_field = swage_protocol::client::settings::EffortParameters {
            level: None,
            switch: Some(swage_protocol::client::settings::RequestParameter {
                key: "enable_thinking".into(),
                placement: swage_protocol::client::settings::ParameterPlacement::ChatTemplateKwargs,
            }),
            off_level: None,
        };
        let listed = ModelCapabilitiesDraft {
            listed_effort: Some(EffortCapability::Switch),
            listed_effort_parameters: Some(switch_field),
            ..row("local", None)
        };
        let served = |protocol| {
            describe_provider_capabilities(ProviderCapabilitiesRequest {
                protocol,
                models: [("listed".to_string(), listed.clone())].into(),
            })
            .unwrap()
            .effort_choices["listed"]
                .clone()
        };
        // A switch is offered as off and the level that spells on.
        assert_eq!(
            served(ProviderProtocol::OpenAi),
            EffortCapability::Switch.choices()
        );
        assert_eq!(
            served(ProviderProtocol::OpenAiResponses),
            swage_core::EffortChoices::default()
        );

        // A listing that says only that reasoning starts on gives that as
        // the switch's position: it is the row's listed default where the
        // switch serves the model, and none where documented levels do.
        let starts_on = |model_id: &str| ModelCapabilitiesDraft {
            listed_effort: Some(EffortCapability::Switch),
            listed_default_effort: Some(swage_core::Effort::SWITCH_ON),
            ..row(model_id, None)
        };
        let listed_default = |model_id: &str| {
            describe_provider_capabilities(ProviderCapabilitiesRequest {
                protocol: ProviderProtocol::OpenRouter,
                models: [("row".to_string(), starts_on(model_id))].into(),
            })
            .unwrap()
            .effort_choices["row"]
                .listed_default
        };
        assert_eq!(
            listed_default("glm-4.6"),
            Some(swage_core::Effort::SWITCH_ON)
        );
        assert_eq!(listed_default("gpt-5"), None);
    }

    #[tokio::test]
    async fn model_discovery_queries_anthropic_pages_with_native_authentication() {
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        // A turn sends to `<base>/v1/messages`, so the listing is `<base>/v1/models`.
        let base_url = format!("http://{}/prefix", listener.local_addr().unwrap());
        let endpoint = axum::Router::new().route(
            "/prefix/v1/models",
            axum::routing::get(
                |headers: axum::http::HeaderMap,
                 axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>| async move {
                    assert_eq!(headers["x-api-key"], "fixture-key");
                    assert_eq!(headers["anthropic-version"], "2023-06-01");
                    assert!(!headers.contains_key("authorization"));
                    axum::Json(match query.get("after_id").map(String::as_str) {
                        None => json!({
                            "data": [
                                {"id": "first", "display_name": " First Claude "},
                                {"id": "unnamed", "display_name": "  "}
                            ],
                            "has_more": true,
                            "last_id": "first"
                        }),
                        Some("first") => json!({
                            "data": [{
                                "id": "second", "display_name": "Second Claude",
                                "swage": {"context_window": 8192, "supports_tools": false}
                            }],
                            "has_more": false,
                            "last_id": "second"
                        }),
                        Some(cursor) => panic!("unexpected cursor: {cursor}"),
                    })
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let draft = serde_json::from_value(json!({
            "protocol": "anthropic", "base_url": base_url, "api_key": "fixture-key"
        }))
        .unwrap();

        let response = discover_models(&state, "draft".into(), Some("SECOND".into()), Some(draft))
            .await
            .unwrap();
        assert_eq!(response.models.len(), 1);
        assert_eq!(response.models[0].id, "second");
        assert_eq!(
            response.models[0].listed.name.as_deref(),
            Some("Second Claude")
        );
        assert_eq!(response.models[0].listed.context_window, Some(8192));
        assert_eq!(response.models[0].listed.supports_tools, Some(false));
        let unfiltered = discover_models(
            &state,
            "draft".into(),
            None,
            Some(
                serde_json::from_value(json!({
                    "protocol": "anthropic", "base_url": base_url, "api_key": "fixture-key"
                }))
                .unwrap(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(
            unfiltered.models[0].listed.name.as_deref(),
            Some("First Claude")
        );
        assert_eq!(unfiltered.models[1].id, "unnamed");
        assert_eq!(unfiltered.models[1].listed.name, None);
        server.abort();
    }

    #[tokio::test]
    async fn model_discovery_queries_the_draft_openai_endpoint() {
        use std::sync::Arc;
        use swage_protocol::client::settings::ProviderProtocol;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let endpoint = axum::Router::new().route(
            "/v1/models",
            axum::routing::get(|| async {
                axum::Json(serde_json::json!({
                    "data": [{"id": "live-model", "name": "Live Model", "context_length": 8192}]
                }))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });

        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let draft = SaveProviderSettings {
            protocol: ProviderProtocol::OpenAiResponses,
            base_url: Some(base_url),
            display_name: None,
            worker_staleness_threshold_ms: None,
            api_key_secret_ref: None,
            api_key_env: None,
            api_key: None,
            command: None,
            adapter: None,
            state_dir: None,
            program_setup: None,
            plaintext_credentials: None,
            api: None,
        };

        let response = discover_models(&state, "draft".into(), Some("LIVE".into()), Some(draft))
            .await
            .unwrap();
        assert_eq!(response.models.len(), 1);
        assert_eq!(response.models[0].id, "live-model");
        assert_eq!(
            response.models[0].listed.name.as_deref(),
            Some("Live Model")
        );
        assert_eq!(response.models[0].listed.context_window, Some(8192));
        server.abort();
    }

    /// A failed listing names the endpoint by its origin, so a key carried
    /// in the Base URL's path stays out of the message, and leaves the
    /// endpoint's own reply out of it.
    #[tokio::test]
    async fn a_failed_discovery_names_the_endpoint_by_its_origin() {
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let endpoint = axum::Router::new().fallback(|| async {
            (
                axum::http::StatusCode::UNAUTHORIZED,
                "secret-echo in the reply",
            )
        });
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        for protocol in ["openai", "openai-responses", "openrouter", "anthropic"] {
            let draft = serde_json::from_value(json!({
                "protocol": protocol, "base_url": format!("{origin}/key-in-path/v1")
            }))
            .unwrap();
            let refusal = discover_models(&state, "draft".into(), None, Some(draft))
                .await
                .unwrap_err();
            assert_eq!(
                refusal.code(),
                swage_protocol::client::error::ErrorCode::ProviderRefusedKey,
                "a listing answered as not authorised is told apart as a refused key"
            );
            let message = refusal.to_string();
            assert!(
                message.contains(&format!("{origin} did not give its list of models")),
                "{message}"
            );
            assert!(message.contains("HTTP 401"), "{message}");
            assert!(!message.contains("key-in-path"), "{message}");
            assert!(!message.contains("secret-echo"), "{message}");
        }
        server.abort();
    }

    /// Google answers a key it does not know with HTTP 400, at its own
    /// address and where it speaks OpenAI's protocol, and says in the reply
    /// that the key is what is wrong. That is told apart as a refused key;
    /// another HTTP 400 is a listing that failed.
    #[tokio::test]
    async fn a_key_refused_with_http_400_is_told_apart_by_what_the_reply_says() {
        use std::sync::Arc;

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let bad_request = |body: serde_json::Value| async move {
            (axum::http::StatusCode::BAD_REQUEST, axum::Json(body))
        };
        // The replies Google gave a made-up key on 2026-12-25.
        let endpoint = axum::Router::new()
            .route(
                "/google/v1beta/models",
                axum::routing::get(move || {
                    bad_request(json!({"error": {
                        "code": 400,
                        "message": "API key not valid. Please pass a valid API key.",
                        "status": "INVALID_ARGUMENT",
                        "details": [{
                            "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                            "reason": "API_KEY_INVALID",
                            "domain": "googleapis.com"
                        }]
                    }}))
                }),
            )
            .route(
                "/google-as-openai/models",
                axum::routing::get(move || {
                    bad_request(json!({"error": {
                        "code": 400,
                        "message": "Please pass a valid API key",
                        "status": "INVALID_ARGUMENT"
                    }}))
                }),
            )
            .route(
                "/other/models",
                axum::routing::get(move || {
                    bad_request(json!({"error": {
                        "code": 400,
                        "message": "pageSize must be positive",
                        "status": "INVALID_ARGUMENT"
                    }}))
                }),
            );
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let code_for = async |protocol: &str, path: &str| {
            let draft = serde_json::from_value(json!({
                "protocol": protocol, "base_url": format!("{origin}/{path}"), "api_key": "made-up"
            }))
            .unwrap();
            let refusal = discover_models(&state, "draft".into(), None, Some(draft))
                .await
                .unwrap_err();
            assert!(!refusal.to_string().contains("API key"), "{refusal}");
            assert!(refusal.to_string().contains("HTTP 400"), "{refusal}");
            refusal.code()
        };
        use swage_protocol::client::error::ErrorCode;
        assert_eq!(
            code_for("google", "google").await,
            ErrorCode::ProviderRefusedKey
        );
        assert_eq!(
            code_for("openai", "google-as-openai").await,
            ErrorCode::ProviderRefusedKey
        );
        assert_ne!(
            code_for("openai", "other").await,
            ErrorCode::ProviderRefusedKey
        );
        server.abort();
    }

    /// OpenRouter lists its models for any key, so the key is asked about
    /// where OpenRouter describes one: a key refused there is a refused
    /// key, and an address without that path leaves the listing as read.
    #[tokio::test]
    async fn a_key_openrouter_does_not_take_is_refused_though_its_models_are_listed() {
        use std::sync::{Arc, Mutex};

        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let listing = |asked: Arc<Mutex<Vec<String>>>, path: &'static str| {
            axum::routing::get(move || {
                asked.lock().unwrap().push(path.to_owned());
                async { axum::Json(json!({"data": [{"id": "vendor/model"}]})) }
            })
        };
        let key_asked = Arc::clone(&asked);
        let endpoint = axum::Router::new()
            .route(
                "/known/models",
                listing(Arc::clone(&asked), "/known/models"),
            )
            .route(
                "/known/key",
                axum::routing::get(move |headers: axum::http::HeaderMap| {
                    key_asked.lock().unwrap().push("/known/key".to_owned());
                    async move {
                        use axum::http::StatusCode;
                        match headers
                            .get("authorization")
                            .and_then(|key| key.to_str().ok())
                        {
                            Some("Bearer the-right-key") => (StatusCode::OK, r#"{"data":{}}"#),
                            Some("Bearer expired") => {
                                (StatusCode::OK, r#"{"type":"authentication_error"}"#)
                            }
                            Some("Bearer invalid") => (
                                StatusCode::BAD_REQUEST,
                                r#"{"error":{"code":"invalid_api_key"}}"#,
                            ),
                            _ => (StatusCode::UNAUTHORIZED, "secret-echo"),
                        }
                    }
                }),
            )
            .route(
                "/proxy/models",
                listing(Arc::clone(&asked), "/proxy/models"),
            );
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let read = async |protocol: &str, path: &str, key: Option<&str>| {
            let mut draft = json!({ "protocol": protocol, "base_url": format!("{origin}/{path}") });
            if let Some(key) = key {
                draft["api_key"] = json!(key);
            }
            asked.lock().unwrap().clear();
            let read = discover_models(
                &state,
                "draft".into(),
                None,
                Some(serde_json::from_value(draft).unwrap()),
            )
            .await;
            (read, asked.lock().unwrap().clone())
        };

        let (refused, _) = read("openrouter", "known", Some("a-wrong-key")).await;
        let refused = refused.unwrap_err();
        assert_eq!(
            refused.code(),
            swage_protocol::client::error::ErrorCode::ProviderRefusedKey
        );
        assert!(!refused.to_string().contains("secret-echo"), "{refused}");

        for key in ["expired", "invalid"] {
            let (refused, _) = read("openrouter", "known", Some(key)).await;
            assert_eq!(
                refused.unwrap_err().code(),
                swage_protocol::client::error::ErrorCode::ProviderRefusedKey
            );
        }

        let (taken, _) = read("openrouter", "known", Some("the-right-key")).await;
        assert_eq!(taken.unwrap().models.len(), 1);

        // No key, nothing to ask about; and another protocol's listing is
        // its own word on the key.
        let (unkeyed, paths) = read("openrouter", "known", None).await;
        assert_eq!(unkeyed.unwrap().models.len(), 1);
        assert_eq!(paths, ["/known/models"]);
        let (other, paths) = read("openai", "known", Some("a-wrong-key")).await;
        assert_eq!(other.unwrap().models.len(), 1);
        assert_eq!(paths, ["/known/models"]);

        // An address that speaks the protocol without the key's path.
        let (proxied, _) = read("openrouter", "proxy", Some("a-wrong-key")).await;
        assert_eq!(proxied.unwrap().models.len(), 1);
        server.abort();
    }

    /// Discovery takes the key a turn would send, so a provider whose
    /// environment credential is missing fails discovery as it would fail
    /// a turn, on every protocol that lists models from its endpoint.
    #[tokio::test]
    async fn discovery_fails_where_a_turn_would_have_no_key() {
        use std::sync::Arc;

        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        for protocol in ["openai", "openai-responses", "openrouter", "anthropic"] {
            let draft = serde_json::from_value(json!({
                "protocol": protocol,
                "base_url": "http://127.0.0.1:9/probe",
                "api_key_env": "SWAGE_DISCOVERY_TEST_MISSING_KEY",
            }))
            .unwrap();
            let error = discover_models(&state, "probe".into(), None, Some(draft))
                .await
                .unwrap_err();
            assert_eq!(
                error.code(),
                swage_protocol::client::error::ErrorCode::ProviderKeyUnavailable
            );
            let message = error.to_string();
            assert!(
                message.contains("SWAGE_DISCOVERY_TEST_MISSING_KEY")
                    && message.contains("No request was sent")
                    && !message.contains("refused"),
                "{protocol}: {message}"
            );
        }
    }

    /// Model discovery sends the provider's credential to its base URL, so
    /// it answers to the same plaintext policy as the provider itself: under
    /// refuse no connection is made, under warn the probe is sent and the
    /// warning recorded once.
    #[tokio::test(flavor = "multi_thread")]
    async fn model_discovery_follows_the_plaintext_credential_policy() {
        use swage_storage::store::AuditStore;

        let Some(address) = swage_provider::own_addresses::interface_addresses()
            .ok()
            .and_then(|addresses| {
                addresses.into_iter().find(
                    |address| matches!(address, std::net::IpAddr::V4(v4) if !v4.is_loopback()),
                )
            })
        else {
            eprintln!("no non-loopback interface: discovery under the policy not exercised");
            return;
        };
        let listener = tokio::net::TcpListener::bind((address, 0)).await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepted = std::sync::Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                accepted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(stream);
            }
        });

        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let draft = |policy| SaveProviderSettings {
            adapter: None,
            display_name: None,
            protocol: swage_protocol::client::settings::ProviderProtocol::OpenAi,
            worker_staleness_threshold_ms: None,
            base_url: Some(base_url.clone()),
            api_key_secret_ref: None,
            api_key_env: None,
            api_key: Some("discovery-fixture-key".into()),
            command: None,
            state_dir: None,
            program_setup: None,
            plaintext_credentials: Some(policy),
            api: None,
        };
        let events = || async {
            storage
                .list_audit_events_filtered(swage_storage::AuditEventFilter {
                    event_kind: Some(crate::provider_credential_exposure::EVENT_KIND.into()),
                    limit: 10,
                    ..Default::default()
                })
                .await
                .unwrap()
        };

        let refused = super::discover_models(
            &state,
            "lan".into(),
            None,
            Some(draft(
                swage_protocol::client::settings::PlaintextCredentialPolicy::Refuse,
            )),
        )
        .await
        .expect_err("the refuse policy sends nothing");
        assert!(
            refused.message().contains("plaintext"),
            "{}",
            refused.message()
        );
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
        let recorded = events().await;
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].metadata["decision"], "refused");

        // Credentials in the base URL travel as basic authentication.
        let mut url_credentials =
            draft(swage_protocol::client::settings::PlaintextCredentialPolicy::Refuse);
        url_credentials.api_key = None;
        url_credentials.base_url = Some(base_url.replacen("http://", "http://user:url-pw@", 1));
        let refused =
            super::discover_models(&state, "url-auth".into(), None, Some(url_credentials))
                .await
                .expect_err("credentials in the URL are refused too");
        assert!(
            refused.message().contains("plaintext"),
            "{}",
            refused.message()
        );
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(events().await.len(), 2);

        let _ = super::discover_models(
            &state,
            "lan".into(),
            None,
            Some(draft(
                swage_protocol::client::settings::PlaintextCredentialPolicy::Warn,
            )),
        )
        .await;
        assert!(connections.load(std::sync::atomic::Ordering::SeqCst) > 0);
        let recorded = events().await;
        assert_eq!(recorded.len(), 3);
        assert!(
            recorded
                .iter()
                .any(|event| event.metadata["decision"] == "warned")
        );
        assert!(recorded.iter().all(|event| {
            let kept = format!("{} {}", event.summary, event.metadata);
            !kept.contains("discovery-fixture-key") && !kept.contains("url-pw")
        }));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_context_assembly_validation_checks_known_hierarchies_before_writing() {
        use swage_storage::store::{AgentDefinitionStore, AuditStore, TopicStore};

        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage
            .create(swage_storage::NewTopic {
                name: "Assembly topic".into(),
                slug: "assembly-topic".into(),
            })
            .await
            .unwrap();
        for (id, topic_id) in [("global-agent", None), ("topic-agent", Some(topic.id))] {
            storage
                .upsert_agent_definition(swage_storage::NewAgentDefinition {
                    light_work: false,
                    id: id.into(),
                    topic_id,
                    display_name: id.into(),
                    description: String::new(),
                    instructions: String::new(),
                    model_id: None,
                    tool_permissions: None,
                    skills: vec![],
                    output_schema: None,
                    output_max_retries: None,
                })
                .await
                .unwrap();
        }
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        save_settings(&state, succession_settings_request(None))
            .await
            .unwrap();
        let path = home.path().join("config.toml");
        let prior_config = std::fs::read_to_string(&path).unwrap();
        let prior_events = storage.list_audit_events().await.unwrap().len();
        let request = succession_settings_request(Some(json!({
            "assembly": "missing-assembly", "timeout": 5
        })));
        let error = save_settings(&state, request.clone())
            .await
            .expect_err("an unknown context assembly must be refused before writing");
        assert_eq!(
            error.code(),
            swage_protocol::client::error::ErrorCode::ValidationError
        );
        assert!(error.message().contains("missing-assembly"), "{error:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), prior_config);
        assert_eq!(state.active_config().runtime.context.assembly, "default");
        assert_eq!(
            storage.list_audit_events().await.unwrap().len(),
            prior_events
        );

        // The same name becomes valid through each real hierarchy in turn.
        // No case relies on a previous case's assembly file remaining behind.
        for directory in [
            home.path().to_path_buf(),
            topic.location().data_dir(home.path()),
            ScopeLocation::General.agent_dir(home.path(), "global-agent"),
            topic.location().agent_dir(home.path(), "topic-agent"),
            topic.location().agent_dir(home.path(), "global-agent"),
            ScopeLocation::General.agent_dir(home.path(), "gateway"),
        ] {
            let assemblies = directory.join("assemblies");
            std::fs::create_dir_all(&assemblies).unwrap();
            let assembly = assemblies.join("missing-assembly.js");
            std::fs::write(&assembly, "export default function () { return []; }").unwrap();
            let saved = save_settings(&state, request.clone())
                .await
                .unwrap_or_else(|error| {
                    panic!("assembly under {}: {error:?}", directory.display())
                });
            assert_eq!(saved.runtime.context.assembly, "missing-assembly");
            assert!(!saved.restart_required);
            std::fs::remove_file(assembly).unwrap();
        }
        // Once the file disappears, even a previously saved name is refused.
        let error = save_settings(&state, request)
            .await
            .expect_err("removed assembly");
        assert!(error.message().contains("missing-assembly"));
    }

    fn state_from_file(home: &SwageHomeGuard, text: &str) -> AppState {
        std::fs::write(global_config_path(home.path()), text).unwrap();
        let config = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_rules_keep_a_bundle_named_for_approval() {
        let home = SwageHomeGuard::new();
        let text = "[tools]\nrequire_approval = ['review']\n[tools.bundles]\nreview = ['shell']\n";
        let state = state_from_file(&home, text);
        let mut request = succession_settings_request(None);
        let mut tools = state.active_config().runtime.tools;
        tools.permissions.bundles.remove("review");
        request.runtime.tools = Some(tools_save(tools));
        let error = save_settings(&state, request)
            .await
            .expect_err("the approval would be lost");
        assert!(error.message().contains("review"), "{error:?}");
        assert_eq!(
            std::fs::read_to_string(global_config_path(home.path())).unwrap(),
            text
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_rules_keep_a_bundle_another_scope_names_for_approval() {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, "[tools.bundles]\nreview = ['shell']\n");
        let topic = home.path().join("topics/orchard");
        std::fs::create_dir_all(&topic).unwrap();
        std::fs::write(
            topic.join("config.toml"),
            "[tools]\nrequire_approval = ['review']\n",
        )
        .unwrap();
        let mut request = succession_settings_request(None);
        let mut tools = state.active_config().runtime.tools;
        tools.permissions.bundles.remove("review");
        request.runtime.tools = Some(tools_save(tools));
        let error = save_settings(&state, request)
            .await
            .expect_err("the topic's approval would be lost");
        assert!(error.message().contains("review"), "{error:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_rules_load_bad_patterns_but_refuse_new_ones() {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, "[tools]\ndeny = ['[']\n");
        let mut request = succession_settings_request(None);
        let mut tools = state.active_config().runtime.tools;
        tools.permissions.deny.push("browser_**".into());
        request.runtime.tools = Some(tools_save(tools));
        let error = save_settings(&state, request)
            .await
            .expect_err("invalid pattern");
        assert!(error.message().contains("browser_**"), "{error:?}");
    }

    fn succession_settings_request(context: Option<serde_json::Value>) -> SaveSettingsRequest {
        let mut value = serde_json::json!({
            "default_provider": "local",
            "providers": {"local": {
                "protocol": "openai", "base_url": "http://127.0.0.1:65535/v1",
                "api_key_secret_ref": null, "api_key_env": null
            }},
            "default_model": "kept",
            "models": {"kept": {
                "provider_id": "local", "model_id": "kept-wire", "aliases": [],
                "context_window": null, "generation_preset": null
            }}
        });
        if let Some(context) = context {
            value["context"] = context;
        }
        serde_json::from_value(value).expect("settings request")
    }

    /// A key pasted for a provider is listed, wherever saved credentials
    /// are, under a name a person would give it and with a line saying what
    /// it is, both taken from the provider as its page names it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_pasted_key_is_stored_under_its_providers_name() {
        let home = SwageHomeGuard::new();
        let _key = crate::secret::tests::with_secret_env().await;
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let mut request = succession_settings_request(None);
        let provider = request.providers.get_mut("local").unwrap();
        provider.display_name = Some("Homelab proxy".into());
        provider.api_key = Some("a-pasted-key".into());
        let mut unnamed = provider.clone();
        unnamed.display_name = None;
        request.providers.insert("bare".into(), unnamed);

        let saved = save_settings(&state, request).await.unwrap();
        let listed = state.secret_manager.list_secrets().await.unwrap().secrets;
        let key_of = |provider: &str| {
            let reference = saved.providers[provider]
                .api_key_secret_ref
                .as_deref()
                .expect("a pasted key becomes the saved key the provider names");
            listed
                .iter()
                .find(|secret| secret.reference == reference)
                .expect("the saved key is listed")
        };
        let named = key_of("local");
        assert_eq!(named.name, "Homelab proxy API key");
        assert_eq!(
            named.metadata["description"],
            "The key Swage sends to Homelab proxy to run its models."
        );
        assert_eq!(named.metadata["provider_id"], "local");
        // A provider with no name of its own goes by its id.
        assert_eq!(key_of("bare").name, "bare API key");
    }

    /// A key pasted for a provider replaces the stored key it names only
    /// while no other provider names that key too: one two providers share
    /// is left as it is for the other, and the pasted key becomes the first
    /// provider's own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_pasted_for_one_provider_leaves_the_key_another_shares() {
        let home = SwageHomeGuard::new();
        let _key = crate::secret::tests::with_secret_env().await;
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        // What the two providers name, and what `local` pastes, in a save.
        let saving = |local: Option<&str>, other: Option<&str>, pasted: Option<&str>| {
            let mut request = succession_settings_request(None);
            let provider = request.providers.get_mut("local").unwrap();
            provider.api_key_secret_ref = local.map(str::to_owned);
            let mut second = provider.clone();
            second.api_key_secret_ref = other.map(str::to_owned);
            request.providers.insert("other".into(), second);
            request.providers.get_mut("local").unwrap().api_key = pasted.map(str::to_owned);
            request
        };
        let key_named = |saved: &SettingsResponse, provider: &str| {
            saved.providers[provider]
                .api_key_secret_ref
                .clone()
                .expect("the provider names a saved key")
        };
        let stored = async |reference: &str| {
            let listed = state.secret_manager.list_secrets().await.unwrap().secrets;
            listed
                .into_iter()
                .find(|secret| secret.reference == reference)
                .expect("the saved key is listed")
        };

        let first = save_settings(&state, saving(None, None, Some("the-first-key")))
            .await
            .unwrap();
        let shared = key_named(&first, "local");
        let shared_before = stored(&shared).await.updated_at;

        // Alone on its key, a provider's pasted key replaces it in place.
        let alone = save_settings(&state, saving(Some(&shared), None, Some("the-second-key")))
            .await
            .unwrap();
        assert_eq!(key_named(&alone, "local"), shared);
        let shared_replaced = stored(&shared).await.updated_at;
        assert_ne!(shared_replaced, shared_before);

        // Another file begins using the key after rotation was planned.
        let path = global_config_path(home.path());
        let original = std::fs::read_to_string(&path).unwrap();
        let (reached, resume) = config_write_pause::before_write(path.clone());
        let mut request = saving(Some(&shared), None, Some("replacement"));
        request.providers.get_mut("local").unwrap().display_name = Some("Mine".into());
        let waiting = tokio::spawn({
            let state = state.clone();
            async move { save_settings(&state, request).await }
        });
        reached.await.unwrap();
        let scope = home.path().join("topics/orchard/config.toml");
        std::fs::create_dir_all(scope.parent().unwrap()).unwrap();
        std::fs::write(&scope, format!("[providers.entries.another]\nprotocol = 'openai'\nbase_url = 'https://elsewhere.test'\napi_key_secret_ref = '{shared}'\n")).unwrap();
        resume.send(()).unwrap();
        let refused = waiting.await.unwrap().unwrap_err();
        assert!(refused.message().contains("share the key"), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(stored(&shared).await.updated_at, shared_replaced);
        std::fs::remove_file(scope).unwrap();

        // Shared with another provider, the key stays as it is for that
        // one, and the pasted key is stored as the first provider's own.
        let apart = save_settings(
            &state,
            saving(Some(&shared), Some(&shared), Some("the-third-key")),
        )
        .await
        .unwrap();
        assert_eq!(key_named(&apart, "other"), shared);
        assert_ne!(key_named(&apart, "local"), shared);
        assert_eq!(stored(&shared).await.updated_at, shared_replaced);
        assert_eq!(
            stored(&key_named(&apart, "local")).await.metadata["provider_id"],
            "local"
        );

        // Even as the sole user of a borrowed key, a provider cannot rotate it.
        let mut borrowed = saving(None, Some(&shared), None);
        borrowed.providers.get_mut("other").unwrap().api_key = Some("another-key".into());
        let saved = save_settings(&state, borrowed).await.unwrap();
        assert_ne!(key_named(&saved, "other"), shared);
        assert_eq!(stored(&shared).await.updated_at, shared_replaced);
    }

    const CATALOGUE: &str = r#"
[providers.entries.local]
protocol = "openai"
[providers.entries.spare]
protocol = "openai"
[models]
default = "first"
[models.entries.first]
provider_id = "local"
model_id = "one"
[models.entries.second]
provider_id = "local"
model_id = "two"
"#;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_keeps_the_default_rows_effective_id_when_the_default_or_id_changes() {
        for change_default in [true, false] {
            let home = SwageHomeGuard::new();
            let state = state_from_file(
                &home,
                &CATALOGUE.replace("[models]", "[models]\ndefault_model_id = 'override'"),
            );
            let mut request = saved_document(&load_settings(&state).await.unwrap());
            assert_eq!(request.models["first"].model_id, "override");
            if change_default {
                request.default_model = "second".into();
            } else {
                request.models.get_mut("first").unwrap().model_id = "edited".into();
            }
            let saved = save_settings(&state, request).await.unwrap();
            let loaded = swage_config::load_running_config_from(home.path()).unwrap();
            assert_eq!(loaded.models.default, saved.default_model);
            for key in ["first", "second"] {
                assert_eq!(
                    loaded.models.entries[key].model_id,
                    saved.models[key].model_id
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_checks_pending_aliases_and_keys_but_allows_existing_shared_names() {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, CATALOGUE);
        let path = global_config_path(home.path());
        let pending = format!(
            "{CATALOGUE}\naliases = ['mine', 'first']\n[models.entries.extra]\nprovider_id = 'local'\nmodel_id = 'three'\n"
        );
        std::fs::write(&path, &pending).unwrap();
        let request = saved_document(&load_settings(&state).await.unwrap());
        for name in ["mine", "extra"] {
            let mut edit = request.clone();
            edit.models
                .get_mut("first")
                .unwrap()
                .aliases
                .push(name.into());
            let error = save_settings(&state, edit).await.unwrap_err();
            assert!(error.message().contains(name), "{error}");
        }
        let mut edit = request.clone();
        edit.models
            .insert("mine".into(), edit.models["first"].clone());
        let error = save_settings(&state, edit).await.unwrap_err();
        assert!(error.message().contains("mine"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), pending);
        assert!(
            state.active_config().models.entries["first"]
                .aliases
                .is_empty()
        );

        let mut edit = request;
        edit.models.get_mut("first").unwrap().context_window = Some(4096);
        save_settings(&state, edit).await.unwrap();
        let loaded = swage_config::load_running_config_from(home.path()).unwrap();
        assert_eq!(loaded.models.entries["second"].aliases, ["mine", "first"]);
        assert_eq!(loaded.models.entries["first"].context_window, Some(4096));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_checks_scoped_defaults_against_pending_provider_edits() {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, CATALOGUE);
        let path = global_config_path(home.path());
        let pending = CATALOGUE.replace(
            "[models.entries.second]\nprovider_id = \"local\"",
            "[models.entries.second]\nprovider_id = 'spare'",
        );
        std::fs::write(&path, &pending).unwrap();
        let mut request = saved_document(&load_settings(&state).await.unwrap());
        request.providers.remove("spare");
        for file in [
            "topics/orchard/config.toml",
            "general/agents/scribe/config.toml",
        ] {
            let file = home.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "[models]\ndefault = 'second'\n").unwrap();
            let error = save_settings(&state, request.clone()).await.unwrap_err();
            assert!(
                error.message().contains(&file.display().to_string()),
                "{error}"
            );
            assert!(
                state
                    .active_config()
                    .providers
                    .entries
                    .contains_key("spare")
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), pending);
            std::fs::remove_file(file).unwrap();
        }
    }

    /// Each scope checks a diagnosis model against its own rows, so choosing
    /// one can stop a scope that ran before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_diagnosis_model_a_scope_switched_off_is_refused() {
        for (field, pending) in [
            ("diagnosis_reader_model", false),
            ("diagnosis_synthesis_model", false),
            ("diagnosis_reader_model", true),
        ] {
            let home = SwageHomeGuard::new();
            let state = state_from_file(&home, CATALOGUE);
            let path = global_config_path(home.path());
            if pending {
                let waiting =
                    "\n[models.entries.extra]\nprovider_id = 'local'\nmodel_id = 'three'\n";
                std::fs::write(&path, format!("{CATALOGUE}{waiting}")).unwrap();
            }
            let held = std::fs::read_to_string(&path).unwrap();
            for file in [
                "topics/orchard/config.toml",
                "general/agents/scribe/config.toml",
            ] {
                let file = home.path().join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(
                    &file,
                    "[models.entries.second]\nprovider_id = 'local'\nmodel_id = 'two'\noffered = false\n",
                )
                .unwrap();
                let mut request = saved_document(&load_settings(&state).await.unwrap());
                let mut context = state.active_config().runtime.context;
                match field {
                    "diagnosis_reader_model" => &mut context.diagnosis_reader_model,
                    _ => &mut context.diagnosis_synthesis_model,
                }
                .replace("second".into());
                request.runtime.context = Some(context);
                let error = save_settings(&state, request).await.unwrap_err();
                assert!(
                    error.message().contains(&file.display().to_string()),
                    "{error}"
                );
                assert_eq!(std::fs::read_to_string(&path).unwrap(), held);
                std::fs::remove_file(file).unwrap();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn restart_settles_an_automatic_default_when_the_running_choice_is_absent() {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, CATALOGUE);
        let path = global_config_path(home.path());
        std::fs::write(
            &path,
            CATALOGUE
                .replace("default = \"first\"", "default = 'pending'")
                .split("[models.entries.second]")
                .next()
                .unwrap()
                .replace("entries.first", "entries.pending"),
        )
        .unwrap();
        let mut request = saved_document(&load_settings(&state).await.unwrap());
        request.default_model.clear();
        let saved = save_settings(&state, request).await.unwrap();
        assert_eq!(saved.default_model, "first");
        let loaded = swage_config::load_running_config_from(home.path()).unwrap();
        assert_eq!(loaded.models.default, "pending");
        assert!(loaded.models.default_is_automatic());
    }

    /// A name given to a model is refused where another model has it, as
    /// its key or as a name it answers to, and the refusal says which. A
    /// name of the model's own is taken, and a shared name a model already
    /// had does not stand in the way of another change.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_name_two_models_would_share_is_refused_as_it_is_set() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let mut request = succession_settings_request(None);
        let mut other = request.models["kept"].clone();
        other.model_id = "other-wire".into();
        other.aliases = vec!["Workhorse".into()];
        request.models.insert("other".into(), other);
        save_settings(&state, request.clone()).await.unwrap();

        let naming = |names: &[&str]| {
            let mut request = request.clone();
            request.models.get_mut("kept").unwrap().aliases =
                names.iter().map(|name| (*name).to_owned()).collect();
            request
        };
        let mut shadow = request.clone();
        let mut extra = shadow.models["kept"].clone();
        extra.model_id = "new-wire".into();
        shadow.models.insert("Workhorse".into(), extra);
        assert!(
            save_settings(&state, shadow)
                .await
                .unwrap_err()
                .message()
                .contains("key of another model")
        );
        let shared = save_settings(&state, naming(&["Workhorse"]))
            .await
            .unwrap_err();
        assert!(
            shared
                .message()
                .contains("'Workhorse' is a name the model 'other' already has"),
            "{}",
            shared.message()
        );
        let a_key = save_settings(&state, naming(&["other"])).await.unwrap_err();
        assert!(
            a_key
                .message()
                .contains("'other' is the key of another model"),
            "{}",
            a_key.message()
        );
        let empty = save_settings(&state, naming(&[" "])).await.unwrap_err();
        assert!(
            empty.message().contains("a model's name cannot be empty"),
            "{}",
            empty.message()
        );
        let saved = save_settings(&state, naming(&["Kept one", "k"]))
            .await
            .unwrap();
        assert_eq!(saved.models["kept"].aliases, ["Kept one", "k"]);

        // A configuration written by hand may already hold a shared name:
        // it is left for its owner to mend, and refuses no other change.
        let mut held = state.active_config().models;
        held.entries.get_mut("kept").unwrap().aliases = vec!["Workhorse".into()];
        let mut next = held.clone();
        next.entries.get_mut("other").unwrap().context_window = Some(4096);
        refuse_a_name_two_models_would_share(&held, &next)
            .expect("a shared name already held is not this change's to answer for");
        next.entries
            .get_mut("other")
            .unwrap()
            .aliases
            .push("kept".into());
        assert!(refuse_a_name_two_models_would_share(&held, &next).is_err());
    }

    /// The Light work model is saved beside the default, kept by a save
    /// that does not speak of it, and cleared by one that empties it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_light_work_model_is_saved_kept_and_cleared() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let mut request = succession_settings_request(None);
        let mut small = request.models["kept"].clone();
        small.model_id = "small-wire".into();
        request.models.insert("small".into(), small);
        request.light_model = Some("small".into());
        let saved = save_settings(&state, request.clone()).await.unwrap();
        assert_eq!(saved.light_model, "small");
        assert_eq!(state.active_config().models.light, "small");
        let path = global_config_path(home.path());
        let written: toml::Table =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(written["models"]["light"].as_str(), Some("small"));

        // A page that never read the Light work model leaves it as it is.
        request.light_model = None;
        let saved = save_settings(&state, request.clone()).await.unwrap();
        assert_eq!(saved.light_model, "small");

        // A page that read it and left it alone does not undo a change
        // saved since it read.
        let mut stale = saved_document(&saved);
        stale.model_baseline = Some(swage_protocol::client::settings::ModelCatalogueBaseline {
            key_updates: HashMap::new(),
            light_model: Some(String::new()),
            default_provider: stale.default_provider.clone(),
            providers: stale.providers.clone(),
            default_model: stale.default_model.clone(),
            default_model_automatic: false,
            models: stale.models.clone(),
            generation_presets: stale.generation_presets.clone(),
        });
        stale.light_model = Some(String::new());
        let saved = save_settings(&state, stale).await.unwrap();
        assert_eq!(saved.light_model, "small");

        let mut unknown = request.clone();
        unknown.light_model = Some("absent".into());
        let error = save_settings(&state, unknown).await.unwrap_err();
        assert!(
            error.message().contains("Light work model 'absent'"),
            "{error:?}"
        );

        request.light_model = Some(String::new());
        let saved = save_settings(&state, request).await.unwrap();
        assert_eq!(saved.light_model, "");
        let written: toml::Table =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(written["models"].get("light").is_none(), "{written:?}");
    }

    fn page_edit(initial: &SettingsResponse) -> SaveSettingsRequest {
        let mut stale = saved_document(initial);
        stale.model_baseline = Some(swage_protocol::client::settings::ModelCatalogueBaseline {
            key_updates: initial
                .providers
                .iter()
                .filter_map(|(id, provider)| Some((id.clone(), provider.key_updated_at.clone()?)))
                .collect(),
            light_model: None,
            default_provider: stale.default_provider.clone(),
            providers: stale.providers.clone(),
            default_model: stale.default_model.clone(),
            default_model_automatic: false,
            models: stale.models.clone(),
            generation_presets: stale.generation_presets.clone(),
        });
        stale
    }

    #[test]
    fn missing_and_new_catalogue_rows_ask_the_page_to_refresh() {
        let model = succession_settings_request(None).models["kept"].clone();
        let original = HashMap::from([("kept".to_owned(), model.clone())]);
        let mut changed = original.clone();
        changed.get_mut("kept").unwrap().aliases.push("mine".into());
        for (read, live) in [
            (original.clone(), HashMap::new()),
            (HashMap::new(), original),
        ] {
            let error = apply_catalogue_edits("Model", read, changed.clone(), &live).unwrap_err();
            assert_eq!(error.status(), axum::http::StatusCode::CONFLICT);
            assert!(error.message().contains("kept"));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_save_keeps_key_edits_off_a_concurrent_address_edit() {
        let home = SwageHomeGuard::new();
        let _key = crate::secret::tests::with_secret_env().await;
        let state = state_from_file(&home, "");
        let initial = save_settings(&state, succession_settings_request(None))
            .await
            .unwrap();
        let move_address = |page: &SettingsResponse| {
            let mut change = page_edit(page);
            change.providers.get_mut("local").unwrap().base_url =
                Some("https://mine.example".into());
            change
        };
        let mut page = initial;
        for key in ["first-key", "replacement-key"] {
            let stale = move_address(&page);
            let mut change = page_edit(&page);
            change.providers.get_mut("local").unwrap().api_key = Some(key.into());
            let saved = save_settings(&state, change).await.unwrap();
            if page.providers["local"].has_credential {
                assert_eq!(
                    page.providers["local"].api_key_secret_ref,
                    saved.providers["local"].api_key_secret_ref
                );
            }
            assert_ne!(
                page.providers["local"].key_updated_at,
                saved.providers["local"].key_updated_at
            );
            let path = global_config_path(home.path());
            let file = std::fs::read(&path).unwrap();
            let error = save_settings(&state, stale).await.unwrap_err();
            assert_eq!(error.status(), axum::http::StatusCode::CONFLICT);
            assert_eq!(std::fs::read(&path).unwrap(), file);
            page = saved;
        }
        let moved = save_settings(&state, move_address(&page)).await.unwrap();
        assert_eq!(
            moved.providers["local"].base_url.as_deref(),
            Some("https://mine.example")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_save_keeps_key_edits_on_disk_off_a_new_address() {
        let home = SwageHomeGuard::new();
        let config = "[providers]\ndefault = 'local'\n[providers.entries.local]\nprotocol = 'openai'\nbase_url = 'https://first.example'\n";
        let state = state_from_file(&home, config);
        let mut request = page_edit(&load_settings(&state).await.unwrap());
        request.providers.get_mut("local").unwrap().base_url = None;
        let path = global_config_path(home.path());
        let edited = format!("{config}api_key_env = 'OTHER_KEY'\n");
        std::fs::write(&path, &edited).unwrap();
        let error = save_settings(&state, request).await.unwrap_err();
        assert!(error.message().contains("config.toml differs"), "{error:?}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), edited);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_save_keeps_key_edits_off_an_address_changed_elsewhere() {
        let home = SwageHomeGuard::new();
        let state = state_from_file(&home, "");
        let mut initial = succession_settings_request(None);
        initial.models.clear();
        initial.default_model.clear();
        let initial = save_settings(&state, initial).await.unwrap();
        assert_eq!(initial.default_provider, "local");

        let mut stale = page_edit(&initial);
        let mut moved = saved_document(&initial);
        moved.providers.get_mut("local").unwrap().base_url = Some("https://other.example".into());
        let moved = save_settings(&state, moved).await.unwrap();
        let path = global_config_path(home.path());
        let file = std::fs::read(&path).unwrap();

        let mut pasted = stale.clone();
        pasted.providers.get_mut("local").unwrap().api_key = Some("made-up".into());
        let mut selected = stale.clone();
        selected
            .providers
            .get_mut("local")
            .unwrap()
            .api_key_secret_ref =
            Some("secret://managed/00000000-0000-4000-8000-000000000001".into());
        for change in [pasted, selected] {
            let error = save_settings(&state, change).await.unwrap_err();
            assert_eq!(error.status(), axum::http::StatusCode::CONFLICT);
            assert!(error.message().contains("changed elsewhere"), "{error:?}");
            assert_eq!(std::fs::read(&path).unwrap(), file);
        }
        // An unrelated edit still merges onto the new address.
        stale.providers.get_mut("local").unwrap().display_name = Some("Local".into());
        let saved = save_settings(&state, stale).await.unwrap();
        assert_eq!(
            saved.providers["local"].base_url,
            moved.providers["local"].base_url
        );
        assert!(!saved.providers["local"].has_credential);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_save_keeps_key_edits_off_an_address_changed_on_disk() {
        let home = SwageHomeGuard::new();
        let config = "[providers]\ndefault = 'local'\n[providers.entries.local]\nprotocol = 'openai'\nbase_url = 'https://first.example'\n";
        let state = state_from_file(&home, config);
        let mut request = saved_document(&load_settings(&state).await.unwrap());
        request.providers.get_mut("local").unwrap().api_key_env = Some("OTHER_KEY".into());
        let path = global_config_path(home.path());
        let edited = config.replace("first.example", "second.example");
        std::fs::write(&path, &edited).unwrap();
        let error = save_settings(&state, request).await.unwrap_err();
        assert!(error.message().contains("config.toml differs"), "{error:?}");
        assert_eq!(std::fs::read_to_string(path).unwrap(), edited);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_save_keeps_a_concurrently_added_default_provider() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let mut initial = succession_settings_request(None);
        initial.models.clear();
        initial.default_model.clear();
        let initial = save_settings(&state, initial).await.unwrap();
        assert_eq!(initial.default_provider, "local");

        let mut stale = saved_document(&initial);
        stale.model_baseline = Some(swage_protocol::client::settings::ModelCatalogueBaseline {
            key_updates: HashMap::new(),
            light_model: None,
            default_provider: stale.default_provider.clone(),
            providers: stale.providers.clone(),
            default_model: stale.default_model.clone(),
            default_model_automatic: false,
            models: stale.models.clone(),
            generation_presets: stale.generation_presets.clone(),
        });
        stale.providers.get_mut("local").unwrap().display_name = Some("Local gateway".into());

        let mut concurrent = succession_settings_request(None);
        concurrent
            .providers
            .insert("remote".into(), concurrent.providers["local"].clone());
        concurrent.models.get_mut("kept").unwrap().provider_id = "remote".into();
        concurrent.default_provider = "remote".into();
        save_settings(&state, concurrent).await.unwrap();

        let saved = save_settings(&state, stale).await.unwrap();
        assert_eq!(saved.default_provider, "remote");
        assert_eq!(saved.default_model, "kept");
        assert_eq!(saved.models["kept"].provider_id, "remote");
        assert!(saved.providers.contains_key("remote"));
        assert_eq!(
            saved.providers["local"].display_name.as_deref(),
            Some("Local gateway")
        );
    }

    /// A page that has not seen a model bound to a new generation preset
    /// elsewhere saves its own edit, and the model keeps its preset.
    #[tokio::test(flavor = "multi_thread")]
    async fn settings_save_keeps_a_generation_preset_added_elsewhere() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let initial = save_settings(&state, succession_settings_request(None))
            .await
            .unwrap();

        let mut stale = saved_document(&initial);
        stale.model_baseline = Some(swage_protocol::client::settings::ModelCatalogueBaseline {
            key_updates: HashMap::new(),
            light_model: None,
            default_provider: stale.default_provider.clone(),
            providers: stale.providers.clone(),
            default_model: stale.default_model.clone(),
            default_model_automatic: false,
            models: stale.models.clone(),
            generation_presets: stale.generation_presets.clone(),
        });
        stale.providers.get_mut("local").unwrap().display_name = Some("Local gateway".into());

        let mut elsewhere = saved_document(&initial);
        elsewhere.generation_presets.insert(
            "careful".into(),
            serde_json::from_value(json!({"max_tokens": null, "temperature": 0.2})).unwrap(),
        );
        elsewhere.models.get_mut("kept").unwrap().generation_preset = Some("careful".into());
        save_settings(&state, elsewhere).await.unwrap();

        let saved = save_settings(&state, stale).await.unwrap();
        assert_eq!(
            saved.models["kept"].generation_preset.as_deref(),
            Some("careful")
        );
        assert!(saved.generation_presets.contains_key("careful"));
        assert_eq!(
            saved.providers["local"].display_name.as_deref(),
            Some("Local gateway")
        );
    }

    /// A model's two reasoning answers, in a capabilities block that holds
    /// nothing else, are kept through a save that edits something else.
    #[tokio::test(flavor = "multi_thread")]
    async fn settings_save_keeps_a_models_reasoning_answers_through_an_unrelated_edit() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let mut request = succession_settings_request(None);
        request.models.get_mut("kept").unwrap().capabilities =
            swage_protocol::client::settings::ModelCapabilitiesConfig {
                accepts_supplied_reasoning: Some(true),
                drops_earlier_reasoning: Some(false),
                reads_images: Some(false),
                ..Default::default()
            };
        let initial = save_settings(&state, request).await.unwrap();

        let mut edit = saved_document(&initial);
        edit.providers.get_mut("local").unwrap().display_name = Some("Local gateway".into());
        let saved = save_settings(&state, edit).await.unwrap();

        let capabilities = &saved.models["kept"].capabilities;
        assert_eq!(capabilities.accepts_supplied_reasoning, Some(true));
        assert_eq!(capabilities.drops_earlier_reasoning, Some(false));
        assert_eq!(capabilities.reads_images, Some(false));
        let reloaded = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        let kept = &reloaded.models.entries["kept"].capabilities;
        assert_eq!(kept.accepts_supplied_reasoning, Some(true));
        assert_eq!(kept.drops_earlier_reasoning, Some(false));
        assert_eq!(kept.reads_images, Some(false));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_save_refuses_a_default_effort_no_request_would_carry() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let mut request = succession_settings_request(None);
        request.models.get_mut("kept").unwrap().default_effort =
            Some(swage_protocol::client::settings::Effort::High);
        let mut invalid = request.clone();
        invalid.models.get_mut("kept").unwrap().capabilities.effort = Some(
            serde_json::from_value(
                json!({"control": "levels", "levels": [], "can_disable": false}),
            )
            .unwrap(),
        );
        let refusal = save_settings(&state, invalid).await.unwrap_err();
        assert!(
            refusal.message().contains("capabilities.effort"),
            "{refusal}"
        );
        let error = save_settings(&state, request).await.unwrap_err();
        assert!(
            error
                .message()
                .contains("models.entries.kept.default_effort")
                && error.message().contains("remove the setting"),
            "{}",
            error.message()
        );
        assert!(!global_config_path(&state.config_root).exists());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn settings_save_removes_the_default_provider_when_there_are_no_models() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let mut initial = succession_settings_request(None);
        initial.models.clear();
        initial.default_model.clear();
        let initial = save_settings(&state, initial).await.unwrap();
        assert_eq!(initial.default_provider, "local");

        let mut removal = saved_document(&initial);
        removal.model_baseline = Some(swage_protocol::client::settings::ModelCatalogueBaseline {
            key_updates: HashMap::new(),
            light_model: None,
            default_provider: removal.default_provider.clone(),
            providers: removal.providers.clone(),
            default_model: removal.default_model.clone(),
            default_model_automatic: false,
            models: removal.models.clone(),
            generation_presets: removal.generation_presets.clone(),
        });
        removal.default_provider.clear();
        removal.providers.clear();
        let saved = save_settings(&state, removal).await.unwrap();
        assert!(saved.default_provider.is_empty());
        assert!(saved.providers.is_empty());
    }

    /// The configuration is written before any credential, so a key that
    /// cannot be stored leaves the rest of the save in place and names the
    /// provider whose key it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_that_cannot_be_stored_is_named_and_the_configuration_stays_saved() {
        let home = SwageHomeGuard::new();
        let _key = crate::secret::tests::with_secret_env().await;
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage.clone(),
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TEMP TRIGGER fail_key BEFORE INSERT ON secrets BEGIN SELECT RAISE(ABORT, 'injected credential failure'); END;",
                )
            })
            .await
            .unwrap();
        let mut request = succession_settings_request(None);
        request.providers.get_mut("local").unwrap().api_key = Some("fixture-key".into());
        let message = save_settings(&state, request)
            .await
            .unwrap_err()
            .message()
            .to_owned();
        assert!(
            message.starts_with("Settings saved, but the API key for local ("),
            "{message}"
        );
        let written = tokio::fs::read_to_string(home.path().join("config.toml"))
            .await
            .unwrap();
        assert!(written.contains("kept-wire"), "{written}");
        assert_eq!(state.active_config().models.default, "kept");
    }

    /// A save that names the policy sets it; one that leaves it out keeps
    /// what stands, so a page without the control cannot reset it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_providers_plaintext_policy_is_saved_when_spoken_of_and_kept_when_not() {
        use swage_protocol::client::settings::PlaintextCredentialPolicy as Wire;

        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );

        let first = save_settings(&state, succession_settings_request(None))
            .await
            .unwrap();
        assert_eq!(
            first.providers["local"].plaintext_credentials,
            Some(Wire::Warn)
        );

        let mut request = succession_settings_request(None);
        request
            .providers
            .get_mut("local")
            .unwrap()
            .plaintext_credentials = Some(Wire::Allow);
        let allowed = save_settings(&state, request).await.unwrap();
        assert_eq!(
            allowed.providers["local"].plaintext_credentials,
            Some(Wire::Allow)
        );
        assert_eq!(
            state.active_config().providers.entries["local"].plaintext_credentials,
            swage_config::PlaintextCredentialPolicy::Allow
        );

        let kept = save_settings(&state, succession_settings_request(None))
            .await
            .unwrap();
        assert_eq!(
            kept.providers["local"].plaintext_credentials,
            Some(Wire::Allow)
        );
    }

    /// The person's yes to a program running on its own setup stands until
    /// they take it back: a save that says nothing of it keeps it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_program_goes_on_using_its_own_setup_until_the_person_says_not_to() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );

        for (said, stands) in [
            (None, false),
            (Some(true), true),
            (None, true),
            (Some(false), false),
        ] {
            let mut request = succession_settings_request(None);
            request.providers.get_mut("local").unwrap().program_setup = said;
            let saved = save_settings(&state, request).await.unwrap();
            assert_eq!(saved.providers["local"].program_setup, stands, "{said:?}");
            assert_eq!(
                state.active_config().providers.entries["local"].program_setup,
                stands,
                "{said:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn provider_settings_rotate_the_reference_created_by_the_first_save() {
        let home = SwageHomeGuard::new();
        let _key = crate::secret::tests::with_secret_env().await;
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let mut request = succession_settings_request(None);
        request.providers.get_mut("local").unwrap().api_key = Some("first-fixture-key".into());
        let first = save_settings(&state, request).await.unwrap();
        let reference = first.providers["local"].api_key_secret_ref.clone().unwrap();
        assert!(reference.starts_with("secret://managed/"));
        let before = state
            .secret_manager
            .list_secrets()
            .await
            .unwrap()
            .secrets
            .remove(0);
        let mut request = succession_settings_request(None);
        let provider = request.providers.get_mut("local").unwrap();
        provider.api_key_secret_ref = Some(reference.clone());
        provider.api_key = Some("rotated-fixture-key".into());
        let result = save_settings(&state, request).await;
        assert!(
            result.is_ok(),
            "rotation of the saved reference failed: {result:?}"
        );
        assert_eq!(
            result.unwrap().providers["local"]
                .api_key_secret_ref
                .as_deref(),
            Some(reference.as_str())
        );
        let after = state
            .secret_manager
            .list_secrets()
            .await
            .unwrap()
            .secrets
            .remove(0);
        assert!(
            after.updated_at > before.updated_at,
            "rotation must advance the stored timestamp"
        );
        assert_eq!(
            state
                .secret_manager
                .resolve(&reference)
                .await
                .unwrap()
                .value,
            "rotated-fixture-key"
        );
        assert!(after.revealed_value.is_none());
        let events = state.storage.list_audit_events().await.unwrap();
        let rotation = events
            .iter()
            .find(|event| event.entity_kind == "model_provider" && event.entity_id == "local")
            .unwrap();
        let key = |side: &str| {
            rotation.metadata[side]["providers"]["local"]["api_key"]
                .as_str()
                .unwrap()
                .to_owned()
        };
        assert!(
            key("prior_state").starts_with("Stored "),
            "{}",
            key("prior_state")
        );
        assert!(
            key("new_state").starts_with("Replaced "),
            "{}",
            key("new_state")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn provider_settings_refuse_pasted_rotation_of_external_credentials() {
        let home = SwageHomeGuard::new();
        let _key = crate::secret::tests::with_secret_env().await;
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage.clone() as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let path = home.path().join("provider-key");
        std::fs::write(&path, "file-fixture-key").unwrap();
        for (backend, external, message) in [
            (
                "file",
                path.to_string_lossy().into_owned(),
                "read from its file",
            ),
            (
                "env",
                "SWAGE_EXTERNAL_PROVIDER_KEY".into(),
                "read from its environment variable",
            ),
        ] {
            let secret = state
                .secret_manager
                .create_secret(CreateSecretRequest {
                    name: format!("external-{backend}"),
                    material_kind: "provider_key".into(),
                    owner_kind: "provider".into(),
                    backend_kind: backend.into(),
                    scope_kind: "global".into(),
                    scope_id: None,
                    metadata: None,
                    value: None,
                    external_reference: Some(external),
                    details: Default::default(),
                })
                .await
                .unwrap();
            let before = storage.get_secret(secret.id).await.unwrap().unwrap();
            let mut request = succession_settings_request(None);
            let provider = request.providers.get_mut("local").unwrap();
            provider.api_key_secret_ref = Some(secret.reference.clone());
            provider.api_key = Some("ignored-pasted-key".into());
            let result = save_settings(&state, request).await;
            assert!(
                result.is_err(),
                "pasted rotation of {backend}-backed credential must be refused"
            );
            assert!(result.unwrap_err().message().contains(message));
            let after = storage.get_secret(secret.id).await.unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(after).unwrap(),
                serde_json::to_value(before).unwrap()
            );
            if backend == "file" {
                assert_eq!(
                    state
                        .secret_manager
                        .resolve(&secret.reference)
                        .await
                        .unwrap()
                        .value,
                    "file-fixture-key"
                );
            }
        }
    }

    #[tokio::test]
    async fn provider_settings_preserve_display_names_across_save_and_reload() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let mut value = serde_json::to_value(succession_settings_request(None)).unwrap();
        value["providers"]["local"]["display_name"] = json!("Homelab proxy");
        value["providers"]["local"]["api_key_env"] = json!("PROXY_KEY");
        let request = serde_json::from_value(value).unwrap();
        let saved = serde_json::to_value(save_settings(&state, request).await.unwrap()).unwrap();
        assert_eq!(saved["providers"]["local"]["display_name"], "Homelab proxy");
        let loaded = serde_json::to_value(load_settings(&state).await.unwrap()).unwrap();
        assert_eq!(
            loaded["providers"]["local"]["display_name"],
            "Homelab proxy"
        );
        assert_eq!(loaded["providers"]["local"]["api_key_env"], "PROXY_KEY");
        assert!(loaded["providers"]["local"]["api_key_secret_ref"].is_null());
        let file = tokio::fs::read_to_string(home.path().join("config.toml"))
            .await
            .unwrap();
        let config: swage_config::PartialConfig = toml::from_str(&file).unwrap();
        let encoded = serde_json::to_value(config).unwrap();
        assert_eq!(
            encoded["providers"]["entries"]["local"]["display_name"],
            "Homelab proxy"
        );
    }

    #[tokio::test]
    async fn provider_settings_serialise_catalogues_in_key_order() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let mut config = swage_config::ResolvedConfig::default();
        // Many reversed keys make iteration order observable independently of
        // whichever random seed each HashMap receives.
        for id in (0..24).rev().map(|n| format!("provider-{n:02}")) {
            config
                .providers
                .entries
                .insert(id, swage_config::ProviderEndpointConfig::default());
        }
        for id in (0..24).rev().map(|n| format!("model-{n:02}")) {
            config.models.entries.insert(
                id.clone(),
                swage_config::ModelEndpointConfig {
                    provider_id: "provider-00".into(),
                    model_id: id,
                    ..Default::default()
                },
            );
        }
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let text = serde_json::to_string(&load_settings(&state).await.unwrap()).unwrap();
        for catalogue in ["provider", "model"] {
            let positions: Vec<_> = (0..24)
                .map(|n| text.find(&format!("\"{catalogue}-{n:02}\":")).unwrap())
                .collect();
            assert!(
                positions.windows(2).all(|pair| pair[0] < pair[1]),
                "{catalogue} keys are not sorted: {text}"
            );
        }
    }

    #[tokio::test]
    async fn configuration_changes_emit_one_environment_credential_warning() {
        use swage_agent::fixtures::TraceRecorder;

        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        unsafe { std::env::set_var("SWAGE_SETTINGS_WARNING_TEST_KEY", "test-key") };

        for context_window in [Some(128_000), Some(256_000)] {
            let mut request = succession_settings_request(None);
            request.providers.get_mut("local").unwrap().api_key_env =
                Some("SWAGE_SETTINGS_WARNING_TEST_KEY".into());
            request.models.get_mut("kept").unwrap().context_window = context_window;
            let recorder = TraceRecorder::default();
            recorder
                .capture(save_settings(&state, request))
                .await
                .expect("settings save");
            assert_eq!(
                state.active_config().models.entries["kept"].context_window,
                context_window
            );
            let events = recorder.messages();
            assert_eq!(
                events
                    .iter()
                    .filter(|event| event.message().is_some_and(
                        |message| message.contains("legacy api_key_env credential resolution")
                    ))
                    .count(),
                1,
                "each configuration change must emit one provider credential warning: {events:?}"
            );
        }
        unsafe { std::env::remove_var("SWAGE_SETTINGS_WARNING_TEST_KEY") };
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn changing_only_redacted_provider_url_details_is_recorded_once() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let request = |token: &str| {
            let mut request = succession_settings_request(None);
            request.providers.get_mut("local").unwrap().base_url =
                Some(format!("https://127.0.0.1:65535/v1?token={token}"));
            request
        };
        save_settings(&state, request("fixture-original"))
            .await
            .unwrap();
        let mut signals = state.broadcast.subscribe();
        for _ in 0..2 {
            save_settings(&state, request("fixture-replacement"))
                .await
                .unwrap();
        }

        let events = state.storage.list_audit_events().await.unwrap();
        let changes: Vec<_> = events
            .iter()
            .filter(|event| event.entity_kind == "model_provider" && event.entity_id == "local")
            .collect();
        assert_eq!(changes.len(), 2, "initial save and URL change");
        let update = changes
            .iter()
            .find(|event| !event.metadata["prior_state"].is_null())
            .unwrap();
        assert_eq!(
            update.metadata["changes"],
            json!([{
                "path": ["providers", "local", "base_url"],
                "label": "Providers › local › Base URL",
                "prior": "https://127.0.0.1:65535",
                "new": "https://127.0.0.1:65535 (redacted details changed)",
            }])
        );
        assert!(
            changes
                .iter()
                .all(|event| !event.metadata.to_string().contains("fixture-"))
        );
        assert!(matches!(
            signals.try_recv(),
            Ok(swage_protocol::client::websocket::ServerEvent::SettingsChanged)
        ));
        assert!(signals.try_recv().is_err());
    }

    /// A key carried in the Base URL's path stays out of the record, and a
    /// default model moved to a new provider reads, on both providers'
    /// records, from the model it replaced to the one that replaced it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn provider_records_keep_the_path_out_and_show_a_moved_default() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        save_settings(&state, succession_settings_request(None))
            .await
            .unwrap();
        let mut moved = succession_settings_request(None);
        let mut remote = moved.providers["local"].clone();
        remote.base_url = Some("https://127.0.0.1:65535/fixture-path-key/v1".into());
        moved.providers.insert("remote".into(), remote);
        let mut fresh = moved.models["kept"].clone();
        fresh.provider_id = "remote".into();
        moved.models.insert("fresh".into(), fresh);
        moved.default_model = "fresh".into();
        moved.default_provider = "remote".into();
        save_settings(&state, moved).await.unwrap();

        // Newest first.
        let events = state.storage.list_audit_events().await.unwrap();
        let latest = |id: &str| {
            events
                .iter()
                .find(|event| event.entity_kind == "model_provider" && event.entity_id == id)
                .unwrap()
                .metadata
                .clone()
        };
        let remote = latest("remote");
        assert!(!remote.to_string().contains("fixture-path-key"), "{remote}");
        assert_eq!(
            remote["new_state"]["providers"]["remote"]["base_url"],
            "https://127.0.0.1:65535"
        );
        assert_eq!(remote["prior_state"]["default_model"], "kept");
        assert_eq!(remote["new_state"]["default_model"], "fresh");
        let local = latest("local");
        assert_eq!(local["prior_state"]["default_model"], "kept");
        assert_eq!(local["new_state"]["default_model"], "fresh");
    }

    #[tokio::test]
    async fn provider_url_updates_refuse_invalid_endpoints_without_writing_and_allow_clearing() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        save_settings(&state, succession_settings_request(None))
            .await
            .unwrap();
        let path = home.path().join("config.toml");
        let original = std::fs::read_to_string(&path).unwrap();
        for endpoint in ["not-a-url", "ftp://example.org"] {
            let mut request = succession_settings_request(None);
            request.providers.get_mut("local").unwrap().base_url = Some(endpoint.into());
            let error = save_settings(&state, request)
                .await
                .expect_err("invalid endpoint must be refused");
            assert_eq!(
                error.code(),
                swage_protocol::client::error::ErrorCode::ValidationError
            );
            assert!(
                error.message().contains("providers.local.base_url"),
                "{error:?}"
            );
            assert!(error.message().contains("http:// or https://"), "{error:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            assert_eq!(
                load_settings(&state).await.unwrap().providers["local"]
                    .base_url
                    .as_deref(),
                Some("http://127.0.0.1:65535/v1")
            );
        }
        for endpoint in [
            Some("HTTP://localhost:8317/v1"),
            Some("https://example.org/v1"),
            None,
            Some(""),
        ] {
            let mut request = succession_settings_request(None);
            request.providers.get_mut("local").unwrap().base_url = endpoint.map(str::to_string);
            save_settings(&state, request)
                .await
                .expect("valid override or provider default");
            assert_eq!(
                load_settings(&state).await.unwrap().providers["local"]
                    .base_url
                    .as_deref(),
                endpoint
            );
        }
    }

    /// A diagnosis setting written into `config.toml` by hand, naming a
    /// model the catalogue lacks, refuses no save that leaves it be: the
    /// save is judged on what it changes, and the file keeps the line.
    #[tokio::test]
    async fn a_diagnosis_setting_written_by_hand_refuses_no_save_that_leaves_it_be() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let path = home.path().join("config.toml");
        std::fs::write(&path, "[context]\ndiagnosis_reader_model = 'removed'\n")
            .expect("seed retained context");
        save_settings(&state, succession_settings_request(None))
            .await
            .expect("a save that leaves the diagnosis setting be is taken");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("diagnosis_reader_model = \"removed\""),
            "the hand-written line is kept"
        );

        // A save that names the missing model itself is refused, naming the
        // setting.
        let error = save_settings(
            &state,
            succession_settings_request(Some(serde_json::json!({
                "assembly": "default", "timeout": 5,
                "compaction_threshold": {"tokens": 1000},
                "diagnosis_reader_model": "removed"
            }))),
        )
        .await
        .expect_err("naming a model the catalogue lacks is refused");
        assert!(
            error.message().contains("diagnosis_reader_model"),
            "{error:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unchanged_save_leaves_empty_catalogue_tables_in_place() {
        let home = SwageHomeGuard::new();
        let text = "# Kept by hand\n[providers]\n[models]\n[generation]\n";
        let state = state_from_file(&home, text);
        let request = saved_document(&load_settings(&state).await.unwrap());
        save_settings(&state, request).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(global_config_path(home.path())).unwrap(),
            text
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_save_keeps_catalogue_fields_edited_by_hand_until_restart() {
        let home = SwageHomeGuard::new();
        let text = r#"
[providers.entries.local]
protocol = "openai"
base_url = "https://example.test"
[models]
default = "kept"
[models.entries.kept]
provider_id = "local"
model_id = "wire"
generation_preset = "short"
[generation.presets.short]
max_tokens = 256
"#;
        let state = state_from_file(&home, text);
        let path = global_config_path(home.path());
        let edited = text
            .replace("example.test", "edited.test")
            .replace("wire", "edited-wire")
            .replace("256", "512");
        std::fs::write(&path, &edited).unwrap();
        let mut request = saved_document(&load_settings(&state).await.unwrap());
        save_settings(&state, request.clone()).await.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), edited);
        request.providers.get_mut("local").unwrap().display_name = Some("Mine".into());
        request
            .models
            .get_mut("kept")
            .unwrap()
            .aliases
            .push("second".into());
        request
            .generation_presets
            .get_mut("short")
            .unwrap()
            .temperature = Some(0.5);
        let running = save_settings(&state, request).await.unwrap();
        assert_eq!(running.models["kept"].model_id, "wire");
        assert_eq!(running.generation_presets["short"].max_tokens, Some(256));
        assert_eq!(
            running.providers["local"].base_url.as_deref(),
            Some("https://example.test")
        );
        let loaded = swage_config::load_running_config_from(home.path()).unwrap();
        assert_eq!(
            loaded.providers.entries["local"].base_url.as_deref(),
            Some("https://edited.test")
        );
        assert_eq!(
            loaded.providers.entries["local"].display_name.as_deref(),
            Some("Mine")
        );
        assert_eq!(loaded.models.entries["kept"].model_id, "edited-wire");
        assert_eq!(loaded.models.entries["kept"].aliases, ["second"]);
        assert_eq!(loaded.generation.presets["short"].max_tokens, Some(512));
        assert_eq!(loaded.generation.presets["short"].temperature, Some(0.5));

        let mut remove = saved_document(&running);
        remove.generation_presets.clear();
        remove.models.get_mut("kept").unwrap().generation_preset = None;
        let dependent = format!(
            "{}\n[models.entries.extra]\nprovider_id = 'local'\nmodel_id = 'extra'\ngeneration_preset = 'short'\n",
            std::fs::read_to_string(&path).unwrap()
        );
        std::fs::write(&path, &dependent).unwrap();
        let error = save_settings(&state, remove).await.unwrap_err();
        assert!(error.message().contains("extra"), "{error}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), dependent);
        assert!(
            state
                .active_config()
                .generation
                .presets
                .contains_key("short")
        );
    }

    /// A save writes to `config.toml` the settings it changes and no
    /// others: a value written into the same table by hand, and not yet
    /// loaded, is neither lost to the save nor put into force by it.
    #[tokio::test]
    async fn a_save_leaves_what_was_written_by_hand_beside_the_setting_it_changes() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        save_settings(&state, succession_settings_request(None))
            .await
            .expect("the catalogue is saved");
        let path = home.path().join("config.toml");
        let original = std::fs::read_to_string(&path).unwrap();
        std::fs::write(
            &path,
            format!(
                "{original}\n[tools]\nmax_output_bytes = 5000\n\n[tools.browser]\npage_idle_secs = 20\n"
            ),
        )
        .unwrap();

        apply_settings_change(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            ChangeMadeBy::Person,
            serde_json::json!({"tools": {"shell_timeout_secs": 45}})
                .as_object()
                .unwrap()
                .clone(),
        )
        .await
        .expect("one tool setting is changed");

        let running = state.active_config().runtime.tools.clone();
        assert_eq!(running.shell_timeout_secs, 45);
        assert_eq!(
            running.max_output_bytes,
            swage_config::ToolConfig::default().max_output_bytes,
            "the value written by hand waits for a restart"
        );
        let written: toml::Value =
            toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let tools = written["tools"].as_table().unwrap();
        assert_eq!(tools["shell_timeout_secs"].as_integer(), Some(45));
        assert_eq!(tools["max_output_bytes"].as_integer(), Some(5000));
        assert_eq!(tools["browser"]["page_idle_secs"].as_integer(), Some(20));
        assert_eq!(
            tools
                .keys()
                .map(String::as_str)
                .collect::<std::collections::BTreeSet<_>>(),
            std::collections::BTreeSet::from(["browser", "max_output_bytes", "shell_timeout_secs"]),
            "no other tool setting is written: {tools:?}"
        );
        let restarted = swage_config::load_running_config_from(home.path())
            .expect("the file loads")
            .runtime
            .tools;
        assert_eq!(restarted.shell_timeout_secs, 45);
        assert_eq!(restarted.max_output_bytes, 5000);
        assert_eq!(restarted.browser.page_idle_secs, 20);
    }

    /// A page that read the settings before someone else changed them, and
    /// then saves an edit of its own, changes the setting it edited and
    /// leaves the other's change standing, in the same section and in a
    /// table within it.
    #[tokio::test]
    async fn a_page_save_keeps_what_another_changed_since_the_page_read_it() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let read = save_settings(&state, succession_settings_request(None))
            .await
            .expect("the catalogue is saved");
        let section = |settings: &SettingsResponse, name: &str| {
            let mut value = serde_json::to_value(&settings.runtime).unwrap()[name].take();
            if name == "tools" {
                value.as_object_mut().unwrap().remove("require_approval");
            }
            value
        };
        let read_tools = section(&read, "tools");
        let read_hitl = section(&read, "hitl");

        // Someone else changes three settings after the page read them.
        apply_settings_change(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            ChangeMadeBy::Person,
            serde_json::json!({
                "tools": {
                    "shell_timeout_secs": 45,
                    "deny": ["shell"],
                    "search": {"provider_type": "searxng", "base_url": "https://search.example.org"},
                },
                "hitl": {"timeout": 600},
            })
            .as_object()
            .unwrap()
            .clone(),
        )
        .await
        .expect("the other change is taken");

        // The page edits what it read: one tool setting, and the policy
        // beside the timer the other set.
        let mut edited_tools = read_tools.clone();
        edited_tools["deny"] = json!(["file_edit"]);
        edited_tools["max_identical_failures"] = serde_json::json!(5);
        edited_tools["bundles"]["mine"] = serde_json::json!(["file_read"]);
        let mut edited_hitl = read_hitl.clone();
        edited_hitl["timeout_policy"] = serde_json::json!("interrupt");
        let mut request = serde_json::to_value(saved_document(&read)).unwrap();
        request["tools"] = edited_tools;
        request["hitl"] = edited_hitl;
        request["runtime_baseline"] =
            serde_json::json!({"tools": read_tools.clone(), "hitl": read_hitl});
        let saved = save_settings(&state, serde_json::from_value(request).unwrap())
            .await
            .expect("the page's edit is saved");

        let tools = &saved.runtime.tools;
        assert_eq!(tools.max_identical_failures, 5, "the page's own edit");
        assert_eq!(tools.permissions.bundles["mine"], ["file_read"]);
        assert!(
            tools.permissions.bundles.contains_key("scheduling"),
            "a bundle the page left alone stays"
        );
        assert_eq!(tools.shell_timeout_secs, 45, "the other's change stays");
        assert_eq!(tools.permissions.deny, ["shell", "file_edit"]);
        assert_eq!(
            tools.search.as_ref().map(|search| search.base_url.as_str()),
            Some("https://search.example.org")
        );
        assert_eq!(saved.runtime.hitl.timeout, Some(600));
        assert_eq!(
            saved.runtime.hitl.timeout_policy,
            swage_core::ApprovalTimeoutPolicy::Interrupt
        );

        // Without the baseline the same request is a save of the whole
        // section, as before.
        let mut whole = serde_json::to_value(saved_document(&saved)).unwrap();
        whole["tools"] = read_tools;
        let replaced = save_settings(&state, serde_json::from_value(whole).unwrap())
            .await
            .expect("a section is taken whole");
        assert_eq!(
            replaced.runtime.tools.shell_timeout_secs,
            swage_config::ToolConfig::default().shell_timeout_secs
        );
    }

    /// The sites the browser opens without asking are changed under Security.
    /// A Tools page that was open meanwhile holds the list as it was, and its
    /// own save does not bring a removed site back.
    #[tokio::test]
    async fn a_stale_tools_page_brings_no_removed_browser_site_back() {
        use swage_protocol::client::security_settings::{
            SaveSecuritySettingsRequest, SettingsScope,
        };

        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let list = async |hosts: &[&str]| {
            crate::security_settings::save_security_settings(
                &state,
                SettingsScope::Install,
                SaveSecuritySettingsRequest {
                    browser_hosts: Some(Some(hosts.iter().map(|host| host.to_string()).collect())),
                    ..Default::default()
                },
                ConfigChangeCaller::OPERATOR_HTTP,
            )
            .await
            .expect("the security save");
        };
        save_settings(&state, succession_settings_request(None))
            .await
            .expect("the catalogue is saved");
        list(&["wiki.test", "bank.test"]).await;
        let read = load_settings(&state).await.unwrap();
        let mut read_tools = serde_json::to_value(&read.runtime).unwrap()["tools"].take();
        read_tools
            .as_object_mut()
            .unwrap()
            .remove("require_approval");

        list(&["wiki.test"]).await;

        let mut request = serde_json::to_value(saved_document(&read)).unwrap();
        request["tools"] = read_tools.clone();
        request["tools"]["max_identical_failures"] = json!(5);
        request["runtime_baseline"] = json!({ "tools": read_tools });
        let saved = save_settings(&state, serde_json::from_value(request).unwrap())
            .await
            .expect("the page's edit is saved");

        assert_eq!(saved.runtime.tools.max_identical_failures, 5);
        assert_eq!(saved.runtime.tools.browser.allow_hosts, ["wiki.test"]);
        let running = state.active_config().runtime.tools.browser.allow_hosts;
        assert_eq!(running, ["wiki.test"]);
        let kept = swage_config::load_running_config_from(home.path()).expect("the file loads");
        assert_eq!(kept.runtime.tools.browser.allow_hosts, ["wiki.test"]);
    }

    /// A yes to an address holds for the address the person was shown: a
    /// page that read an older address than the gateway now holds changes
    /// nothing, and one that read the address held is taken.
    #[tokio::test]
    async fn trusting_an_address_holds_only_for_the_address_that_was_read() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        save_settings(&state, succession_settings_request(None))
            .await
            .expect("the catalogue is saved");
        let search = |address: &str| {
            json!({"tools": {"search": {"provider_type": "searxng", "base_url": address}}})
                .as_object()
                .unwrap()
                .clone()
        };
        let address = |address: &str| {
            json!({"tools": {"search": {"base_url": address}}})
                .as_object()
                .unwrap()
                .clone()
        };
        for set in ["https://older.example.org", "https://newer.example.org"] {
            apply_settings_change(
                &state,
                ConfigChangeCaller::OPERATOR_HTTP,
                ChangeMadeBy::Person,
                search(set),
            )
            .await
            .expect("the address is set");
        }

        let stale = address("https://older.example.org");
        let refused = apply_settings_change_expecting(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            ChangeMadeBy::Person,
            stale.clone(),
            Some(stale),
        )
        .await
        .expect_err("the address read is no longer the one held");
        assert!(
            refused.message().contains("tools.search.base_url"),
            "{refused}"
        );
        let held = load_settings(&state).await.unwrap();
        assert_eq!(
            held.runtime.tools.search.as_ref().unwrap().base_url,
            "https://newer.example.org",
            "the older address is not put back"
        );

        let shown = address("https://newer.example.org");
        let trusted = apply_settings_change_expecting(
            &state,
            ConfigChangeCaller::OPERATOR_HTTP,
            ChangeMadeBy::Person,
            shown.clone(),
            Some(shown),
        )
        .await
        .expect("the address shown is the one held");
        assert_eq!(
            trusted.runtime.tools.search.as_ref().unwrap().base_url,
            "https://newer.example.org"
        );
    }

    #[test]
    fn what_a_change_was_made_for_is_compared_setting_by_setting() {
        let document = json!({"tools": {"search": {"base_url": "https://a.example"}, "deny": []}});
        let read = |value: Value| value.as_object().unwrap().clone();
        assert_eq!(
            held_otherwise(
                &document,
                &read(json!({"tools": {"search": {"base_url": "https://a.example"}}}))
            ),
            None
        );
        assert_eq!(
            held_otherwise(
                &document,
                &read(json!({"tools": {"search": {"base_url": "https://b.example"}}}))
            ),
            Some(vec![
                "tools".to_owned(),
                "search".to_owned(),
                "base_url".to_owned()
            ])
        );
        assert_eq!(
            held_otherwise(
                &document,
                &read(json!({"providers": {"gone": {"base_url": "https://a.example"}}}))
            ),
            Some(vec![
                "providers".to_owned(),
                "gone".to_owned(),
                "base_url".to_owned()
            ])
        );
        assert_eq!(
            held_otherwise(&document, &read(json!({"voice": null}))),
            None
        );
    }

    /// A Tools page read before a site was taken off the browser's list,
    /// under Security, saves what was changed on it and no more.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_tools_page_left_open_brings_back_no_site_removed_under_security() {
        use crate::security_settings::save_security_settings;
        use swage_protocol::client::security_settings::{
            SaveSecuritySettingsRequest, SettingsScope,
        };

        let home = SwageHomeGuard::new();
        let state = state_from_file(
            &home,
            "[tools.browser]\nallow_hosts = ['wiki.example.org', 'bank.example.org']\n",
        );
        let read = state.active_config().runtime.tools;
        let kept: SaveSecuritySettingsRequest =
            serde_json::from_value(json!({ "browser_hosts": ["wiki.example.org"] })).unwrap();
        save_security_settings(
            &state,
            SettingsScope::Install,
            kept,
            ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap();

        let mut edited = read.clone();
        edited.shell_timeout_secs += 1;
        let mut request = succession_settings_request(None);
        request.runtime_baseline =
            Some(serde_json::from_value(json!({ "tools": tools_update(read) })).unwrap());
        request.runtime.tools = Some(tools_save(edited.clone()));
        save_settings(&state, request).await.unwrap();

        let restarted = swage_config::load_running_config_from(home.path()).unwrap();
        for tools in [state.active_config().runtime.tools, restarted.runtime.tools] {
            assert_eq!(tools.browser.allow_hosts, ["wiki.example.org"]);
            assert_eq!(tools.shell_timeout_secs, edited.shell_timeout_secs);
        }
    }

    #[test]
    fn runtime_lists_keep_other_edits_in_memory_and_on_disk() {
        let browser = |hosts: &[&str]| json!({"browser":{"allow_hosts":hosts}});
        assert_eq!(
            edits_between(
                &browser(&[]),
                &browser(&["new.test"]),
                &browser(&["remote.test"])
            ),
            Some(browser(&["remote.test", "new.test"]))
        );
        let read = json!({"allow":["shell","file_read"],"bundles":{"reading":["shell"]}});
        let edited =
            json!({"allow":["file_read","file_edit"],"bundles":{"reading":["shell","file_read"]}});
        let held =
            json!({"allow":["shell","url_fetch"],"bundles":{"reading":["shell","url_fetch"]}});
        let expected = json!({"allow":["url_fetch","file_edit"],"bundles":{"reading":["shell","url_fetch","file_read"]}});
        assert_eq!(edits_between(&read, &edited, &held), Some(expected.clone()));
        let mut file: swage_config::PartialConfig =
            serde_json::from_value(json!({"tools":held})).unwrap();
        let mut before = swage_config::ResolvedConfig::default().runtime;
        before.tools.permissions.allow = vec!["shell".into(), "file_read".into()];
        before
            .tools
            .permissions
            .bundles
            .insert("reading".into(), vec!["shell".into()]);
        let mut after = before.clone();
        after.tools.permissions.allow = vec!["file_read".into(), "file_edit".into()];
        after
            .tools
            .permissions
            .bundles
            .get_mut("reading")
            .unwrap()
            .push("file_read".into());
        file.runtime.write_changes(&before, &after);
        let stored = serde_json::to_value(file).unwrap();
        assert_eq!(stored["tools"]["allow"], expected["allow"]);
        assert_eq!(stored["tools"]["bundles"], expected["bundles"]);
    }

    #[test]
    fn absent_lists_and_tables_start_from_their_declared_defaults() {
        let defaults = swage_config::ResolvedConfig::default().runtime;
        for removed in [true, false] {
            let mut before = defaults.clone();
            if removed {
                before.connections.old_servers = vec!["old.test".into()];
                before.tools.browser.allow_hosts = vec!["old.test".into()];
                before.attachments.accepted_schemes = vec!["old".into()];
                let rules = &mut before.tools.permissions;
                rules.allow = vec!["old".into()];
                rules.deny = vec!["old".into()];
                rules.bundles.insert("reading".into(), vec!["old".into()]);
                rules.bundles.insert("gone".into(), vec!["old".into()]);
                rules
                    .bundles
                    .insert("scheduling".into(), vec!["old".into()]);
            }
            let mut after = before.clone();
            after.connections.old_servers.push("new.test".into());
            after.tools.browser.allow_hosts.push("new.test".into());
            after.attachments.accepted_schemes.push("new".into());
            let rules = &mut after.tools.permissions;
            rules.allow.push("new".into());
            rules.deny.push("new".into());
            for name in ["reading", "scheduling"] {
                rules
                    .bundles
                    .entry(name.into())
                    .or_default()
                    .push("new".into());
            }
            let mut file = swage_config::PartialConfig::default();
            file.runtime.write_changes(&before, &after);
            let stored: swage_config::PartialConfig =
                toml::from_str(&toml::to_string(&file).unwrap()).unwrap();
            assert_eq!(
                stored.runtime.connections.unwrap().resolve().old_servers,
                ["new.test"]
            );
            assert_eq!(
                stored
                    .runtime
                    .attachments
                    .unwrap()
                    .resolve()
                    .accepted_schemes,
                ["https", "data", "new"]
            );
            let tools = stored.runtime.tools.unwrap().resolve();
            assert_eq!(tools.browser.allow_hosts, ["new.test"]);
            let saved = tools.permissions;
            assert_eq!(saved.allow, ["*", "new"]);
            assert_eq!(saved.deny, ["new"]);
            assert_eq!(saved.bundles["reading"], ["new"]);
            assert!(!saved.bundles.contains_key("gone"));
            assert_eq!(
                saved.bundles["scheduling"],
                ["schedule", "wake_me_later", "new"]
            );
            assert!(saved.bundles.contains_key("browsing"));
        }
    }

    #[test]
    fn context_lists_are_replaced_as_one_value() {
        let read = json!({"alternatives":["first"], "allowed_fields":["old"]});
        let edited = json!({"alternatives":["second","first"], "allowed_fields":["new"]});
        let held = json!({"alternatives":["remote"], "allowed_fields":["remote"]});
        assert_eq!(edits_between(&read, &edited, &held), Some(edited));
        let target = |entry: &str| json!({"context_transfer":{"targets":{"bundles":{"allowed_fields":[entry]}}}});
        assert_eq!(
            edits_between(&target("old"), &target("new"), &target("remote")),
            Some(target("new"))
        );
        let mut file: swage_config::PartialConfig =
            serde_json::from_value(json!({"context":{"alternatives":["remote"]}})).unwrap();
        let mut before = swage_config::ResolvedConfig::default().runtime;
        before.context.alternatives = vec!["first".into()];
        let mut after = before.clone();
        after.context.alternatives.insert(0, "second".into());
        file.runtime.write_changes(&before, &after);
        assert_eq!(
            file.runtime.context.unwrap().resolve().alternatives,
            after.context.alternatives
        );
    }

    #[test]
    fn a_page_edit_is_the_difference_from_what_the_page_read() {
        let read =
            json!({"a": 1, "table": {"kept": true, "gone": 2}, "list": [1, 2], "unset": null});
        assert_eq!(edits_between(&read, &read, &read), None);
        let edited = json!({"a": 1, "table": {"kept": true, "new": 3}, "list": [2], "unset": 7});
        assert_eq!(
            edits_between(&read, &edited, &read),
            Some(json!({"table": {"gone": null, "new": 3}, "list": [2], "unset": 7}))
        );
        assert_eq!(
            edits_between(
                &json!({"table": {"kept": true}}),
                &json!({"table": null}),
                &Value::Null
            ),
            Some(json!({"table": null}))
        );
    }

    #[tokio::test]
    async fn a_save_cannot_switch_off_a_hand_written_diagnosis_model() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let saved = save_settings(&state, succession_settings_request(None))
            .await
            .unwrap();
        let path = home.path().join("config.toml");
        let original = std::fs::read_to_string(&path).unwrap();
        let manual = format!("{original}\n[context]\ndiagnosis_reader_model = 'kept'\n");
        std::fs::write(&path, &manual).unwrap();

        let mut request = saved_document(&saved);
        request.models.get_mut("kept").unwrap().offered = false;
        let refused = save_settings(&state, request).await.unwrap_err();
        assert!(
            refused.message().contains("diagnosis_reader_model"),
            "{refused}"
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), manual);
        assert!(swage_config::load_running_config_from(home.path()).is_ok());
    }

    #[tokio::test]
    async fn valid_succession_settings_are_written_and_reload() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let context = serde_json::json!({
            "assembly": "default", "timeout": 5,
            "compaction_threshold": {"tokens": 1000},
            "diagnosis_reader_model": "kept",
            "diagnosis_synthesis_model": "kept"
        });
        save_settings(&state, succession_settings_request(Some(context)))
            .await
            .expect("valid settings save");
        let loaded = swage_config::load_resolved_config_from(
            home.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("saved config reloads");
        assert_eq!(
            loaded.runtime.context.diagnosis_reader_model.as_deref(),
            Some("kept")
        );
        assert_eq!(
            loaded.runtime.context.diagnosis_synthesis_model.as_deref(),
            Some("kept")
        );
        assert_eq!(
            loaded.runtime.context.compaction_threshold,
            Some(swage_protocol::client::settings::CompactionThresholdConfig::Tokens(1000))
        );
    }

    #[tokio::test]
    async fn invalid_succession_settings_are_rejected_before_any_config_write() {
        let home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let path = home.path().join("config.toml");
        std::fs::write(&path, "# unchanged\n").expect("seed config");
        for (context, field) in [
            (
                serde_json::json!({"assembly":"default", "timeout":5, "compaction_threshold":{"messages":0}}),
                "compaction_threshold",
            ),
            (
                serde_json::json!({"assembly":"default", "timeout":5, "diagnosis_reader_model":"absent"}),
                "diagnosis_reader_model",
            ),
            (
                serde_json::json!({"assembly":"default", "timeout":5, "diagnosis_synthesis_model":"absent"}),
                "diagnosis_synthesis_model",
            ),
        ] {
            let request: SaveSettingsRequest = serde_json::from_value(serde_json::json!({
                "default_provider":"", "providers":{}, "default_model":"", "models":{}, "context":context
            })).expect("settings request");
            let error = save_settings(&state, request)
                .await
                .expect_err("invalid context setting");
            assert!(error.message().contains(field), "{error:?}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                "# unchanged\n",
                "the rejected request must not write config.toml"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn atomic_config_write_never_exposes_partial_content() {
        let directory = tempfile::TempDir::new().expect("temporary config directory");
        let path = directory.path().join("config.toml");
        let old = format!("value = \"{}\"\n", "a".repeat(512 * 1024));
        let new = format!("value = \"{}\"\n", "b".repeat(512 * 1024));
        std::fs::write(&path, &old).expect("seed old config");

        let writer_path = path.clone();
        let writer_old = old.clone();
        let writer_new = new.clone();
        let writer = tokio::spawn(async move {
            for iteration in 0..32 {
                let body = if iteration % 2 == 0 {
                    &writer_new
                } else {
                    &writer_old
                };
                write_config_atomically(&writer_path, body)
                    .await
                    .expect("atomic config write");
                tokio::task::yield_now().await;
            }
        });

        while !writer.is_finished() {
            let observed = tokio::fs::read_to_string(&path)
                .await
                .expect("read config during replacement");
            assert!(
                observed == old || observed == new,
                "reader observed neither complete config ({} bytes)",
                observed.len()
            );
            tokio::task::yield_now().await;
        }
        writer.await.expect("writer task");

        let entries = std::fs::read_dir(directory.path())
            .expect("list config directory")
            .collect::<Result<Vec<_>, _>>()
            .expect("read config entries");
        assert_eq!(entries.len(), 1, "temporary config files should be removed");
        assert_eq!(entries[0].path(), path);
    }

    use serde_json::json;

    use super::*;

    /// A general save of `[tools]` as a client sends it: every general field,
    /// without the approval list.
    fn tools_update(tools: swage_config::ToolConfig) -> serde_json::Value {
        let mut value = serde_json::to_value(tools).unwrap();
        value.as_object_mut().unwrap().remove("require_approval");
        value
    }

    fn tools_save(
        tools: swage_config::ToolConfig,
    ) -> swage_protocol::client::settings::ToolConfigUpdate {
        serde_json::from_value(tools_update(tools)).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saving_unrelated_settings_keeps_a_disabled_python_runtime_path() {
        use axum::{
            body::{Body, to_bytes},
            http::{Request, StatusCode},
        };
        use std::sync::Arc;
        use tower::ServiceExt;

        let home = SwageHomeGuard::new();
        let missing = home.path().join("missing-python");
        std::fs::write(
            global_config_path(home.path()),
            format!("[tools.python_execute]\nenabled = false\nruntime_path = {missing:?}\n"),
        )
        .expect("write the install settings");
        let reload = || {
            swage_config::load_resolved_config_from(home.path(), &ScopeLocation::General, "default")
                .expect("the loader accepts a missing path for disabled Python")
        };
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            reload(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let router = crate::server::build_router(state);
        let read = router
            .clone()
            .oneshot(
                Request::get("/api/settings")
                    .body(Body::empty())
                    .expect("build Settings read request"),
            )
            .await
            .expect("read Settings");
        assert_eq!(read.status(), StatusCode::OK);
        let body = to_bytes(read.into_body(), usize::MAX)
            .await
            .expect("read Settings response body");
        let settings: SettingsResponse =
            serde_json::from_slice(&body).expect("decode loaded Settings");
        let mut sessions = settings.runtime.sessions;
        sessions.archive_after_days += 1;
        let update = json!({
            "providers": {}, "default_provider": "", "models": {}, "default_model": "",
            "tools": tools_update(settings.runtime.tools),
            "sessions": sessions,
        });
        let put = |body: serde_json::Value| {
            Request::put("/api/settings")
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("build Settings save request")
        };

        let mut enable_python = update.clone();
        enable_python["tools"]["python_execute"]["enabled"] = json!(true);
        let refused = router
            .clone()
            .oneshot(put(enable_python))
            .await
            .expect("send Settings save that enables Python");
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let refused = to_bytes(refused.into_body(), usize::MAX)
            .await
            .expect("read Settings validation error");
        assert!(String::from_utf8_lossy(&refused).contains("runtime_path"));

        let saved = router.oneshot(put(update)).await.expect("save Settings");
        let status = saved.status();
        let body = to_bytes(saved.into_body(), usize::MAX)
            .await
            .expect("read Settings save response");
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let reloaded = reload();
        assert_eq!(
            reloaded.runtime.sessions.archive_after_days,
            sessions.archive_after_days
        );
        let python = reloaded.runtime.tools.python_execute;
        assert!(!python.enabled);
        assert_eq!(python.runtime_path.as_deref(), missing.to_str());
    }

    #[test]
    fn search_provider_type_is_validated_at_save() {
        let mut tools = tools_update(swage_config::ToolConfig::default());
        tools["search"] = json!({"provider_type": "brave", "base_url": "http://search.invalid"});
        let request = |tools: &serde_json::Value| {
            serde_json::from_value(json!({
                "providers": {}, "default_provider": "", "models": {}, "default_model": "",
                "tools": tools,
            }))
        };
        let error = request(&tools)
            .expect_err("unsupported provider")
            .to_string();
        assert!(error.contains("brave"));
        assert!(error.contains("searxng"));
        tools["search"]["provider_type"] = json!("searxng");
        validate_settings_request(&request(&tools).unwrap(), false).expect("SearxNG is supported");
    }

    #[test]
    fn settings_wire_shapes_reject_unknown_nested_fields() {
        use swage_protocol::client::settings as wire;

        let python_execute = json!({
            "enabled": true,
            "timeout_secs": 30,
            "startup_timeout_secs": 10,
            "idle_ttl_secs": 60,
            "warm_target": 1,
            "max_workers": 2,
            "runtime_policy": "bundled_then_system",
            "runtime_path": null,
            "timeout_second": 30
        });
        assert!(serde_json::from_value::<wire::PythonExecuteToolConfig>(python_execute).is_err());

        let search = json!({
            "provider_type": "searxng",
            "base_url": "https://search.invalid",
            "endpoint": "https://ignored.invalid"
        });
        assert!(serde_json::from_value::<wire::SearchProviderConfig>(search).is_err());

        let hitl = json!({
            "timeout": 300,
            "timeout_policy": "reject",
            "auto_approve": true
        });
        assert!(serde_json::from_value::<wire::HitlConfig>(hitl).is_err());

        let approval = json!({
            "allow": [],
            "deny": [],
            "bundles": {},
            "require_approval": [{
                "tool": "shell",
                "timeout": 60,
                "timeout_polciy": "interrupt"
            }]
        });
        assert!(serde_json::from_value::<wire::ToolPermissionConfig>(approval).is_err());

        let context_transfer = json!({
            "mode": "explicit",
            "allowed_fields": ["user"],
            "summary_budget": 512,
            "targets": {},
            "typo": true
        });
        assert!(serde_json::from_value::<wire::ContextTransferConfig>(context_transfer).is_err());

        let target = json!({
            "mode": "summary",
            "allowed_fields": ["user"],
            "summary_budget": 256,
            "typo": true
        });
        assert!(serde_json::from_value::<wire::ContextTransferTargetConfig>(target).is_err());
    }

    #[test]
    fn settings_response_from_saved_config_echoes_secret_refs_without_raw_keys() {
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::for_test(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![]))
                as std::sync::Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let mut providers = HashMap::new();
        providers.insert(
            "llama-cpp".to_string(),
            swage_config::ProviderEndpointConfig {
                adapter: None,
                display_name: None,
                worker_staleness_threshold_ms: None,
                protocol: swage_config::Protocol::OpenAi,
                base_url: Some("http://127.0.0.1:8080/v1".to_string()),
                api_key_secret_ref: Some("secret:abc".to_string()),
                api_key_env: None,
                command: None,
                state_dir: None,
                program_setup: false,
                plaintext_credentials: Default::default(),
                api: None,
            },
        );

        let response = settings_response_from_saved_config(
            &state,
            "llama-cpp".to_string(),
            &providers,
            String::new(),
            HashMap::new(),
            HashMap::new(),
            wire_from_config(swage_config::SandboxConfig::default()),
        );

        let provider = response.providers.get("llama-cpp").expect("provider");
        assert!(provider.has_credential);
        assert_eq!(provider.api_key_secret_ref.as_deref(), Some("secret:abc"));
        assert!(
            serde_json::to_value(provider)
                .expect("provider json")
                .get("api_key")
                .is_none()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_binding_a_model_to_a_missing_preset_is_refused_as_the_loader_refuses_it() {
        let swage_home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![]))
                as std::sync::Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            swage_home.path().to_path_buf(),
        );
        let request: SaveSettingsRequest = serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {"local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"}},
            "default_model": "local:fast",
            "models": {"local:fast": {
                "provider_id": "local", "model_id": "fast-wire", "aliases": [],
                "context_window": null, "generation_preset": "missing-preset"
            }},
            "generation_presets": {},
        }))
        .unwrap();
        let error = save_settings(&state, request)
            .await
            .expect_err("the loader would refuse the binding, so the save does");
        assert!(
            error.message().contains(
                "models.entries.local:fast.generation_preset: model 'local:fast' names generation preset 'missing-preset', which does not exist"
            ),
            "{}",
            error.message()
        );
        assert!(!global_config_path(&state.config_root).exists());
    }

    #[test]
    fn settings_draft_merges_catalogue_edits_into_the_live_models() {
        let model: ModelSettings = serde_json::from_value(json!({
            "provider_id": "local", "model_id": "fast", "aliases": [], "default_effort": "low"
        }))
        .unwrap();
        let baseline = HashMap::from([("local:fast".into(), model)]);
        let mut live = baseline.clone();
        live.get_mut("local:fast").unwrap().default_effort = Some(swage_core::Effort::High);
        let mut draft = baseline.clone();
        draft
            .get_mut("local:fast")
            .unwrap()
            .aliases
            .push("fast".into());

        live.get_mut("local:fast")
            .unwrap()
            .capabilities
            .reads_images = Some(true);
        draft
            .get_mut("local:fast")
            .unwrap()
            .capabilities
            .supports_tools = Some(false);
        let merged = apply_catalogue_edits("Model", baseline, draft, &live).unwrap();
        assert_eq!(merged["local:fast"].capabilities.reads_images, Some(true));
        assert_eq!(
            merged["local:fast"].capabilities.supports_tools,
            Some(false)
        );
        assert_eq!(
            merged["local:fast"].default_effort,
            Some(swage_core::Effort::High)
        );
        assert_eq!(merged["local:fast"].aliases, ["fast"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_settings_hot_applies_model_runtime_without_restart() {
        let swage_home = SwageHomeGuard::new();

        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let mut initial_config = swage_config::ResolvedConfig::default();
        initial_config.models.default = "local:fast".to_string();
        initial_config.models.entries.insert(
            "local:fast".to_string(),
            swage_config::ModelEndpointConfig {
                provider_id: "local".to_string(),
                model_id: "fast-wire".to_string(),
                aliases: vec![],
                context_window: Some(4096),
                generation_preset: Some("quick".to_string()),
                default_effort: Some(swage_protocol::client::settings::Effort::Low),
                capabilities: swage_config::ModelCapabilitiesConfig {
                    instruction_layout: Default::default(),
                    reasoning_replay: Some(swage_core::ReasoningReplay::ToolRounds),
                    effort: Some(swage_core::EffortCapability::Levels {
                        levels: vec![swage_core::Effort::Low, swage_core::Effort::High],
                        can_disable: false,
                    }),
                    output_limit: None,
                    accepts_supplied_reasoning: None,
                    drops_earlier_reasoning: None,
                    reads_images: None,
                    effort_parameters: None,
                    supports_tools: None,
                    several_tool_calls: None,
                    short_replies: None,
                    effort_change_costs_cache: None,
                },
                listed: Default::default(),
                checked: Default::default(),
                missing_from_listing: false,
                offered: true,
                from_listing: false,
                served_api: None,
            },
        );
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![]))
                as std::sync::Arc<dyn swage_provider::LlmProvider>,
            initial_config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            swage_home.path().to_path_buf(),
        );

        let request = SaveSettingsRequest {
            light_model: None,
            model_baseline: None,
            runtime_baseline: None,
            renamed_bundles: None,
            default_provider: "local".to_string(),
            providers: [(
                "local".to_string(),
                SaveProviderSettings {
                    adapter: None,
                    display_name: None,
                    protocol: swage_protocol::client::settings::ProviderProtocol::OpenAi,
                    worker_staleness_threshold_ms: None,
                    base_url: Some("http://127.0.0.1:65535/v1".to_string()),
                    api_key_secret_ref: None,
                    api_key_env: None,
                    api_key: None,
                    command: None,
                    state_dir: None,
                    program_setup: None,
                    plaintext_credentials: None,
                    api: None,
                },
            )]
            .into_iter()
            .collect(),
            default_model: "local:fast".to_string(),
            default_model_automatic: false,
            models: [(
                "local:fast".to_string(),
                ModelSettings {
                    provider_id: "local".to_string(),
                    model_id: "fast-wire".to_string(),
                    aliases: vec![],
                    context_window: Some(4096),
                    generation_preset: Some("quick".to_string()),
                    default_effort: Some(swage_protocol::client::settings::Effort::High),
                    capabilities: swage_protocol::client::settings::ModelCapabilitiesConfig {
                        instruction_layout: swage_config::InstructionLayout::SingleSystem,
                        reasoning_replay: Some(swage_core::ReasoningReplay::ToolRounds),
                        effort: Some(swage_core::EffortCapability::Levels {
                            levels: vec![swage_core::Effort::Low, swage_core::Effort::High],
                            can_disable: false,
                        }),
                        output_limit: None,
                        accepts_supplied_reasoning: None,
                        drops_earlier_reasoning: None,
                        reads_images: None,
                        effort_parameters: None,
                        supports_tools: None,
                        several_tool_calls: None,
                        short_replies: None,
                        effort_change_costs_cache: None,
                    },
                    listed: Default::default(),
                    checked: Default::default(),
                    answers: None,
                    found: None,
                    missing_from_listing: false,
                    offered: true,
                    from_listing: false,
                },
            )]
            .into_iter()
            .collect(),
            generation_presets: [(
                "quick".to_string(),
                swage_protocol::client::settings::GenerationPresetConfig {
                    max_tokens: Some(123),
                    temperature: Some(0.2),
                    stop_sequences: vec![],
                    metadata: None,
                },
            )]
            .into_iter()
            .collect(),
            runtime: swage_protocol::client::settings::RuntimeSettingsUpdate {
                context: Some(swage_protocol::client::settings::ContextConfig {
                    timeout: 7,
                    budget: Some(2048),
                    ..Default::default()
                }),
                tools: Some(tools_save(swage_config::ToolConfig {
                    permissions: swage_config::ToolPermissionConfig {
                        allow: vec!["file_read".to_string()],
                        deny: vec!["shell".to_string()],
                        bundles: Default::default(),
                        ..Default::default()
                    },
                    ..Default::default()
                })),
                ..Default::default()
            },
        };

        let response = save_settings(&state, request)
            .await
            .expect("settings should save and hot-apply");

        assert!(!response.restart_required);
        assert_eq!(response.default_model, "local:fast");
        assert_eq!(state.active_config().default_model_id(), "fast-wire");
        assert_eq!(
            state.active_config().models.entries["local:fast"]
                .capabilities
                .reasoning_replay,
            Some(swage_core::ReasoningReplay::ToolRounds)
        );
        assert_eq!(
            state.active_config().models.entries["local:fast"]
                .capabilities
                .instruction_layout,
            swage_config::InstructionLayout::SingleSystem
        );
        assert_eq!(state.active_config().runtime.context.timeout, 7);
        assert_eq!(
            state.active_config().runtime.tools.permissions.deny,
            vec!["shell"]
        );
        assert!(!state.restart_required().await.unwrap());
        let events = state.storage.list_audit_events().await.unwrap();
        let changes: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == "configuration_change")
            .collect();
        assert_eq!(changes.len(), 2);
        let provider_change = changes
            .iter()
            .find(|event| event.entity_kind == "model_provider")
            .unwrap();
        assert_eq!(provider_change.entity_id, "local");
        assert_eq!(provider_change.metadata["source"], "operator_http");
        assert_eq!(provider_change.metadata["action"], "save_settings");
        assert!(
            provider_change.metadata["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|setting| {
                    setting["label"] == "Models › local:fast › Default effort"
                        && setting["prior"] == "low"
                        && setting["new"] == "high"
                })
        );
        let install_change = changes
            .iter()
            .find(|event| event.entity_kind == "settings")
            .unwrap();
        assert_eq!(install_change.entity_id, "global");
        assert_eq!(
            install_change.metadata["new_state"]["context"]["timeout"],
            7
        );
        assert_eq!(
            install_change.metadata["new_state"]["tools"]["deny"][0],
            "shell"
        );
        assert!(
            install_change.metadata["new_state"]
                .get("providers")
                .is_none()
        );

        let reloaded = swage_config::load_resolved_config_from(
            swage_home.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("saved settings should reload from durable configuration");
        assert_eq!(
            reloaded.models.entries["local:fast"].default_effort,
            Some(swage_protocol::client::settings::Effort::High)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_speech_disables_capabilities_and_a_successful_retry_restores_them() {
        use crate::voice::{SynthesiseSpeechRequest, synthesise_speech, voice_capabilities};
        use axum::{Router, http::StatusCode, routing::post};
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let requests = Arc::new(AtomicUsize::new(0));
        let counted = requests.clone();
        let upstream = Router::new().route(
            "/audio/speech",
            post(move || {
                let counted = counted.clone();
                async move {
                    if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                        (StatusCode::NOT_FOUND, "speech model not found")
                    } else {
                        (StatusCode::OK, "RIFFAUDIO")
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let settings_request = |model: &str| {
            let mut request =
                voice_settings_request(Some(swage_protocol::client::settings::VoiceConfig {
                    provider: None,
                    transcription_model: Some("whisper".into()),
                    speech_model: Some(model.into()),
                }));
            request.providers.get_mut("local").unwrap().base_url = Some(base_url.clone());
            request
        };
        save_settings(&state, settings_request("not-a-real-audio-model"))
            .await
            .unwrap();
        let request = || SynthesiseSpeechRequest {
            text: "Check speech.".into(),
            voice: None,
            format: None,
        };
        let error = synthesise_speech(&state, request()).await.unwrap_err();
        assert!(error.to_string().contains("404"), "{error}");

        let voice = voice_capabilities(&state).await;
        assert!(
            !voice.synthesis,
            "a provider 404 must stop advertising synthesis"
        );
        assert!(
            voice.transcription,
            "speech failure must not disable transcription"
        );
        let reason = voice.unavailable_reason.unwrap();
        assert!(
            reason.contains("404") && reason.contains("speech model not found"),
            "{reason}"
        );
        assert!(!crate::capabilities::workflow_capabilities(&state).await.tts);

        save_settings(&state, settings_request("not-a-real-audio-model"))
            .await
            .unwrap();
        let saved_failure = voice_capabilities(&state).await;
        assert!(
            !saved_failure.synthesis,
            "saving unchanged voice settings must retain the observed failure"
        );
        assert_eq!(saved_failure.unavailable_reason, Some(reason));

        let recovered = synthesise_speech(&state, request()).await.unwrap();
        assert_eq!(recovered.audio_bytes, b"RIFFAUDIO");
        assert!(voice_capabilities(&state).await.synthesis);
        assert_eq!(voice_capabilities(&state).await.unavailable_reason, None);
        assert!(crate::capabilities::workflow_capabilities(&state).await.tts);
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        save_settings(&state, settings_request("not-a-real-audio-model"))
            .await
            .unwrap();
        assert!(
            voice_capabilities(&state).await.synthesis,
            "saving unchanged voice settings must retain successful validation"
        );
        // A changed listing changes the catalogue but not the voice route.
        let queried = state.active_config().providers.entries["local"].clone();
        let changed = listing_refresh::follow_listing(
            &state,
            &crate::provider_keys::ProviderKeys::new(&state.secret_manager),
            state.listing_reads.begin(),
            "local",
            &queried,
            &[swage_protocol::client::settings::DiscoveredModel {
                id: "newly-listed".into(),
                listed: Default::default(),
            }],
        )
        .await
        .unwrap();
        assert!(changed, "the listing changed the catalogue");
        assert!(
            voice_capabilities(&state).await.synthesis,
            "a changed listing must retain successful validation"
        );
        save_settings(&state, settings_request("replacement-speech-model"))
            .await
            .unwrap();
        assert!(!voice_capabilities(&state).await.synthesis);
        assert!(
            voice_capabilities(&state)
                .await
                .unavailable_reason
                .unwrap()
                .contains("has not been checked")
        );
        server.abort();
    }

    fn voice_settings_request(
        voice: Option<swage_protocol::client::settings::VoiceConfig>,
    ) -> SaveSettingsRequest {
        SaveSettingsRequest {
            light_model: None,
            model_baseline: None,
            runtime_baseline: None,
            renamed_bundles: None,
            default_provider: "local".to_string(),
            providers: [(
                "local".to_string(),
                SaveProviderSettings {
                    adapter: None,
                    display_name: None,
                    protocol: swage_protocol::client::settings::ProviderProtocol::OpenAi,
                    worker_staleness_threshold_ms: None,
                    base_url: Some("http://127.0.0.1:65535/v1".to_string()),
                    api_key_secret_ref: None,
                    api_key_env: None,
                    api_key: None,
                    command: None,
                    state_dir: None,
                    program_setup: None,
                    plaintext_credentials: None,
                    api: None,
                },
            )]
            .into_iter()
            .collect(),
            default_model: "local:chat".to_string(),
            default_model_automatic: false,
            models: [(
                "local:chat".to_string(),
                ModelSettings {
                    provider_id: "local".to_string(),
                    model_id: "chat-wire".to_string(),
                    aliases: vec![],
                    context_window: None,
                    generation_preset: None,
                    default_effort: None,
                    capabilities: Default::default(),
                    listed: Default::default(),
                    checked: Default::default(),
                    answers: None,
                    found: None,
                    missing_from_listing: false,
                    offered: true,
                    from_listing: false,
                },
            )]
            .into_iter()
            .collect(),
            generation_presets: HashMap::new(),
            runtime: swage_protocol::client::settings::RuntimeSettingsUpdate {
                voice,
                ..Default::default()
            },
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_settings_hot_applies_a_declared_section_and_refuses_by_its_own_rule() {
        let swage_home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![]))
                as std::sync::Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            swage_home.path().to_path_buf(),
        );

        let mut request = voice_settings_request(None);
        request.runtime.memory = Some(swage_config::MemoryConfig {
            curator: false,
            curator_idle_minutes: 45,
        });
        let response = save_settings(&state, request.clone())
            .await
            .expect("a declared section saves");
        assert_eq!(response.runtime.memory.curator_idle_minutes, 45);
        assert!(!response.runtime.memory.curator);
        assert!(
            !crate::memory_curation::curator_runs_unasked(&state),
            "switching the curator off stops its idle passes without a restart"
        );
        assert_eq!(
            state.active_config().runtime.memory.curator_idle_minutes,
            45,
            "the running gateway reads the new value without a restart"
        );
        assert!(!state.restart_required().await.unwrap());

        let reloaded = swage_config::load_resolved_config_from(
            swage_home.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("the saved section reloads through the file loader");
        assert_eq!(reloaded.runtime.memory.curator_idle_minutes, 45);
        assert!(!reloaded.runtime.memory.curator);

        // The API refuses what the file would refuse, by the declaration's
        // rule — and leaves the applied value standing.
        request.runtime.memory = Some(swage_config::MemoryConfig {
            curator: false,
            curator_idle_minutes: 0,
        });
        let error = save_settings(&state, request)
            .await
            .expect_err("zero minutes is refused");
        assert!(
            error.to_string().contains("memory.curator_idle_minutes"),
            "{error}"
        );
        assert_eq!(
            state.active_config().runtime.memory.curator_idle_minutes,
            45
        );
    }

    #[tokio::test]
    async fn delegation_depth_saves_hot_applies_reloads_and_refuses_zero() {
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::for_test(
            storage.clone(),
            storage,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        assert_eq!(
            serde_json::to_value(state.active_config().runtime.sessions).unwrap()["max_delegation_depth"],
            4,
            "the gateway loads the depth default"
        );
        let mut request = voice_settings_request(None);
        request.runtime.sessions = Some(
            serde_json::from_value(
                serde_json::json!({"archive_after_days": 7, "max_delegation_depth": 2}),
            )
            .unwrap(),
        );
        let response = save_settings(&state, request.clone()).await.unwrap();
        assert_eq!(
            serde_json::to_value(response.runtime.sessions).unwrap()["max_delegation_depth"],
            2
        );
        assert_eq!(
            serde_json::to_value(state.active_config().runtime.sessions).unwrap()["max_delegation_depth"],
            2,
            "new chains read the saved depth without a restart"
        );
        let reloaded = swage_config::load_resolved_config_from(
            &state.config_root,
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        assert_eq!(
            serde_json::to_value(reloaded.runtime.sessions).unwrap()["max_delegation_depth"],
            2,
            "the declared setting survives a file reload"
        );
        request.runtime.sessions = Some(
            serde_json::from_value(
                serde_json::json!({"archive_after_days": 7, "max_delegation_depth": 0}),
            )
            .unwrap(),
        );
        let result = save_settings(&state, request).await;
        assert!(result.is_err(), "the settings API refuses a zero depth");
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("sessions.max_delegation_depth")
        );
        assert_eq!(
            serde_json::to_value(state.active_config().runtime.sessions).unwrap()["max_delegation_depth"],
            2,
            "a refused save leaves the active setting intact"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_settings_hot_applies_voice_model_routes() {
        let swage_home = SwageHomeGuard::new();
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![]))
                as std::sync::Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            swage_home.path().to_path_buf(),
        );

        save_settings(&state, voice_settings_request(None))
            .await
            .expect("settings without [voice] should save");
        let unset = crate::voice::voice_capabilities(&state).await;
        assert!(!unset.transcription && !unset.synthesis);
        let reason = unset
            .unavailable_reason
            .expect("unset voice explains itself");
        assert!(
            reason.contains("[voice]")
                && reason.contains("transcription_model")
                && reason.contains("speech_model"),
            "{reason}"
        );

        let response = save_settings(
            &state,
            voice_settings_request(Some(swage_protocol::client::settings::VoiceConfig {
                provider: None,
                transcription_model: Some("whisper-1".to_string()),
                speech_model: Some("tts-1".to_string()),
            })),
        )
        .await
        .expect("voice routes should save and hot-apply");
        assert_eq!(
            response.runtime.voice.speech_model.as_deref(),
            Some("tts-1")
        );
        let configured = crate::voice::voice_capabilities(&state).await;
        assert!(configured.transcription);
        assert!(!configured.synthesis);
        assert!(
            configured
                .unavailable_reason
                .as_deref()
                .unwrap()
                .contains("has not been checked")
        );
        assert!(!state.restart_required().await.unwrap());

        let reloaded = swage_config::load_resolved_config_from(
            swage_home.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("saved voice routes should reload");
        assert_eq!(
            reloaded.runtime.voice.transcription_model.as_deref(),
            Some("whisper-1")
        );

        let blank = save_settings(
            &state,
            voice_settings_request(Some(swage_protocol::client::settings::VoiceConfig {
                provider: None,
                transcription_model: Some(" ".to_string()),
                speech_model: None,
            })),
        )
        .await;
        assert!(blank.is_err(), "a blank voice model id is refused");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saving_settings_keeps_each_route_staleness_threshold() {
        let swage_home = SwageHomeGuard::new();

        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let mut initial_config = swage_config::ResolvedConfig::default();
        initial_config.providers.default = "patient".to_string();
        for (id, threshold) in [("patient", Some(600_000u64)), ("unset", None)] {
            initial_config.providers.entries.insert(
                id.to_string(),
                swage_config::ProviderEndpointConfig {
                    adapter: None,
                    display_name: None,
                    worker_staleness_threshold_ms: threshold,
                    protocol: swage_config::Protocol::OpenAi,
                    base_url: Some("http://127.0.0.1:65535/v1".to_string()),
                    api_key_secret_ref: None,
                    api_key_env: None,
                    command: None,
                    state_dir: None,
                    program_setup: false,
                    plaintext_credentials: Default::default(),
                    api: None,
                },
            );
        }
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![]))
                as std::sync::Arc<dyn swage_provider::LlmProvider>,
            initial_config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            swage_home.path().to_path_buf(),
        );

        let loaded = load_settings(&state).await.expect("load settings");
        assert_eq!(
            loaded.providers["patient"].worker_staleness_threshold_ms,
            Some(600_000),
            "the configured route threshold reaches the settings surface"
        );
        assert_eq!(
            loaded.providers["unset"].worker_staleness_threshold_ms,
            None
        );

        let providers = loaded
            .providers
            .iter()
            .map(|(id, provider)| {
                (
                    id.clone(),
                    SaveProviderSettings {
                        adapter: None,
                        display_name: None,
                        protocol: provider.protocol.clone(),
                        worker_staleness_threshold_ms: provider.worker_staleness_threshold_ms,
                        base_url: provider.base_url.clone(),
                        api_key_secret_ref: provider.api_key_secret_ref.clone(),
                        api_key_env: provider.api_key_env.clone(),
                        api_key: None,
                        command: provider.command.clone(),
                        state_dir: provider.state_dir.clone(),
                        program_setup: Some(provider.program_setup),
                        plaintext_credentials: None,
                        api: None,
                    },
                )
            })
            .collect();
        // The save changes another setting, so the file is written.
        let request = SaveSettingsRequest {
            light_model: None,
            model_baseline: None,
            runtime_baseline: None,
            renamed_bundles: None,
            default_provider: "unset".to_string(),
            providers,
            default_model: String::new(),
            default_model_automatic: false,
            models: HashMap::new(),
            generation_presets: HashMap::new(),
            runtime: Default::default(),
        };
        save_settings(&state, request)
            .await
            .expect("an unrelated settings save succeeds");

        assert_eq!(
            state.active_config().providers.entries["patient"].worker_staleness_threshold_ms,
            Some(600_000),
            "a settings save must not erase a configured route threshold"
        );
        let reloaded = swage_config::load_resolved_config_from(
            swage_home.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("saved settings reload from durable configuration");
        assert_eq!(
            reloaded.providers.entries["patient"].worker_staleness_threshold_ms,
            Some(600_000)
        );
        assert_eq!(
            reloaded.providers.entries["unset"].worker_staleness_threshold_ms,
            None
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_settings_hot_rebuilds_tool_runtime_without_restart() {
        let swage_home = SwageHomeGuard::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let search_url = format!("http://{}", listener.local_addr().unwrap());
        let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
        let app = axum::Router::new().route(
            "/search",
            axum::routing::get(move |axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>| {
                let requests = requests.clone();
                async move {
                    requests.send(query).unwrap();
                    axum::Json(json!({"results": [{"title": "Observed search", "url": "https://example.org/result", "content": "Endpoint response"}]}))
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let mut config = swage_config::ResolvedConfig::default();
        config.runtime.tools.search = Some(swage_config::SearchProviderConfig {
            provider_type: swage_protocol::client::settings::SearchBackend::SearxNg,
            base_url: "http://127.0.0.1:8080".to_string(),
        });
        let state = AppState::new_with_config_root(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![]))
                as std::sync::Arc<dyn swage_provider::LlmProvider>,
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            swage_home.path().to_path_buf(),
        );
        let mut tools = swage_config::ToolConfig::default();
        tools.python_execute.enabled = false;
        tools.shell_timeout_secs = 2;
        tools.max_output_bytes = 12_345;
        tools.search = Some(swage_config::SearchProviderConfig {
            provider_type: swage_protocol::client::settings::SearchBackend::SearxNg,
            base_url: search_url.clone(),
        });
        let request = SaveSettingsRequest {
            light_model: None,
            model_baseline: None,
            runtime_baseline: None,
            renamed_bundles: None,
            default_provider: "local".to_string(),
            providers: [(
                "local".to_string(),
                SaveProviderSettings {
                    adapter: None,
                    display_name: None,
                    protocol: swage_protocol::client::settings::ProviderProtocol::OpenAi,
                    worker_staleness_threshold_ms: None,
                    base_url: Some("http://127.0.0.1:65535/v1".to_string()),
                    api_key_secret_ref: None,
                    api_key_env: None,
                    api_key: None,
                    command: None,
                    state_dir: None,
                    program_setup: None,
                    plaintext_credentials: None,
                    api: None,
                },
            )]
            .into_iter()
            .collect(),
            default_model: "local:fast".to_string(),
            default_model_automatic: false,
            models: [(
                "local:fast".to_string(),
                ModelSettings {
                    provider_id: "local".to_string(),
                    model_id: "fast-wire".to_string(),
                    aliases: vec![],
                    context_window: None,
                    generation_preset: None,
                    default_effort: None,
                    capabilities:
                        swage_protocol::client::settings::ModelCapabilitiesConfig::default(),
                    listed: Default::default(),
                    checked: Default::default(),
                    answers: None,
                    found: None,
                    missing_from_listing: false,
                    offered: true,
                    from_listing: false,
                },
            )]
            .into_iter()
            .collect(),
            generation_presets: HashMap::new(),
            runtime: swage_protocol::client::settings::RuntimeSettingsUpdate {
                tools: Some(tools_save(tools)),
                ..Default::default()
            },
        };

        let response = save_settings(&state, request.clone())
            .await
            .expect("settings should save and hot-rebuild tools");

        assert!(!response.restart_required);
        assert_eq!(response.runtime.tools.shell_timeout_secs, 2);
        assert_eq!(state.active_config().runtime.tools.shell_timeout_secs, 2);
        assert_eq!(state.active_config().runtime.tools.max_output_bytes, 12_345);
        assert!(!state.restart_required().await.unwrap());
        let dispatcher = state.active_tool_dispatcher();
        let search = dispatcher
            .registry()
            .get("web_search")
            .expect("registered search tool");
        let result = search
            .execute(
                json!({"query": "changed endpoint"}),
                &swage_tool::context::MockToolContext::new("default", "test"),
            )
            .await
            .expect("search reaches the saved endpoint");
        let query = tokio::time::timeout(std::time::Duration::from_secs(2), received.recv())
            .await
            .expect("request observed at the new endpoint")
            .unwrap();
        assert_eq!(query.get("q").map(String::as_str), Some("changed endpoint"));
        assert_eq!(query.get("format").map(String::as_str), Some("json"));
        assert!(
            result["output"]
                .as_str()
                .unwrap()
                .contains("Endpoint response")
        );
        server.abort();
        let events = state.storage.list_audit_events().await.unwrap();
        let change = events
            .iter()
            .find(|event| {
                event.event_kind == "configuration_change" && event.entity_kind == "settings"
            })
            .expect("settings configuration change");
        assert_eq!(
            change.metadata["prior_state"]["tools"]["search"]["base_url"],
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            change.metadata["new_state"]["tools"]["search"]["base_url"],
            search_url
        );

        let mut disabled = request;
        disabled.runtime.tools.as_mut().unwrap().search = None;
        let response = save_settings(&state, disabled)
            .await
            .expect("disable search");
        assert!(response.runtime.tools.search.is_none());
        assert!(!response.restart_required);
        let reloaded = swage_config::load_resolved_config_from(
            swage_home.path(),
            &ScopeLocation::General,
            "default",
        )
        .expect("disabled search reloads");
        assert!(reloaded.runtime.tools.search.is_none());
        let dispatcher = state.active_tool_dispatcher();
        let search = dispatcher.registry().get("web_search").unwrap();
        let error = search
            .execute(
                json!({"query": "disabled"}),
                &swage_tool::context::MockToolContext::new("default", "test"),
            )
            .await
            .expect_err("disabled search must not reach a provider");
        assert!(error.to_string().contains("not configured"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn save_settings_hot_applies_observability_pricing_and_communication() {
        let _swage_home = SwageHomeGuard::new();

        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::for_test(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![]))
                as std::sync::Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state.start_agent_message_expiry();

        let pricing = swage_config::PricingConfig {
            models: [(
                "fast-wire".to_string(),
                swage_config::ModelPricing {
                    input_price_per_mtok: 10,
                    output_price_per_mtok: 25,
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
        };
        let observability = swage_config::ObservabilityConfig { force_on: true };
        let communication = swage_config::CommunicationConfig {
            context_transfer: swage_config::ContextTransferConfig {
                mode: swage_config::ContextTransferMode::Explicit,
                allowed_fields: vec![swage_config::ContextTransferField::User],
                summary_budget: None,
                targets: HashMap::new(),
            },
            message_ttl_secs: 42,
            expiry_interval_secs: 3,
        };

        let request = SaveSettingsRequest {
            light_model: None,
            model_baseline: None,
            runtime_baseline: None,
            renamed_bundles: None,
            default_provider: "local".to_string(),
            providers: [(
                "local".to_string(),
                SaveProviderSettings {
                    adapter: None,
                    display_name: None,
                    protocol: swage_protocol::client::settings::ProviderProtocol::OpenAi,
                    worker_staleness_threshold_ms: None,
                    base_url: Some("http://127.0.0.1:65535/v1".to_string()),
                    api_key_secret_ref: None,
                    api_key_env: None,
                    api_key: None,
                    command: None,
                    state_dir: None,
                    program_setup: None,
                    plaintext_credentials: None,
                    api: None,
                },
            )]
            .into_iter()
            .collect(),
            default_model: "local:fast".to_string(),
            default_model_automatic: false,
            models: [(
                "local:fast".to_string(),
                ModelSettings {
                    provider_id: "local".to_string(),
                    model_id: "fast-wire".to_string(),
                    aliases: vec![],
                    context_window: None,
                    generation_preset: None,
                    default_effort: None,
                    capabilities:
                        swage_protocol::client::settings::ModelCapabilitiesConfig::default(),
                    listed: Default::default(),
                    checked: Default::default(),
                    answers: None,
                    found: None,
                    missing_from_listing: false,
                    offered: true,
                    from_listing: false,
                },
            )]
            .into_iter()
            .collect(),
            generation_presets: HashMap::new(),
            runtime: swage_protocol::client::settings::RuntimeSettingsUpdate {
                observability: Some(observability),
                communication: Some(communication.clone()),
                pricing: Some(pricing),
                ..Default::default()
            },
        };

        let response = save_settings(&state, request)
            .await
            .expect("settings should hot-apply observability and communication");

        assert!(response.runtime.observability.force_on);
        assert_eq!(
            state
                .active_config()
                .runtime
                .pricing
                .compute_cost("fast-wire", 1_000_000, 2_000_000),
            Some(60)
        );
        assert_eq!(state.active_config().runtime.communication, communication);
        assert_eq!(
            state.active_agent_message_expiry_communication(),
            Some(communication)
        );
        assert!(!state.restart_required().await.unwrap());
        state.stop_agent_message_expiry();
    }

    #[test]
    fn validate_settings_rejects_invalid_runtime_controls() {
        let mut request = SaveSettingsRequest {
            light_model: None,
            model_baseline: None,
            runtime_baseline: None,
            renamed_bundles: None,
            default_provider: String::new(),
            providers: HashMap::new(),
            default_model: String::new(),
            default_model_automatic: false,
            models: HashMap::new(),
            generation_presets: HashMap::new(),
            runtime: swage_protocol::client::settings::RuntimeSettingsUpdate {
                context: Some(Default::default()),
                tools: Some(tools_save(swage_config::ToolConfig {
                    permissions: swage_config::ToolPermissionConfig {
                        deny: vec!["".into()],
                        ..Default::default()
                    },
                    ..Default::default()
                })),
                ..Default::default()
            },
        };

        let error =
            validate_settings_request(&request, false).expect_err("empty deny rule is invalid");
        assert!(error.message().contains("tools.deny: tool deny rules"));

        request.runtime.tools = Some(tools_save(swage_config::ToolConfig::default()));
        request.runtime.hitl = Some(swage_protocol::client::settings::HitlConfig {
            timeout: Some(0),
            ..Default::default()
        });
        let error =
            validate_settings_request(&request, false).expect_err("zero HITL timeout is invalid");
        assert!(error.message().contains("hitl.timeout: must be at least 1"));

        request.runtime.hitl = Some(Default::default());
        request.runtime.context = Some(swage_protocol::client::settings::ContextConfig {
            timeout: 0,
            ..Default::default()
        });
        let error = validate_settings_request(&request, false)
            .expect_err("zero context timeout is invalid");
        assert!(
            error
                .message()
                .contains("context.timeout: must be at least 1")
        );

        request.runtime.context = Some(wire_from_config(swage_config::ContextConfig::default()));
        let mut tools = swage_config::ToolConfig {
            shell_timeout_secs: 0,
            ..Default::default()
        };
        request.runtime.tools = Some(tools_save(tools.clone()));
        let error =
            validate_settings_request(&request, false).expect_err("zero shell timeout is invalid");
        assert!(
            error
                .message()
                .contains("tools.shell_timeout_secs: must be at least 1")
        );

        tools.shell_timeout_secs = 30;
        tools.python_execute.warm_target = 0;
        request.runtime.tools = Some(tools_save(tools.clone()));
        let error =
            validate_settings_request(&request, false).expect_err("zero warm target is invalid");
        assert!(
            error
                .message()
                .contains("tools.python_execute.warm_target: warm_target must be at least 1")
        );

        tools.python_execute.warm_target = 1;
        tools.python_execute.runtime_path = Some("/definitely/missing/python".to_string());
        request.runtime.tools = Some(tools_save(tools));
        let error = validate_settings_request(&request, false)
            .expect_err("missing python runtime is invalid");
        assert!(
            error
                .message()
                .contains("/definitely/missing/python does not exist")
        );
    }

    #[test]
    fn validate_settings_takes_empty_presets_and_null_metadata_but_not_unnamed_presets() {
        let model = |preset: &str| ModelSettings {
            provider_id: "local".to_string(),
            model_id: "fast-wire".to_string(),
            aliases: vec![],
            context_window: None,
            generation_preset: Some(preset.to_string()),
            default_effort: None,
            capabilities: swage_protocol::client::settings::ModelCapabilitiesConfig {
                instruction_layout: Default::default(),
                reasoning_replay: None,
                effort: None,
                output_limit: None,
                accepts_supplied_reasoning: None,
                drops_earlier_reasoning: None,
                reads_images: None,
                effort_parameters: None,
                supports_tools: None,
                several_tool_calls: None,
                short_replies: None,
                effort_change_costs_cache: None,
            },
            listed: Default::default(),
            checked: Default::default(),
            answers: None,
            found: None,
            missing_from_listing: false,
            offered: true,
            from_listing: false,
        };
        let empty = swage_protocol::client::settings::GenerationPresetConfig {
            max_tokens: None,
            temperature: None,
            stop_sequences: vec![],
            metadata: None,
        };
        let mut request = SaveSettingsRequest {
            light_model: None,
            model_baseline: None,
            runtime_baseline: None,
            renamed_bundles: None,
            default_provider: String::new(),
            providers: HashMap::new(),
            default_model: "fast".to_string(),
            default_model_automatic: false,
            models: [("fast".to_string(), model("hollow"))]
                .into_iter()
                .collect(),
            generation_presets: [("hollow".to_string(), empty.clone())]
                .into_iter()
                .collect(),
            runtime: Default::default(),
        };
        validate_settings_request(&request, false)
            .expect("an empty preset the loader takes saves back");

        request.generation_presets.insert(" ".to_string(), empty);
        let error =
            validate_settings_request(&request, false).expect_err("an unnamed preset is refused");
        assert!(error.message().contains("generation presets must be named"));

        request.generation_presets.remove(" ");
        request.generation_presets.insert(
            "hollow".to_string(),
            swage_protocol::client::settings::GenerationPresetConfig {
                max_tokens: None,
                temperature: None,
                stop_sequences: vec![],
                metadata: Some(json!({"tier": "fast", "optional": null})),
            },
        );
        validate_settings_request(&request, false)
            .expect("metadata is any JSON value, null members included");
    }

    #[test]
    fn runtime_settings_are_written_to_partial_config() {
        let mut partial = swage_config::PartialConfig::default();
        let mut tools = swage_config::ToolConfig::default();
        tools.permissions.allow = vec!["file_read".into()];
        tools.permissions.deny = vec!["shell".into()];
        tools
            .permissions
            .bundles
            .insert("dangerous".to_string(), vec!["shell".to_string()]);

        let mut runtime: swage_protocol::client::runtime_settings::RuntimeSettingsUpdate =
            serde_json::from_value(json!({
                "memory": {"curator": true, "curator_idle_minutes": 25},
                "context": {"assembly": "compact", "timeout": 10, "budget": 8192},
                "hitl": {"timeout": 600, "timeout_policy": "interrupt", "site": {"timeout": 1, "timeout_policy": "reject"}}
            }))
            .unwrap();
        runtime.tools = Some(tools_save(tools));
        let before = swage_config::ResolvedConfig::default().runtime;
        let mut after = before.clone();
        runtime.apply(&mut after);
        partial.runtime.write_changes(&before, &after);

        let body = toml::to_string(&partial).expect("partial config should serialise");
        assert!(
            body.contains("[memory]"),
            "a declared section lands in the file: {body}"
        );
        assert!(body.contains("curator_idle_minutes = 25"));
        assert!(body.contains("[tools]"));
        assert!(body.contains("allow = [\"file_read\"]"));
        assert!(body.contains("deny = [\"shell\"]"));
        assert!(body.contains("[hitl]"));
        assert!(body.contains("timeout = 600"));
        assert!(body.contains("timeout_policy = \"interrupt\""));
        let reloaded = swage_config::validation::parse_and_validate(
            &body,
            std::path::Path::new("config.toml"),
        )
        .unwrap();
        let active = swage_config::merge::resolve(reloaded);
        let timer = swage_config::QuestionTimers::timer_for(
            &active.runtime.hitl,
            swage_protocol::client::question::QuestionKind::Site,
        )
        .unwrap();
        assert_eq!(timer.after.as_secs(), 1);
        assert_eq!(timer.policy, swage_core::ApprovalTimeoutPolicy::Reject);
        assert!(!body.contains("[sandbox]"));
        assert!(!body.contains("require_approval"));
        assert!(body.contains("[context]"));
        assert!(body.contains("assembly = \"compact\""));
        assert!(body.contains("budget = 8192"));
    }
    #[tokio::test(flavor = "multi_thread")]
    async fn image_scheme_settings_save_hot_apply_reload_and_refuse() {
        let storage = std::sync::Arc::new(crate::test_support::MockStorage::new());
        let state = AppState::for_test(
            storage.clone() as std::sync::Arc<dyn swage_storage::store::Storage>,
            storage as std::sync::Arc<dyn swage_storage::store::TopicStore>,
            std::sync::Arc::new(crate::test_support::MockProvider::new(vec![]))
                as std::sync::Arc<dyn swage_provider::LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        assert_eq!(
            load_settings(&state)
                .await
                .unwrap()
                .runtime
                .attachments
                .accepted_schemes,
            ["https", "data"]
        );
        let mut request = voice_settings_request(None);
        request.runtime.attachments = Some(swage_config::AttachmentsConfig {
            accepted_schemes: vec!["http".into()],
        });
        let response = save_settings(&state, request.clone()).await.unwrap();
        assert_eq!(response.runtime.attachments.accepted_schemes, ["http"]);
        assert_eq!(
            state.active_config().runtime.attachments.accepted_schemes,
            ["http"]
        );
        assert!(!state.restart_required().await.unwrap());
        let reloaded = swage_config::load_resolved_config_from(
            &state.config_root,
            &ScopeLocation::General,
            "default",
        )
        .unwrap();
        assert_eq!(reloaded.runtime.attachments.accepted_schemes, ["http"]);
        // Exercise the gate with the running setting, rather than only its saved representation.
        crate::turn::check_attachment_support(
            &crate::capabilities::WorkflowCapabilities::for_protocol(
                swage_config::Protocol::OpenAi,
            ),
            &state.active_config().runtime.attachments,
            &[swage_protocol::client::turn::MessageAttachment::ImageUrl {
                url: "http://example.test/a.png".into(),
            }],
        )
        .unwrap();
        for invalid in [vec![], vec!["https:".into()]] {
            request.runtime.attachments = Some(swage_config::AttachmentsConfig {
                accepted_schemes: invalid,
            });
            let error = save_settings(&state, request.clone())
                .await
                .expect_err("invalid policy must be refused");
            assert!(
                error.to_string().contains("attachments.accepted_schemes"),
                "{error}"
            );
            assert_eq!(
                state.active_config().runtime.attachments.accepted_schemes,
                ["http"]
            );
            let reloaded = swage_config::load_resolved_config_from(
                &state.config_root,
                &ScopeLocation::General,
                "default",
            )
            .unwrap();
            assert_eq!(reloaded.runtime.attachments.accepted_schemes, ["http"]);
        }
    }
}

#[cfg(test)]
pub(crate) mod config_write_pause {
    use std::sync::{LazyLock, Mutex};
    use tokio::sync::oneshot;

    use super::*;

    type Pause = (oneshot::Sender<()>, oneshot::Receiver<()>);
    static PAUSES: LazyLock<Mutex<HashMap<PathBuf, Pause>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    pub fn before_write(path: PathBuf) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (reached, waiting) = oneshot::channel();
        let (resume, released) = oneshot::channel();
        PAUSES.lock().unwrap().insert(path, (reached, released));
        (waiting, resume)
    }

    pub async fn wait(path: &std::path::Path) {
        let pause = PAUSES.lock().unwrap().remove(path);
        if let Some((reached, released)) = pause {
            reached.send(()).unwrap();
            released.await.unwrap();
        }
    }
}
