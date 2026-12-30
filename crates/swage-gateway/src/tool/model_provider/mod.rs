//! Granted tool for the model providers Settings configures and the models
//! each serves.
//!
//! A conversational front on the Settings document (`crate::settings`).
//! Every change is an edit handed to `settings::change_settings`, the entry
//! point the Settings page saves through: it reads the document under the
//! configuration write lock, validates and applies the edited whole as a
//! save from the page is, and records the change once, against the provider
//! addressed and the calling session.

mod definition;

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use swage_config::{CapabilitySource, InstructionLayout, Sourced};
use swage_core::{Effort, EffortCapability, ReasoningReplay, ToolError};
use swage_tool::{
    configuration, context::ToolContext, normalisation::without_ignored_arguments,
    session_policy::CallEffect,
};

use crate::config_change::{AgentCaller, RouteCaller};
use crate::error::ApiError;
use crate::settings::{
    ModelCapabilitiesConfig, ModelSettings, ProviderOverview, SettingsEdit, SettingsEntity,
    SettingsResponse, change_settings, configured_provider_protocol, load_settings,
    provider_overview,
};
use crate::tool::Given;

pub struct ModelProviderTool;

const NAME: &str = configuration::MODEL_PROVIDER.kind();

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    List,
    Update {
        provider: String,
        model: String,
        #[serde(default)]
        default_effort: Given<Effort>,
        #[serde(default)]
        instruction_layout: Given<InstructionLayout>,
        #[serde(default)]
        reasoning_replay: Given<ReasoningReplay>,
        #[serde(default)]
        accepts_supplied_reasoning: Given<bool>,
        #[serde(default)]
        drops_earlier_reasoning: Given<bool>,
        #[serde(default)]
        effort_change_costs_cache: Given<bool>,
        #[serde(default)]
        reads_images: Given<bool>,
        #[serde(default)]
        supports_tools: Given<bool>,
        #[serde(default)]
        several_tool_calls: Given<bool>,
        #[serde(default)]
        effort: Given<EffortCapability>,
        #[serde(default)]
        make_default: bool,
        #[serde(default)]
        make_light_work: Option<bool>,
    },
}

/// The Light work model as the tool reports it: null where none is chosen.
fn light_model(settings: &swage_protocol::client::settings::SettingsResponse) -> Option<&str> {
    (!settings.light_model.is_empty()).then_some(settings.light_model.as_str())
}

#[derive(Serialize)]
struct ProviderListing<'a> {
    #[serde(flatten)]
    provider: ProviderOverview<'a>,
    models: BTreeMap<&'a str, ModelListing<'a>>,
}

#[derive(Serialize)]
struct ModelListing<'a> {
    model_id: &'a str,
    aliases: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_preset: Option<&'a str>,
    /// The model's own settings, as Settings holds them.
    capabilities: &'a ModelCapabilitiesConfig,
    /// Whether the model is offered wherever a model is chosen; one the
    /// owner switched off is listed with what is set on it, and offered
    /// nowhere.
    offered: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    missing_from_listing: bool,
    #[serde(flatten)]
    in_force: InForce,
}

/// What a model is served with as Settings stand, each value beside where
/// it comes from: the model's own settings (`model`), its provider's model
/// listing (`listing`), a check of the model (`check`, or `not_known` where
/// it could not tell), or the default for its provider's protocol
/// (`protocol_default`). A value no source gives is null with a null source.
#[derive(Serialize)]
struct InForce {
    context_window: Option<u32>,
    context_window_source: Option<CapabilitySource>,
    output_limit: Option<u32>,
    output_limit_source: Option<OutputLimitSource>,
    default_effort: Option<Effort>,
    default_effort_source: Option<CapabilitySource>,
    /// Set where the model's reasoning only switches on or off.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    effort_switches_reasoning: bool,
    effort_levels: Vec<Effort>,
    instruction_layout: Option<InstructionLayout>,
    instruction_layout_source: Option<CapabilitySource>,
    reasoning_replay: ReasoningReplay,
    reasoning_replay_source: CapabilitySource,
    accepts_supplied_reasoning: bool,
    accepts_supplied_reasoning_source: CapabilitySource,
    drops_earlier_reasoning: bool,
    drops_earlier_reasoning_source: CapabilitySource,
    effort_change_costs_cache: bool,
    effort_change_costs_cache_source: CapabilitySource,
    reads_images: bool,
    reads_images_source: CapabilitySource,
    supports_tools: bool,
    supports_tools_source: CapabilitySource,
    several_tool_calls: Option<bool>,
    several_tool_calls_source: Option<CapabilitySource>,
    effort: Option<EffortCapability>,
    effort_source: Option<CapabilitySource>,
}

/// Where a model's output limit comes from: [`CapabilitySource`]'s three,
/// and the running provider, which gives a lower limit than the protocol
/// documents for a model where the model's endpoint has stated one.
#[derive(Serialize, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum OutputLimitSource {
    Model,
    Listing,
    Provider,
    ProtocolDefault,
}

impl InForce {
    /// The answers a turn on catalogue model `key` (`model`) reads
    /// (`swage_config::ModelEndpointConfig`). `adapter_limit` is the
    /// output limit the provider adapter serving the model gives it
    /// (`crate::startup::adapter_output_limit`).
    fn of(
        settings: &SettingsResponse,
        model: &ModelSettings,
        adapter_limit: Option<u32>,
    ) -> Result<Self, ApiError> {
        let provider = settings.providers.get(&model.provider_id).ok_or_else(|| {
            ApiError::internal(format!(
                "model's provider '{}' is not configured",
                model.provider_id
            ))
        })?;
        let protocol = configured_provider_protocol(&provider.protocol)?;
        let entry = swage_config::ModelEndpointConfig::from(model.clone());
        let (context_window, context_window_source) = split(entry.context_window_in_force());
        // A turn's request carries its model's generation preset's limit,
        // else the model's own, else its listing's, else what the provider
        // serving it gives: the running provider where it serves the model,
        // which may have learned a lower limit from the model's endpoint,
        // else what the protocol's adapter documents.
        let preset_limit = model
            .generation_preset
            .as_deref()
            .and_then(|preset| settings.generation_presets.get(preset))
            .and_then(|preset| preset.max_tokens);
        let documented = swage_provider::documented_output_limit(&protocol, &entry.model_id);
        let resolved = crate::turn::model_output_limit(
            preset_limit,
            Some(&entry),
            adapter_limit.or(documented),
        );
        let output_limit = resolved.map(|limit| limit.tokens);
        let output_limit_source = resolved.map(|limit| match limit.source {
            swage_core::OutputLimitSource::Caller | swage_core::OutputLimitSource::Catalogue => {
                OutputLimitSource::Model
            }
            swage_core::OutputLimitSource::Listing => OutputLimitSource::Listing,
            swage_core::OutputLimitSource::Adapter if Some(limit.tokens) != documented => {
                OutputLimitSource::Provider
            }
            swage_core::OutputLimitSource::Adapter => OutputLimitSource::ProtocolDefault,
        });
        let served_effort = entry.served_effort(&protocol);
        let (default_effort, default_effort_source) =
            served_default_effort(entry.default_effort_in_force(&protocol), &served_effort);
        let choices = served_effort.choices();
        let instruction_layout = entry
            .served_over(&protocol)
            .uses_chat_completions()
            .then_some(entry.capabilities.instruction_layout);
        let replay = entry.reasoning_replay_in_force(&protocol, None);
        let accepts = entry.accepts_supplied_reasoning(&protocol);
        let drops = entry.drops_earlier_reasoning(&protocol);
        let costs_cache = entry.effort_change_costs_cache(&protocol);
        let reads_images = entry.reads_images(&protocol);
        let several = entry.several_tool_calls();
        let effort = entry.effort_answer(&protocol);
        let supports_tools = entry.supports_tools(&protocol);
        Ok(Self {
            context_window,
            context_window_source,
            output_limit,
            output_limit_source,
            default_effort,
            default_effort_source,
            effort_switches_reasoning: choices.switch_on.is_some(),
            effort_levels: choices.levels,
            instruction_layout,
            instruction_layout_source: instruction_layout.map(|layout| match layout {
                InstructionLayout::Auto => CapabilitySource::ProtocolDefault,
                _ => CapabilitySource::Model,
            }),
            reasoning_replay: replay.value,
            reasoning_replay_source: replay.source,
            accepts_supplied_reasoning: accepts.answer,
            accepts_supplied_reasoning_source: accepts.source,
            drops_earlier_reasoning: drops.answer,
            drops_earlier_reasoning_source: drops.source,
            effort_change_costs_cache: costs_cache.answer,
            effort_change_costs_cache_source: costs_cache.source,
            reads_images: reads_images.answer,
            reads_images_source: reads_images.source,
            supports_tools: supports_tools.answer,
            supports_tools_source: supports_tools.source,
            several_tool_calls: several.as_ref().map(|a| a.answer),
            several_tool_calls_source: several.map(|a| a.source),
            effort_source: effort.as_ref().map(|a| a.source),
            effort: effort.map(|a| a.answer),
        })
    }
}

/// A model's default effort as a turn that starts on it is served it,
/// beside the source that holds it: a level the model lacks as the level it
/// is clamped to, null where no request carries it, and for a reasoning
/// switch the level asked, which reads as on unless it is `off`.
pub(super) fn served_default_effort(
    default: Option<Sourced<Effort>>,
    served: &swage_core::EffortCapability,
) -> (Option<Effort>, Option<CapabilitySource>) {
    let Some(Sourced { value, source }) = default else {
        return (None, None);
    };
    (swage_core::served_effort_level(value, served), Some(source))
}

/// A value and its source as two fields, each null where no source gives one.
fn split<T>(sourced: Option<Sourced<T>>) -> (Option<T>, Option<CapabilitySource>) {
    match sourced {
        Some(Sourced { value, source }) => (Some(value), Some(source)),
        None => (None, None),
    }
}

#[async_trait]
impl super::Tool for ModelProviderTool {
    fn effect(&self, params: &Value) -> CallEffect {
        if params.get("action").and_then(Value::as_str) == Some("list") {
            CallEffect::Observe
        } else {
            CallEffect::Act
        }
    }

    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        definition::DESCRIPTION
    }

    fn about_other_tools(&self) -> &[swage_tool::tool::AboutOtherTools] {
        definition::ABOUT_OTHER_TOOLS
    }

    fn describe_with_grants(
        &self,
        _: &[&swage_tool::operation::Operation],
        held: &dyn Fn(&str) -> bool,
    ) -> Option<(String, Value)> {
        // The topic grant lists agent_definition but cannot edit an agent.
        let grant = super::agent_definition::NAME;
        if held(grant) {
            return None;
        }
        let stretch = self
            .about_other_tools()
            .iter()
            .find(|s| s.tools.contains(&grant))?;
        Some((
            self.description().replacen(stretch.text, "", 1),
            self.parameters(),
        ))
    }

    fn parameters(&self) -> Value {
        definition::parameters()
    }

    fn normalise_call(&self, params: Value) -> Value {
        without_ignored_arguments(params, "action", definition::IGNORED)
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, context: &dyn ToolContext) -> Result<Value, ToolError> {
        let request = serde_json::from_value(params)
            .map_err(|error| super::invalid_configuration_call(NAME, error.to_string()))?;
        let state = super::require_gateway_state(
            context,
            NAME,
            "Model provider settings require a gateway session.",
        )?;
        match request {
            Request::List => {
                let _config_update = state.config_updates.lock().await;
                let settings = load_settings(state)
                    .await
                    .map_err(|error| super::configuration_call_error(NAME, error))?;
                let providers = settings
                    .providers
                    .iter()
                    .map(|(id, provider)| {
                        let models = settings
                            .models
                            .iter()
                            .filter(|(_, model)| model.provider_id == *id)
                            .map(|(model_id, model)| {
                                Ok((
                                    model_id.as_str(),
                                    ModelListing {
                                        model_id: &model.model_id,
                                        aliases: &model.aliases,
                                        generation_preset: model.generation_preset.as_deref(),
                                        capabilities: &model.capabilities,
                                        offered: model.offered,
                                        missing_from_listing: model.missing_from_listing,
                                        in_force: InForce::of(
                                            &settings,
                                            model,
                                            crate::startup::adapter_output_limit(state, model_id),
                                        )?,
                                    },
                                ))
                            })
                            .collect::<Result<_, ApiError>>()?;
                        Ok((
                            id,
                            ProviderListing {
                                provider: provider_overview(provider),
                                models,
                            },
                        ))
                    })
                    .collect::<Result<BTreeMap<_, _>, ApiError>>()
                    .map_err(|error| super::configuration_call_error(NAME, error))?;
                Ok(json!({
                    "providers": providers,
                    "default_model": settings.default_model,
                    "light_model": light_model(&settings),
                }))
            }
            Request::Update {
                provider,
                model,
                default_effort,
                instruction_layout,
                reasoning_replay,
                accepts_supplied_reasoning,
                drops_earlier_reasoning,
                effort_change_costs_cache,
                reads_images,
                supports_tools,
                several_tool_calls,
                effort,
                make_default,
                make_light_work,
            } => {
                if !make_default
                    && make_light_work.is_none()
                    && default_effort == Given::Absent
                    && instruction_layout == Given::Absent
                    && reasoning_replay == Given::Absent
                    && accepts_supplied_reasoning == Given::Absent
                    && drops_earlier_reasoning == Given::Absent
                    && effort_change_costs_cache == Given::Absent
                    && reads_images == Given::Absent
                    && supports_tools == Given::Absent
                    && several_tool_calls == Given::Absent
                    && effort == Given::Absent
                {
                    return Err(super::invalid_configuration_call(
                        NAME,
                        "update names nothing to change".into(),
                    ));
                }
                let caller = RouteCaller::from(AgentCaller::from_tool(NAME, context)?);
                let settings = change_settings(
                    state,
                    caller.config_change(),
                    SettingsEntity::ModelProvider(&provider),
                    |document| {
                        let endpoint = document.providers.get(&provider).ok_or_else(|| {
                            ApiError::validation(format!(
                                "no provider '{provider}'; list returns the configured provider ids"
                            ))
                        })?;
                        if reasoning_replay != Given::Absent
                            && !configured_provider_protocol(&endpoint.protocol)?.supports_reasoning_replay()
                        {
                            return Err(ApiError::validation(format!(
                                "Provider '{provider}' does not support Earlier reasoning."
                            )));
                        }
                        if reads_images == Given::Value(true)
                            && !configured_provider_protocol(&endpoint.protocol)?.carries_images()
                        {
                            return Err(ApiError::validation(format!(
                                "Provider '{provider}' cannot carry images, so model '{model}' cannot be set to read them."
                            )));
                        }
                        let mut summary = Vec::new();
                        let mut actions = Vec::new();
                        let entry = document
                            .models
                            .get_mut(&model)
                            .filter(|entry| entry.provider_id == provider)
                            .ok_or_else(|| {
                                ApiError::validation(format!(
                                    "provider '{provider}' serves no model '{model}'; list returns each provider's models"
                                ))
                            })?;
                        if make_light_work == Some(true) && !entry.offered {
                            return Err(ApiError::validation(format!(
                                "Model '{model}' is switched off, so it cannot be the Light work model; only the person switches it back on, in Settings."
                            )));
                        }
                        if default_effort != Given::Absent {
                            let effort = default_effort.into_option();
                            entry.default_effort = effort;
                            summary.push(match effort {
                                Some(level) => format!("Default effort of model {model} set to {level}"),
                                None => format!("Default effort of model {model} cleared"),
                            });
                            actions.push("set_model_default_effort");
                        }
                        if instruction_layout != Given::Absent {
                            let layout = instruction_layout.into_option().unwrap_or_default();
                            entry.capabilities.instruction_layout = layout;
                            let label = match layout {
                                InstructionLayout::Auto => "Automatic",
                                InstructionLayout::SingleSystem => "One system message",
                                InstructionLayout::InUserMessage => "In a user message",
                            };
                            summary.push(format!("Instruction layout for {model}: {label}"));
                            actions.push("set_model_instruction_layout");
                        }
                        if reasoning_replay != Given::Absent {
                            let replay = reasoning_replay.into_option();
                            entry.capabilities.reasoning_replay = replay;
                            summary.push(match replay {
                                Some(reach) => format!("Earlier reasoning of model {model} set to {reach}"),
                                None => format!("Earlier reasoning of model {model} returned to its listing or provider default"),
                            });
                            actions.push("set_model_reasoning_replay");
                        }
                        if accepts_supplied_reasoning != Given::Absent {
                            let answer = accepts_supplied_reasoning.into_option();
                            entry.capabilities.accepts_supplied_reasoning = answer;
                            summary.push(match answer {
                                Some(true) => format!("Supplied reasoning of model {model} set to accepted"),
                                Some(false) => format!("Supplied reasoning of model {model} set to not accepted"),
                                None => format!("Supplied reasoning of model {model} returned to its listing or protocol default"),
                            });
                            actions.push("set_model_accepts_supplied_reasoning");
                        }
                        if drops_earlier_reasoning != Given::Absent {
                            let answer = drops_earlier_reasoning.into_option();
                            entry.capabilities.drops_earlier_reasoning = answer;
                            summary.push(match answer {
                                Some(true) => format!("Reasoning before the last message of model {model} set to dropped"),
                                Some(false) => format!("Reasoning before the last message of model {model} set to kept"),
                                None => format!("Reasoning before the last message of model {model} returned to the protocol default"),
                            });
                            actions.push("set_model_drops_earlier_reasoning");
                        }
                        if effort_change_costs_cache != Given::Absent {
                            let answer = effort_change_costs_cache.into_option();
                            entry.capabilities.effort_change_costs_cache = answer;
                            summary.push(match answer {
                                Some(true) => format!("Prompt cache after an effort change of model {model} set to lost"),
                                Some(false) => format!("Prompt cache after an effort change of model {model} set to kept"),
                                None => format!("Prompt cache after an effort change of model {model} returned to the model's default"),
                            });
                            actions.push("set_model_effort_change_costs_cache");
                        }
                        if reads_images != Given::Absent {
                            let answer = reads_images.into_option();
                            entry.capabilities.reads_images = answer;
                            summary.push(match answer {
                                Some(true) => format!("Reads images of model {model} set to yes"),
                                Some(false) => format!("Reads images of model {model} set to no"),
                                None => format!("Reads images of model {model} returned to its listing or protocol default"),
                            });
                            actions.push("set_model_reads_images");
                        }
                        if several_tool_calls != Given::Absent {
                            entry.capabilities.several_tool_calls = several_tool_calls.into_option();
                            summary.push(format!("Multiple tool calls for {model}: {}", match entry.capabilities.several_tool_calls {
                                Some(true) => "supported", Some(false) => "unsupported", None => "automatic",
                            }));
                            actions.push("set_model_several_tool_calls");
                        }
                        if effort != Given::Absent {
                            entry.capabilities.effort = effort.into_option();
                            summary.push(format!("Effort control for {model}: {}", match &entry.capabilities.effort {
                                Some(control) => serde_json::to_string(control).map_err(|error| ApiError::internal(error.to_string()))?,
                                None => "automatic".into(),
                            }));
                            actions.push("set_model_effort");
                        }
                        if supports_tools != Given::Absent {
                            let answer = supports_tools.into_option();
                            entry.capabilities.supports_tools = answer;
                            summary.push(match answer {
                                Some(true) => format!("Takes tools of model {model} set to yes"),
                                Some(false) => format!("Takes tools of model {model} set to no"),
                                None => format!("Takes tools of model {model} returned to its listing or protocol default"),
                            });
                            actions.push("set_model_supports_tools");
                        }
                        if make_default {
                            // Making a model the default is the owner's
                            // choice, the model Swage chose included.
                            if document.default_model == model && document.default_model_automatic {
                                summary.push(format!("Made {model} the owner's default model"));
                            } else if document.default_model != model {
                                summary.push(format!("Default model set to {model}"));
                            }
                            document.default_model.clone_from(&model);
                            document.default_model_automatic = false;
                            document.default_provider.clone_from(&provider);
                            actions.push("set_default_model");
                        }
                        let is_light = document.light_model.as_deref() == Some(model.as_str());
                        match make_light_work {
                            Some(true) => {
                                if !is_light {
                                    summary.push(format!("Light work model set to {model}"));
                                }
                                document.light_model = Some(model.clone());
                                actions.push("set_light_work_model");
                            }
                            // False clears the Light work model only where
                            // this model is it, and is otherwise no change.
                            Some(false) if is_light => {
                                summary.push(format!("Light work model {model} cleared"));
                                document.light_model = Some(String::new());
                                actions.push("clear_light_work_model");
                            }
                            Some(false) | None => {}
                        }
                        let action = match actions.as_slice() {
                            [action] => action,
                            _ => "update_model_settings",
                        };
                        Ok(SettingsEdit { action, summary: summary.join(". ") })
                    },
                )
                .await
                .map_err(|error| super::configuration_call_error(NAME, error))?;
                let entry = settings.models.get(&model).ok_or_else(|| {
                    super::configuration_call_error(
                        NAME,
                        ApiError::internal(format!("model '{model}' is missing after its update")),
                    )
                })?;
                // This save has just rebuilt the adapter. Report that
                // generation, even if another request has since changed it.
                let in_force = InForce::of(&settings, entry, None)
                    .map_err(|error| super::configuration_call_error(NAME, error))?;
                let mut result = json!({
                    "provider": provider,
                    "model": model,
                    "capabilities": entry.capabilities,
                    "default_model": settings.default_model,
                    "light_model": light_model(&settings),
                });
                let in_force = serde_json::to_value(in_force).map_err(|error| {
                    super::configuration_call_error(NAME, ApiError::internal(error.to_string()))
                })?;
                if let (Value::Object(result), Value::Object(in_force)) = (&mut result, in_force) {
                    result.extend(in_force);
                }
                Ok(result)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::{SessionStore, SqliteStorage, Storage, TopicStore};
    use swage_tool::context::MockToolContext;
    use uuid::Uuid;

    use super::*;
    use crate::state::AppState;
    use crate::test_support::SwageHomeGuard;
    use crate::tool::Tool;
    use crate::tool_executor::GatewayToolContext;

    /// A gateway whose Settings hold one provider serving one model, and the
    /// context a turn of one session would hand the tool.
    async fn configured_session() -> (GatewayToolContext, AppState, Uuid, SwageHomeGuard) {
        configured_session_on("openai").await
    }

    async fn configured_session_on(
        protocol: &str,
    ) -> (GatewayToolContext, AppState, Uuid, SwageHomeGuard) {
        let home = SwageHomeGuard::new();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let fast_control = if protocol == "google" {
            json!({"control":"budget", "min_tokens":1, "max_tokens":24576, "can_disable":true})
        } else {
            json!({"control":"levels", "levels":["low","medium","high"], "can_disable":false})
        };
        let document = serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {
                "local": {"protocol": protocol, "base_url": "http://127.0.0.1:65535/v1"},
                "other": {"protocol": "openai", "base_url": "https://fixture-user:fixture-password@127.0.0.1:65534/v1?token=fixture-token", "api_key_env": "SWAGE_TEST_OTHER_KEY"}
            },
            "default_model": "local:fast",
            "models": {
                "local:fast": {"provider_id": "local", "model_id": "fast-wire", "aliases": [], "capabilities": {"effort": fast_control}},
                "local:plain": {"provider_id": "local", "model_id": "plain-wire", "aliases": []},
                "other:fast": {"provider_id": "other", "model_id": "other-wire", "aliases": [], "capabilities": {"effort": {"control": "levels", "levels": ["low", "medium", "high"], "can_disable": false}}}
            },
            "generation_presets": {},
        }))
        .unwrap();
        crate::settings::save_settings(&state, document)
            .await
            .unwrap();
        let base = MockToolContext {
            agent_id: session.agent_id.clone(),
            session_id: session.id.to_string(),
            working_directory: std::env::temp_dir(),
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let context = GatewayToolContext::new(&base, ws_tx, storage as Arc<dyn Storage>)
            .with_app_state(Some(state.clone()));
        (context, state, session.id, home)
    }

    async fn provider_changes(state: &AppState) -> Vec<swage_storage::AuditEvent> {
        state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.entity_kind == NAME && event.metadata["source"] == NAME)
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn google_budget_reports_the_positive_range_used_for_named_efforts() {
        let (context, _, _, _home) = configured_session_on("google").await;
        let update = |max_tokens| {
            json!({
                "action":"update","provider":"local","model":"local:plain",
                "effort":{"control":"budget","min_tokens":0,"max_tokens":max_tokens,"can_disable":false},
                "default_effort":"minimal"
            })
        };
        assert!(
            ModelProviderTool
                .execute(update(0), &context)
                .await
                .is_err()
        );
        let changed = ModelProviderTool
            .execute(update(24576), &context)
            .await
            .unwrap();
        let listed = ModelProviderTool
            .execute(json!({"action":"list"}), &context)
            .await
            .unwrap();
        for row in [
            &changed,
            &listed["providers"]["local"]["models"]["local:plain"],
        ] {
            assert_eq!(row["capabilities"]["effort"]["min_tokens"], 0);
            assert_eq!(row["effort"]["min_tokens"], 1);
            assert_eq!(row["default_effort"], "minimal");
            assert!(
                !row["effort_levels"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("off"))
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn off_only_accepts_off_and_clears_without_promising_on() {
        let (context, _, _, _home) = configured_session_on("anthropic").await;
        let change = |control: Value, default: Value| {
            json!({
                "action":"update","provider":"local","model":"local:plain",
                "effort":control, "default_effort":default
            })
        };
        let control = json!({"control":"off_only"});
        assert!(
            ModelProviderTool
                .execute(change(control.clone(), json!("high")), &context)
                .await
                .is_err()
        );
        let changed = ModelProviderTool
            .execute(change(control.clone(), json!("off")), &context)
            .await
            .unwrap();
        let listed = ModelProviderTool
            .execute(json!({"action":"list"}), &context)
            .await
            .unwrap();
        for row in [
            &changed,
            &listed["providers"]["local"]["models"]["local:plain"],
        ] {
            assert_eq!(row["effort"], control);
            assert_eq!(row["effort_levels"], json!(["off"]));
            assert!(row.get("effort_switches_reasoning").is_none());
            assert_eq!(row["default_effort"], "off");
        }
        let cleared = ModelProviderTool
            .execute(change(Value::Null, Value::Null), &context)
            .await
            .unwrap();
        assert_eq!(cleared["effort"], Value::Null);
        assert_eq!(cleared["default_effort"], Value::Null);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn capability_overrides_are_reported_and_clear_together() {
        let (context, _state, _, _home) = configured_session().await;
        let update = |effort: Value, several: Value| {
            json!({
                "action":"update", "provider":"local", "model":"local:plain",
                "effort": effort, "several_tool_calls": several
            })
        };
        let control = json!({"control":"levels","levels":["high"],"can_disable":false});
        let changed = ModelProviderTool
            .execute(update(control.clone(), json!(true)), &context)
            .await
            .unwrap();
        assert!(
            ModelProviderTool
                .execute(
                    update(
                        json!({"control":"levels","levels":[],"can_disable":true}),
                        json!(false)
                    ),
                    &context
                )
                .await
                .is_err()
        );
        let listed = ModelProviderTool
            .execute(json!({"action":"list"}), &context)
            .await
            .unwrap();
        for row in [
            &changed,
            &listed["providers"]["local"]["models"]["local:plain"],
        ] {
            assert_eq!(row["effort"], control);
            assert_eq!(row["capabilities"]["effort"], control);
            assert_eq!(row["effort_source"], "model");
            assert_eq!(row["several_tool_calls"], true);
            assert_eq!(row["several_tool_calls_source"], "model");
        }
        let cleared = ModelProviderTool
            .execute(update(Value::Null, Value::Null), &context)
            .await
            .unwrap();
        assert_eq!(cleared["effort"], Value::Null);
        assert_eq!(cleared["several_tool_calls"], Value::Null);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_default_effort_change_is_applied_and_recorded_against_its_provider() {
        let (context, state, session_id, _home) = configured_session().await;
        let update = json!({
            "action": "update", "provider": "local", "model": "local:fast", "default_effort": "high"
        });

        let changed = ModelProviderTool
            .execute(update.clone(), &context)
            .await
            .unwrap();

        assert_eq!(changed["default_effort"], "high");
        assert_eq!(
            state.active_config().models.entries["local:fast"].default_effort,
            Some(Effort::High)
        );
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 1);
        let change = &changes[0];
        assert_eq!(change.event_kind, "configuration_change");
        assert_eq!(change.entity_id, "local");
        assert_eq!(change.session_id, Some(session_id));
        assert_eq!(change.metadata["source"], NAME);
        assert_eq!(change.metadata["action"], "set_model_default_effort");
        let effort =
            |state: &str| &change.metadata[state]["models"]["local:fast"]["default_effort"];
        assert!(effort("prior_state").is_null());
        assert_eq!(effort("new_state"), "high");
        assert_eq!(
            change.metadata["changes"],
            json!([{
                "path": ["models", "local:fast", "default_effort"],
                "label": "Models › local:fast › Default effort",
                "prior": null,
                "new": "high",
            }])
        );

        // The same value again changes nothing, so nothing more is recorded.
        ModelProviderTool.execute(update, &context).await.unwrap();
        assert_eq!(provider_changes(&state).await.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn list_says_which_models_are_offered_and_which_switched_off() {
        let (context, state, _session_id, _home) = configured_session().await;
        crate::settings::change_settings(
            &state,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            crate::settings::SettingsEntity::Document,
            |document| {
                document.models.get_mut("local:plain").unwrap().offered = false;
                Ok(crate::settings::SettingsEdit {
                    action: "update_model",
                    summary: "switched off".into(),
                })
            },
        )
        .await
        .unwrap();

        let listed = ModelProviderTool
            .execute(json!({"action": "list"}), &context)
            .await
            .unwrap();
        let models = &listed["providers"]["local"]["models"];
        assert_eq!(models["local:plain"]["offered"], false);
        assert_eq!(models["local:fast"]["offered"], true);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_switched_off_model_cannot_become_the_default_but_its_other_settings_change() {
        let (context, state, _session_id, _home) = configured_session().await;
        crate::settings::change_settings(
            &state,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            crate::settings::SettingsEntity::Document,
            |document| {
                document.models.get_mut("local:plain").unwrap().offered = false;
                Ok(crate::settings::SettingsEdit {
                    action: "update_model",
                    summary: "switched off".into(),
                })
            },
        )
        .await
        .unwrap();
        let default_before = state.active_config().models.default.clone();

        let error = ModelProviderTool
            .execute(
                json!({
                    "action": "update", "provider": "local", "model": "local:plain",
                    "make_default": true, "supports_tools": false
                }),
                &context,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("which is switched off"), "{error}");
        let plain = || state.active_config().models.withheld["local:plain"].clone();
        assert_eq!(state.active_config().models.default, default_before);
        assert_eq!(plain().capabilities.supports_tools, None);
        assert!(provider_changes(&state).await.is_empty());

        let changed = ModelProviderTool
            .execute(
                json!({
                    "action": "update", "provider": "local", "model": "local:plain",
                    "supports_tools": false
                }),
                &context,
            )
            .await
            .unwrap();
        assert_eq!(changed["supports_tools"], false);
        assert_eq!(plain().capabilities.supports_tools, Some(false));
        assert_eq!(provider_changes(&state).await.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_light_work_model_is_set_listed_and_cleared_only_for_itself() {
        let (context, state, _session_id, _home) = configured_session().await;
        let light = || state.active_config().models.light.clone();
        let update = |model: &str, make_light_work: bool| {
            json!({
                "action": "update", "provider": "local", "model": model,
                "make_light_work": make_light_work
            })
        };

        let listed = ModelProviderTool
            .execute(json!({"action": "list"}), &context)
            .await
            .unwrap();
        assert!(listed["light_model"].is_null(), "{listed}");

        let set = ModelProviderTool
            .execute(update("local:plain", true), &context)
            .await
            .unwrap();
        assert_eq!(set["light_model"], "local:plain");
        assert_eq!(light(), "local:plain");
        let changes = provider_changes(&state).await;
        assert_eq!(
            changes.len(),
            1,
            "one record, against the provider serving the model"
        );
        assert_eq!(changes[0].metadata["action"], "set_light_work_model");

        // False given for another model changes nothing.
        let other = ModelProviderTool
            .execute(update("local:fast", false), &context)
            .await
            .unwrap();
        assert_eq!(other["light_model"], "local:plain");
        assert_eq!(light(), "local:plain");
        assert_eq!(provider_changes(&state).await.len(), 1);

        let cleared = ModelProviderTool
            .execute(update("local:plain", false), &context)
            .await
            .unwrap();
        assert!(cleared["light_model"].is_null(), "{cleared}");
        assert!(light().is_empty());
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 2);
        assert!(
            changes
                .iter()
                .any(|change| change.metadata["action"] == "clear_light_work_model")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_switched_off_model_cannot_become_the_light_work_model() {
        let (context, state, _session_id, _home) = configured_session().await;
        crate::settings::change_settings(
            &state,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            crate::settings::SettingsEntity::Document,
            |document| {
                document.models.get_mut("local:plain").unwrap().offered = false;
                Ok(crate::settings::SettingsEdit {
                    action: "update_model",
                    summary: "switched off".into(),
                })
            },
        )
        .await
        .unwrap();

        let error = ModelProviderTool
            .execute(
                json!({
                    "action": "update", "provider": "local", "model": "local:plain",
                    "make_light_work": true
                }),
                &context,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("switched off"), "{error}");
        assert!(state.active_config().models.light.is_empty());
        assert!(provider_changes(&state).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_default_effort_no_request_would_carry_is_refused() {
        let (context, state, _session_id, _home) = configured_session().await;
        let error = ModelProviderTool
            .execute(
                json!({
                    "action": "update", "provider": "local", "model": "local:plain", "default_effort": "high"
                }),
                &context,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("model 'local:plain'") && error.contains("remove the setting"),
            "{error}"
        );
        assert_eq!(
            state.active_config().models.entries["local:plain"].default_effort,
            None
        );
        assert!(provider_changes(&state).await.is_empty());
    }

    /// Making the model Swage chose the default makes it the owner's.
    #[tokio::test(flavor = "multi_thread")]
    async fn making_swages_default_the_default_makes_it_the_owners() {
        let (context, state, _session_id, _home) = configured_session().await;
        crate::settings::change_settings(
            &state,
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
            crate::settings::SettingsEntity::Document,
            |document| {
                document.default_model_automatic = true;
                Ok(crate::settings::SettingsEdit {
                    action: "save_settings",
                    summary: "left the default to Swage".into(),
                })
            },
        )
        .await
        .unwrap();
        assert!(state.active_config().models.default_is_automatic());

        let dispatcher =
            crate::tool::ToolDispatcher::allow_all([Arc::new(ModelProviderTool) as Arc<dyn Tool>]);
        dispatcher
            .dispatch(
                NAME,
                json!({
                    "action": "update", "provider": "local", "model": "local:fast",
                    "make_default": true
                }),
                &context,
                context.agent_id(),
            )
            .await
            .unwrap();
        let config = state.active_config();
        assert_eq!(config.models.default, "local:fast");
        assert!(!config.models.default_is_automatic());
        // The change is in the audit trail, though only whose choice the
        // default is changed.
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 1, "{changes:?}");
        assert_eq!(
            changes[0].summary,
            "Made local:fast the owner's default model"
        );
        assert_eq!(
            changes[0].metadata["prior_state"]["default_model_automatic"],
            true
        );
        assert_eq!(
            changes[0].metadata["new_state"]["default_model_automatic"],
            false
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn provider_list_and_defaults_use_the_live_settings_catalogue() {
        let (context, state, session_id, _home) = configured_session().await;

        let dispatcher =
            crate::tool::ToolDispatcher::allow_all([Arc::new(ModelProviderTool) as Arc<dyn Tool>]);
        let dispatch = |params| dispatcher.dispatch(NAME, params, &context, context.agent_id());
        let before = dispatch(json!({"action": "list"})).await.unwrap().result;
        let padded = dispatch(json!({
            "action": "list", "provider": "", "model": "",
            "default_effort": "", "make_default": null
        }))
        .await
        .unwrap();
        assert_eq!(padded.result, before);
        assert_eq!(
            before["providers"]["other"]["models"]["other:fast"]["model_id"],
            "other-wire"
        );
        assert_eq!(before["providers"]["other"]["has_credential"], true);
        assert_eq!(
            before["providers"]["other"]["base_url"],
            "https://127.0.0.1:65534"
        );
        assert!(!before.to_string().contains("SWAGE_TEST_OTHER_KEY"));

        let provider_only = json!({"action": "update", "provider": "other", "make_default": true});
        assert!(dispatch(provider_only).await.is_err());
        dispatch(json!({
            "action": "update", "provider": "other", "model": "other:fast",
            "make_default": true, "default_effort": "low"
        }))
        .await
        .unwrap();
        let after = dispatch(json!({"action": "list"})).await.unwrap().result;
        assert!(after.get("default_provider").is_none());
        assert_eq!(after["default_model"], "other:fast");
        assert_eq!(
            after["providers"]["other"]["models"]["other:fast"]["default_effort"],
            "low"
        );

        // The provider that gained the default and the one that lost it.
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 2);
        let provider_change = changes
            .iter()
            .find(|change| change.entity_id == "other")
            .unwrap();
        assert_eq!(provider_change.session_id, Some(session_id));
        let lost = changes
            .iter()
            .find(|change| change.entity_id == "local")
            .unwrap();
        assert_eq!(lost.session_id, Some(session_id));
        assert_eq!(lost.metadata["prior_state"]["default_model"], "local:fast");
        assert_eq!(lost.metadata["new_state"]["default_model"], "other:fast");
        assert_eq!(state.active_config().providers.default, "other");
        let record = provider_change.metadata.to_string();
        for credential in ["fixture-password", "fixture-token"] {
            assert!(!record.contains(credential));
        }
        let model_change = changes
            .iter()
            .find(|change| change.metadata["new_state"]["default_model"] == "other:fast")
            .unwrap();
        assert_eq!(
            model_change.metadata["prior_state"]["default_model"],
            "local:fast"
        );
    }

    /// The description lists by name the protocols that carry no images and
    /// send no reasoning back, which has to be all of them.
    #[test]
    fn every_protocol_that_carries_no_images_or_reasoning_is_named() {
        use swage_config::Protocol;

        let parameters = definition::parameters();
        let told = [
            definition::DESCRIPTION,
            parameters["properties"]["reasoning_replay"]["description"]
                .as_str()
                .unwrap(),
            parameters["properties"]["reads_images"]["description"]
                .as_str()
                .unwrap(),
        ];
        for protocol in [
            Protocol::OpenAi,
            Protocol::OpenAiResponses,
            Protocol::Anthropic,
            Protocol::Google,
            Protocol::OpenRouter,
            Protocol::Codex,
            Protocol::Antigravity,
            Protocol::ClaudeSubscription,
            Protocol::Plugin,
        ] {
            assert_eq!(
                protocol.carries_images(),
                protocol.supports_reasoning_replay(),
                "{protocol:?}: the description names one list for both"
            );
            if !protocol.carries_images() {
                let name = serde_json::to_value(&protocol).unwrap();
                let name = format!("`{}`", name.as_str().unwrap());
                assert!(told.iter().all(|text| text.contains(&name)), "{name}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn earlier_reasoning_updates_are_refused_where_none_can_be_sent_back() {
        let (context, state, _session_id, _home) = configured_session().await;
        for protocol in [
            swage_config::Protocol::Plugin,
            swage_config::Protocol::Codex,
            swage_config::Protocol::Antigravity,
            swage_config::Protocol::ClaudeSubscription,
        ] {
            let mut config = state.active_config();
            config.providers.entries.get_mut("local").unwrap().protocol = protocol;
            config
                .models
                .entries
                .get_mut("local:fast")
                .unwrap()
                .capabilities
                .reasoning_replay = Some(ReasoningReplay::EveryRequest);
            state.replace_runtime(
                config,
                state.active_provider(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
            );

            for setting in [json!("tool_rounds"), Value::Null] {
                let error = ModelProviderTool
                    .execute(
                        json!({
                            "action": "update", "provider": "local", "model": "local:fast",
                            "reasoning_replay": setting, "default_effort": "high"
                        }),
                        &context,
                    )
                    .await
                    .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("does not support Earlier reasoning")
                );
            }
            let model = &state.active_config().models.entries["local:fast"];
            assert_eq!(
                model.capabilities.reasoning_replay,
                Some(ReasoningReplay::EveryRequest)
            );
            assert_eq!(model.default_effort, None);
            let listing = ModelProviderTool
                .execute(json!({"action": "list"}), &context)
                .await
                .unwrap();
            assert_eq!(
                listing["providers"]["local"]["models"]["local:fast"]["reasoning_replay"],
                "off"
            );
        }
        assert!(provider_changes(&state).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn instruction_layout_is_set_listed_and_cleared_by_the_granted_tool() {
        let (context, state, _session_id, _home) = configured_session().await;
        let update = |value: Value| {
            let args = json!({
                "action": "update", "provider": "local", "model": "local:fast",
                "instruction_layout": value
            });
            let schema = ModelProviderTool.parameters();
            let validation = swage_tool::validation::validate_tool_schema(NAME, &schema, &args);
            assert_eq!(validation.is_ok(), args["instruction_layout"] != "unknown");
            ModelProviderTool.execute(args, &context)
        };
        for layout in ["single_system", "in_user_message"] {
            let changed = update(json!(layout)).await.unwrap();
            assert_eq!(changed["capabilities"]["instruction_layout"], layout);
            assert_eq!(changed["instruction_layout"], layout);
            assert_eq!(changed["instruction_layout_source"], "model");
            let listing = ModelProviderTool
                .execute(json!({"action":"list"}), &context)
                .await
                .unwrap();
            let models = &listing["providers"]["local"]["models"];
            assert_eq!(
                models["local:fast"]["capabilities"]["instruction_layout"],
                layout
            );
            assert!(models["local:plain"]["capabilities"]["instruction_layout"].is_null());
        }
        assert!(update(json!("unknown")).await.is_err());
        let reset = update(Value::Null).await.unwrap();
        assert!(reset["capabilities"]["instruction_layout"].is_null());
        assert_eq!(reset["instruction_layout"], "auto");
        assert_eq!(reset["instruction_layout_source"], "protocol_default");
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 3);
        assert_eq!(
            changes[0].metadata["action"],
            "set_model_instruction_layout"
        );
        assert_eq!(
            changes[0].metadata["changes"][0]["label"],
            "Models › local:fast › Instruction layout"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn earlier_reasoning_is_listed_as_in_force_and_changed_or_returned_to_the_default() {
        let (context, state, _session_id, _home) = configured_session().await;
        let in_force = |listing: &Value| {
            let model = &listing["providers"]["local"]["models"]["local:fast"];
            (
                model["reasoning_replay"].clone(),
                model["reasoning_replay_source"].clone(),
            )
        };
        let list = || ModelProviderTool.execute(json!({"action": "list"}), &context);
        let update = |reasoning_replay: Value| {
            ModelProviderTool.execute(
                json!({
                    "action": "update", "provider": "local", "model": "local:fast",
                    "reasoning_replay": reasoning_replay
                }),
                &context,
            )
        };

        assert_eq!(
            in_force(&list().await.unwrap()),
            (json!("every_request"), json!("protocol_default"))
        );

        let changed = update(json!("tool_rounds")).await.unwrap();
        assert_eq!(changed["reasoning_replay"], "tool_rounds");
        assert_eq!(changed["reasoning_replay_source"], "model");
        assert_eq!(changed["default_model"], "local:fast");
        assert_eq!(
            state.active_config().models.entries["local:fast"]
                .capabilities
                .reasoning_replay,
            Some(ReasoningReplay::ToolRounds)
        );
        assert_eq!(
            in_force(&list().await.unwrap()),
            (json!("tool_rounds"), json!("model"))
        );
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].metadata["action"], "set_model_reasoning_replay");
        assert_eq!(
            changes[0].metadata["changes"],
            json!([{
                "path": ["models", "local:fast", "capabilities", "reasoning_replay"],
                "label": "Models › local:fast › Earlier reasoning",
                "prior": null,
                "new": "tool_rounds",
            }])
        );

        let cleared = update(Value::Null).await.unwrap();
        assert_eq!(cleared["reasoning_replay"], "every_request");
        assert_eq!(cleared["reasoning_replay_source"], "protocol_default");
        assert_eq!(
            state.active_config().models.entries["local:fast"]
                .capabilities
                .reasoning_replay,
            None
        );
        assert_eq!(provider_changes(&state).await.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn supplied_reasoning_answers_are_listed_with_their_source_and_set_or_cleared() {
        let (context, state, _session_id, _home) = configured_session().await;
        let in_force = |listing: &Value| {
            let model = &listing["providers"]["local"]["models"]["local:plain"];
            [
                "accepts_supplied_reasoning",
                "accepts_supplied_reasoning_source",
                "drops_earlier_reasoning",
                "drops_earlier_reasoning_source",
            ]
            .map(|field| model[field].clone())
        };
        let list = || ModelProviderTool.execute(json!({"action": "list"}), &context);
        let update = |arguments: Value| {
            let mut call = json!({"action": "update", "provider": "local", "model": "local:plain"});
            call.as_object_mut()
                .unwrap()
                .extend(arguments.as_object().unwrap().clone());
            ModelProviderTool.execute(call, &context)
        };

        // The local provider speaks Chat Completions, whose defaults are
        // that supplied reasoning is taken and earlier reasoning dropped.
        assert_eq!(
            in_force(&list().await.unwrap()),
            [
                json!(true),
                json!("protocol_default"),
                json!(true),
                json!("protocol_default")
            ]
        );

        let changed = update(json!({
            "accepts_supplied_reasoning": false, "drops_earlier_reasoning": false
        }))
        .await
        .unwrap();
        assert_eq!(changed["accepts_supplied_reasoning"], false);
        assert_eq!(changed["accepts_supplied_reasoning_source"], "model");
        assert_eq!(changed["drops_earlier_reasoning"], false);
        assert_eq!(changed["drops_earlier_reasoning_source"], "model");
        let capabilities = state.active_config().models.entries["local:plain"]
            .capabilities
            .clone();
        assert_eq!(capabilities.accepts_supplied_reasoning, Some(false));
        assert_eq!(capabilities.drops_earlier_reasoning, Some(false));
        assert_eq!(
            in_force(&list().await.unwrap()),
            [json!(false), json!("model"), json!(false), json!("model")]
        );
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].metadata["action"], "update_model_settings");
        for named in [
            "Supplied reasoning of model local:plain set to not accepted",
            "Reasoning before the last message of model local:plain set to kept",
        ] {
            assert!(
                changes[0].summary.contains(named),
                "{named} missing from {}",
                changes[0].summary
            );
        }
        let labels: Vec<_> = changes[0].metadata["changes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|change| change["label"].clone())
            .collect();
        assert!(labels.contains(&json!("Models › local:plain › Supplied reasoning")));
        assert!(labels.contains(&json!(
            "Models › local:plain › Reasoning before the last message"
        )));

        let cleared = update(json!({"accepts_supplied_reasoning": null}))
            .await
            .unwrap();
        assert_eq!(cleared["accepts_supplied_reasoning"], true);
        assert_eq!(
            cleared["accepts_supplied_reasoning_source"],
            "protocol_default"
        );
        assert_eq!(cleared["drops_earlier_reasoning_source"], "model");
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 2);
        assert!(
            changes
                .iter()
                .any(|change| change.metadata["action"] == "set_model_accepts_supplied_reasoning")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn whether_an_effort_change_costs_the_cache_is_listed_with_its_source_and_set_or_cleared()
    {
        let (context, state, _session_id, _home) = configured_session().await;
        let in_force = |listing: &Value| {
            let model = &listing["providers"]["local"]["models"]["local:plain"];
            (
                model["effort_change_costs_cache"].clone(),
                model["effort_change_costs_cache_source"].clone(),
            )
        };
        let list = || ModelProviderTool.execute(json!({"action": "list"}), &context);
        let update = |answer: Value| {
            ModelProviderTool.execute(
                json!({
                    "action": "update", "provider": "local", "model": "local:plain",
                    "effort_change_costs_cache": answer,
                }),
                &context,
            )
        };

        // `plain-wire` on a Chat Completions endpoint names no Claude model,
        // so its default is that the cache outlasts a change of effort.
        assert_eq!(
            in_force(&list().await.unwrap()),
            (json!(false), json!("protocol_default"))
        );

        let changed = update(json!(true)).await.unwrap();
        assert_eq!(changed["effort_change_costs_cache"], true);
        assert_eq!(changed["effort_change_costs_cache_source"], "model");
        assert_eq!(
            state.active_config().models.entries["local:plain"]
                .capabilities
                .effort_change_costs_cache,
            Some(true)
        );
        assert_eq!(
            in_force(&list().await.unwrap()),
            (json!(true), json!("model"))
        );
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 1);
        assert_eq!(
            changes[0].metadata["action"],
            "set_model_effort_change_costs_cache"
        );
        assert_eq!(
            changes[0].metadata["changes"],
            json!([{
                "path": ["models", "local:plain", "capabilities", "effort_change_costs_cache"],
                "label": "Models › local:plain › Prompt cache after an effort change",
                "prior": null,
                "new": true,
            }])
        );

        let cleared = update(Value::Null).await.unwrap();
        assert_eq!(cleared["effort_change_costs_cache"], false);
        assert_eq!(
            cleared["effort_change_costs_cache_source"],
            "protocol_default"
        );
        assert_eq!(
            state.active_config().models.entries["local:plain"]
                .capabilities
                .effort_change_costs_cache,
            None
        );
        assert_eq!(provider_changes(&state).await.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn whether_a_model_reads_images_is_listed_with_its_source_and_set_or_cleared() {
        let (context, state, _session_id, _home) = configured_session().await;
        let in_force = |listing: &Value| {
            let model = &listing["providers"]["local"]["models"]["local:plain"];
            (
                model["reads_images"].clone(),
                model["reads_images_source"].clone(),
            )
        };
        let list = || ModelProviderTool.execute(json!({"action": "list"}), &context);
        let update = |reads: Value| {
            ModelProviderTool.execute(
                json!({"action": "update", "provider": "local", "model": "local:plain", "reads_images": reads}),
                &context,
            )
        };

        // Chat Completions carries images, so a model that sets nothing
        // reads them.
        assert_eq!(
            in_force(&list().await.unwrap()),
            (json!(true), json!("protocol_default"))
        );

        let changed = update(json!(false)).await.unwrap();
        assert_eq!(changed["reads_images"], false);
        assert_eq!(changed["reads_images_source"], "model");
        assert_eq!(
            state.active_config().models.entries["local:plain"]
                .capabilities
                .reads_images,
            Some(false)
        );
        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].metadata["action"], "set_model_reads_images");
        assert_eq!(
            changes[0].metadata["changes"],
            json!([{
                "path": ["models", "local:plain", "capabilities", "reads_images"],
                "label": "Models › local:plain › Reads images",
                "prior": null,
                "new": false,
            }])
        );

        let cleared = update(Value::Null).await.unwrap();
        assert_eq!(cleared["reads_images"], true);
        assert_eq!(cleared["reads_images_source"], "protocol_default");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reading_images_is_refused_for_a_provider_that_cannot_carry_them() {
        let (context, state, _session_id, _home) = configured_session().await;
        let mut config = state.active_config();
        config.providers.entries.get_mut("local").unwrap().protocol =
            swage_config::Protocol::Plugin;
        state.replace_runtime(
            config,
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
        );

        let error = ModelProviderTool
            .execute(
                json!({
                    "action": "update", "provider": "local", "model": "local:plain",
                    "reads_images": true, "default_effort": "high"
                }),
                &context,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cannot carry images"), "{error}");
        let model = &state.active_config().models.entries["local:plain"];
        assert_eq!(model.capabilities.reads_images, None);
        assert_eq!(model.default_effort, None);
        assert!(provider_changes(&state).await.is_empty());

        let listing = list_plain(&context).await;
        assert_eq!(listing["reads_images"], false);
        assert_eq!(listing["reads_images_source"], "protocol_default");

        // A model's own `false` is listed as the protocol's answer too.
        let mut config = state.active_config();
        config
            .models
            .entries
            .get_mut("local:plain")
            .unwrap()
            .capabilities
            .reads_images = Some(false);
        state.replace_runtime(
            config,
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
        );
        let listing = list_plain(&context).await;
        assert_eq!(listing["reads_images"], false);
        assert_eq!(listing["reads_images_source"], "protocol_default");
    }

    /// A value the provider's listing declares is listed with the source
    /// `listing`; the model's own setting overrides it, and clearing that
    /// setting returns the model to the listing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_listed_value_is_listed_as_such_and_an_own_setting_overrides_it() {
        let (context, state, _session_id, _home) = configured_session().await;
        let config = state.active_config();
        let provider = config.providers.entries["local"].clone();
        let model_id = config.models.entries["local:plain"].model_id.clone();
        crate::settings::change_catalogue(
            &state,
            crate::config_change::ConfigChangeCaller::MODEL_LISTING,
            SettingsEntity::ModelProvider("local"),
            |_, listings| {
                let listed = swage_config::ListedCapabilities {
                    supports_tools: Some(false),
                    context_window: Some(65_536),
                    ..swage_config::ListedCapabilities::default()
                };
                listings.follow("local", &provider, [(model_id, listed)]);
                listings.follow("local", &provider, []);
                Ok(SettingsEdit {
                    action: "follow_model_listing",
                    summary: "listing".into(),
                })
            },
        )
        .await
        .unwrap();

        let listed = list_plain(&context).await;
        assert_eq!(listed["supports_tools"], false);
        assert_eq!(listed["supports_tools_source"], "listing");
        assert_eq!(listed["context_window"], 65_536);
        assert_eq!(listed["context_window_source"], "listing");
        assert_eq!(listed["output_limit"], Value::Null);
        assert_eq!(listed["output_limit_source"], Value::Null);
        assert_eq!(listed["missing_from_listing"], true);

        let update = |answer: Value| {
            ModelProviderTool.execute(
                json!({"action": "update", "provider": "local", "model": "local:plain", "supports_tools": answer}),
                &context,
            )
        };
        let own = update(json!(true)).await.unwrap();
        assert_eq!(own["supports_tools"], true);
        assert_eq!(own["supports_tools_source"], "model");
        assert_eq!(
            state.active_config().models.entries["local:plain"]
                .capabilities
                .supports_tools,
            Some(true)
        );
        let cleared = update(Value::Null).await.unwrap();
        assert_eq!(cleared["supports_tools"], false);
        assert_eq!(cleared["supports_tools_source"], "listing");
        let changes = provider_changes(&state).await;
        assert_eq!(changes[0].metadata["action"], "set_model_supports_tools");
    }

    /// `list` gives a default effort as a turn starting on the model is
    /// served it: a level the model lacks as its clamp, null beside the
    /// source still holding one no request carries, and the level asked of
    /// a reasoning switch, which is marked as one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_default_effort_is_listed_as_a_turn_is_served_it() {
        use swage_protocol::client::settings::{
            EffortParameters, ParameterPlacement, RequestParameter,
        };

        let (context, state, _session_id, _home) = configured_session().await;
        let clamped = ModelProviderTool
            .execute(
                json!({"action": "update", "provider": "local", "model": "local:fast", "default_effort": "max"}),
                &context,
            )
            .await
            .unwrap();
        assert_eq!(clamped["default_effort"], "high");
        assert_eq!(clamped["default_effort_source"], "model");
        assert!(clamped.get("effort_switches_reasoning").is_none());

        let config = state.active_config();
        let provider = config.providers.entries["local"].clone();
        let listed_with = |listed: swage_config::ListedCapabilities| {
            let provider = provider.clone();
            let state = state.clone();
            async move {
                crate::settings::change_catalogue(
                    &state,
                    crate::config_change::ConfigChangeCaller::MODEL_LISTING,
                    SettingsEntity::ModelProvider("local"),
                    |_, listings| {
                        listings.follow("local", &provider, [("plain-wire".to_owned(), listed)]);
                        Ok(SettingsEdit {
                            action: "follow_model_listing",
                            summary: "listing".into(),
                        })
                    },
                )
                .await
                .unwrap();
            }
        };

        // A listed default over no effort control: no request carries it.
        listed_with(swage_config::ListedCapabilities {
            default_effort: Some(Effort::High),
            ..Default::default()
        })
        .await;
        let plain = list_plain(&context).await;
        assert_eq!(plain["default_effort"], Value::Null);
        assert_eq!(plain["default_effort_source"], "listing");

        // A listed switch with its field: the level asked reads as on.
        listed_with(swage_config::ListedCapabilities {
            effort: Some(swage_core::EffortCapability::Switch),
            effort_parameters: Some(EffortParameters {
                level: None,
                switch: Some(RequestParameter {
                    key: "enable_thinking".into(),
                    placement: ParameterPlacement::ChatTemplateKwargs,
                }),
                off_level: None,
            }),
            default_effort: Some(Effort::High),
            ..Default::default()
        })
        .await;
        let switched = list_plain(&context).await;
        assert_eq!(switched["default_effort"], "high");
        assert_eq!(switched["default_effort_source"], "listing");
        assert_eq!(switched["effort_switches_reasoning"], true);
    }

    /// An output limit neither the model nor its listing sets is listed as
    /// the one its provider's adapter documents for it, as a turn's request
    /// carries it, from `protocol_default`.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_output_limit_the_adapter_documents_is_listed_as_a_turn_sends_it() {
        let (context, state, _session_id, _home) = configured_session().await;
        let document = serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {
                "local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"},
                "claude": {"protocol": "anthropic", "base_url": "http://127.0.0.1:65533"}
            },
            "default_model": "local:plain",
            "models": {
                "local:plain": {"provider_id": "local", "model_id": "plain-wire", "aliases": []},
                "claude:opus": {"provider_id": "claude", "model_id": "claude-opus-4-5", "aliases": []},
                "claude:withheld": {"provider_id": "claude", "model_id": "claude-haiku-4-5", "aliases": [], "offered": false}
            },
            "generation_presets": {},
        }))
        .unwrap();
        crate::settings::save_settings(&state, document)
            .await
            .unwrap();
        let listing = ModelProviderTool
            .execute(json!({"action": "list"}), &context)
            .await
            .unwrap();
        let opus = &listing["providers"]["claude"]["models"]["claude:opus"];
        assert_eq!(opus["output_limit"], 64_000, "{opus}");
        assert_eq!(opus["output_limit_source"], "protocol_default");
        let withheld = &listing["providers"]["claude"]["models"]["claude:withheld"];
        assert_eq!(withheld["offered"], false);
        assert_eq!(withheld["output_limit"], 64_000);
        assert_eq!(withheld["output_limit_source"], "protocol_default");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_listing_waits_for_the_configuration_it_reports() {
        let (context, state, _session_id, _home) = configured_session().await;
        let guard = state.config_updates.lock().await;
        let mut listing = Box::pin(ModelProviderTool.execute(json!({"action": "list"}), &context));
        assert!(futures::poll!(&mut listing).is_pending());
        drop(guard);
        assert!(listing.await.is_ok());
    }

    /// The running provider, which has learned an output limit its
    /// endpoint stated for `fast-wire` and knows none for any other model.
    struct StatedLimitProvider;

    #[async_trait]
    impl swage_provider::LlmProvider for StatedLimitProvider {
        fn model_id(&self) -> &str {
            "plain-wire"
        }

        fn output_limit(&self, model: &str) -> Option<u32> {
            (model == "fast-wire").then_some(16_000)
        }

        async fn complete(
            &self,
            _request: swage_core::CompletionRequest,
        ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
            unreachable!("listing models sends no request")
        }

        async fn complete_with_tools(
            &self,
            _request: swage_core::ToolCompletionRequest,
        ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
            unreachable!("listing models sends no request")
        }

        fn stream(
            &self,
            _request: swage_core::CompletionRequest,
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>>
        {
            unreachable!("listing models sends no request")
        }
    }

    /// A limit the running provider has learned for a model it serves is the
    /// one a turn sends, and is listed as the provider's; a model it knows no
    /// limit for is listed with none.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_output_limit_the_running_provider_learned_is_listed_as_its() {
        let (context, state, _session_id, _home) = configured_session().await;
        state.replace_provider(Arc::new(StatedLimitProvider));
        let listing = ModelProviderTool
            .execute(json!({"action": "list"}), &context)
            .await
            .unwrap();
        let fast = &listing["providers"]["local"]["models"]["local:fast"];
        assert_eq!(fast["output_limit"], 16_000, "{fast}");
        assert_eq!(fast["output_limit_source"], "provider");
        let other = &listing["providers"]["other"]["models"]["other:fast"];
        assert_eq!(other["output_limit"], Value::Null, "{other}");
        assert_eq!(other["output_limit_source"], Value::Null);

        let updated = ModelProviderTool.execute(json!({
            "action": "update", "provider": "local", "model": "local:fast", "supports_tools": false
        }), &context).await.unwrap();
        assert_eq!(updated["output_limit"], Value::Null);
        assert_eq!(updated["output_limit_source"], Value::Null);
    }

    /// A model whose generation preset sets a limit is listed with that
    /// limit, which a turn's request carries before any other.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_presets_output_limit_is_listed_before_the_models_own() {
        let (context, state, _session_id, _home) = configured_session().await;
        let document = serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {
                "local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"}
            },
            "default_model": "local:plain",
            "models": {
                "local:plain": {
                    "provider_id": "local", "model_id": "plain-wire", "aliases": [],
                    "generation_preset": "brief",
                    "capabilities": {"output_limit": 4096}
                }
            },
            "generation_presets": {"brief": {"max_tokens": 1024, "temperature": null}},
        }))
        .unwrap();
        crate::settings::save_settings(&state, document)
            .await
            .unwrap();
        let plain = list_plain(&context).await;
        assert_eq!(plain["output_limit"], 1024, "{plain}");
        assert_eq!(plain["output_limit_source"], "model");
    }

    async fn list_plain(context: &GatewayToolContext) -> Value {
        ModelProviderTool
            .execute(json!({"action": "list"}), context)
            .await
            .unwrap()["providers"]["local"]["models"]["local:plain"]
            .clone()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_update_changing_several_settings_is_recorded_as_one_change_naming_each() {
        let (context, state, _session_id, _home) = configured_session().await;

        ModelProviderTool
            .execute(
                json!({
                    "action": "update", "provider": "other", "model": "other:fast",
                    "default_effort": "low", "reasoning_replay": "off", "make_default": true
                }),
                &context,
            )
            .await
            .unwrap();

        // One record for the provider addressed; the provider that lost the
        // default model has its own.
        let changes = provider_changes(&state).await;
        let addressed: Vec<_> = changes
            .iter()
            .filter(|change| change.entity_id == "other")
            .collect();
        assert_eq!(addressed.len(), 1);
        assert!(changes.iter().any(|change| change.entity_id == "local"));
        assert_eq!(addressed[0].metadata["action"], "update_model_settings");
        let summary = &addressed[0].summary;
        for named in [
            "Default effort of model other:fast set to low",
            "Earlier reasoning of model other:fast set to off",
            "Default model set to other:fast",
        ] {
            assert!(summary.contains(named), "{named} missing from {summary}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_update_naming_nothing_to_change_is_refused() {
        let (context, state, _session_id, _home) = configured_session().await;

        let refused = ModelProviderTool
            .execute(
                json!({"action": "update", "provider": "local", "model": "local:fast"}),
                &context,
            )
            .await
            .unwrap_err();

        assert!(
            matches!(refused, ToolError::BeforeExecution { .. }),
            "{refused:?}"
        );
        assert!(provider_changes(&state).await.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_model_the_provider_does_not_serve_is_refused_before_anything_changes() {
        let (context, state, _session_id, _home) = configured_session().await;

        let refused = ModelProviderTool
            .execute(
                json!({"action": "update", "provider": "local", "model": "absent", "default_effort": null}),
                &context,
            )
            .await
            .unwrap_err();

        assert!(
            matches!(refused, ToolError::BeforeExecution { .. }),
            "{refused:?}"
        );
        assert!(provider_changes(&state).await.is_empty());
    }
}
