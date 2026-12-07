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
use swage_core::{Effort, ToolError};
use swage_tool::{configuration, context::ToolContext, session_policy::CallEffect};

use crate::config_change::ConfigChangeCaller;
use crate::error::ApiError;
use crate::settings::{
    ModelSettings, ProviderOverview, SettingsEdit, SettingsEntity, change_settings, load_settings,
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
        model: Option<String>,
        #[serde(default)]
        default_effort: Given<Effort>,
        #[serde(default)]
        make_default: bool,
    },
}

#[derive(Serialize)]
struct ProviderListing<'a> {
    #[serde(flatten)]
    provider: ProviderOverview<'a>,
    models: BTreeMap<&'a str, &'a ModelSettings>,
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

    fn parameters(&self) -> Value {
        definition::parameters()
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
                let settings = load_settings(state)
                    .await
                    .map_err(|error| super::configuration_call_error(NAME, error))?;
                let providers: BTreeMap<_, _> = settings
                    .providers
                    .iter()
                    .map(|(id, provider)| {
                        let models = settings
                            .models
                            .iter()
                            .filter(|(_, model)| model.provider_id == *id)
                            .map(|(model_id, model)| (model_id.as_str(), model))
                            .collect();
                        (
                            id,
                            ProviderListing {
                                provider: provider_overview(provider),
                                models,
                            },
                        )
                    })
                    .collect();
                Ok(json!({
                    "providers": providers,
                    "default_provider": settings.default_provider,
                    "default_model": settings.default_model,
                }))
            }
            Request::Update {
                provider,
                model,
                default_effort,
                make_default,
            } => {
                if !make_default && default_effort == Given::Absent {
                    return Err(super::invalid_configuration_call(
                        NAME,
                        "update names nothing to change".into(),
                    ));
                }
                if model.is_none() && default_effort != Given::Absent {
                    return Err(super::invalid_configuration_call(
                        NAME,
                        "`default_effort` is a model's setting; name the model with `model`".into(),
                    ));
                }
                let caller = ConfigChangeCaller::from_tool(NAME, context)?;
                let settings = change_settings(
                    state,
                    caller,
                    SettingsEntity::ModelProvider(&provider),
                    |document| {
                        if !document.providers.contains_key(&provider) {
                            return Err(ApiError::validation(format!(
                                "no provider '{provider}'; list returns the configured provider ids"
                            )));
                        }
                        let mut summary = Vec::new();
                        if let Some(model) = &model {
                            let entry = document
                                .models
                                .get_mut(model)
                                .filter(|entry| entry.provider_id == provider)
                                .ok_or_else(|| {
                                    ApiError::validation(format!(
                                        "provider '{provider}' serves no model '{model}'; list returns each provider's models"
                                    ))
                                })?;
                            if default_effort != Given::Absent {
                                let effort = default_effort.into_option();
                                entry.default_effort = effort;
                                summary.push(match effort {
                                    Some(level) => format!("Default effort of model {model} set to {level}"),
                                    None => format!("Default effort of model {model} cleared"),
                                });
                            }
                            if make_default {
                                document.default_model.clone_from(model);
                                summary.push(format!("Default model set to {model}"));
                            }
                        } else {
                            document.default_provider.clone_from(&provider);
                            summary.push(format!("Default provider set to {provider}"));
                        }
                        let action = if make_default {
                            "update_model_provider_defaults"
                        } else {
                            "set_model_default_effort"
                        };
                        Ok(SettingsEdit { action, summary: summary.join(". ") })
                    },
                )
                .await
                .map_err(|error| super::configuration_call_error(NAME, error))?;
                Ok(json!({
                    "provider": provider,
                    "model": model,
                    "default_effort": model.as_ref().and_then(|id| settings.models.get(id)).and_then(|entry| entry.default_effort),
                    "default_provider": settings.default_provider,
                    "default_model": settings.default_model,
                }))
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
            Arc::new(crate::turn::tests::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let document = serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {
                "local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"},
                "other": {"protocol": "openai", "base_url": "https://fixture-user:fixture-password@127.0.0.1:65534/v1?token=fixture-token", "api_key_env": "SWAGE_TEST_OTHER_KEY"}
            },
            "default_model": "local:fast",
            "models": {
                "local:fast": {"provider_id": "local", "model_id": "fast-wire", "aliases": []},
                "other:fast": {"provider_id": "other", "model_id": "other-wire", "aliases": []}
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
            .filter(|event| event.entity_kind == NAME)
            .collect()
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
    async fn provider_list_and_defaults_use_the_live_settings_catalogue() {
        let (context, state, session_id, _home) = configured_session().await;

        let before = ModelProviderTool
            .execute(json!({"action": "list"}), &context)
            .await
            .unwrap();
        assert_eq!(
            before["providers"]["other"]["models"]["other:fast"]["model_id"],
            "other-wire"
        );
        assert_eq!(before["providers"]["other"]["has_credential"], true);
        assert_eq!(
            before["providers"]["other"]["base_url"],
            "https://127.0.0.1:65534/v1"
        );
        assert!(!before.to_string().contains("SWAGE_TEST_OTHER_KEY"));

        for params in [
            json!({"action": "update", "provider": "other", "make_default": true}),
            json!({"action": "update", "provider": "other", "model": "other:fast", "make_default": true, "default_effort": "low"}),
        ] {
            ModelProviderTool.execute(params, &context).await.unwrap();
        }
        let after = ModelProviderTool
            .execute(json!({"action": "list"}), &context)
            .await
            .unwrap();
        assert_eq!(after["default_provider"], "other");
        assert_eq!(after["default_model"], "other:fast");
        assert_eq!(
            after["providers"]["other"]["models"]["other:fast"]["default_effort"],
            "low"
        );

        let changes = provider_changes(&state).await;
        assert_eq!(changes.len(), 2);
        let provider_change = changes
            .iter()
            .find(|change| change.metadata["prior_state"]["default_provider"] == "local")
            .unwrap();
        assert_eq!(provider_change.session_id, Some(session_id));
        assert_eq!(
            provider_change.metadata["new_state"]["default_provider"],
            "other"
        );
        let record = provider_change.metadata.to_string();
        for credential in ["fixture-password", "fixture-token", "SWAGE_TEST_OTHER_KEY"] {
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
