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

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use swage_core::{Effort, GatewayError, ToolError};
use swage_tool::{configuration, context::ToolContext, session_policy::CallEffect};

use crate::config_change::ConfigChangeCaller;
use crate::error::ApiError;
use crate::settings::{SettingsEdit, SettingsEntity, change_settings};
use crate::tool::Given;

pub struct ModelProviderTool;

const NAME: &str = configuration::MODEL_PROVIDER.kind();

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Update {
        provider: String,
        model: Option<String>,
        #[serde(default)]
        default_effort: Given<Effort>,
    },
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
        let request = serde_json::from_value(params).map_err(|error| invalid(error.to_string()))?;
        let state = super::require_gateway_state(
            context,
            NAME,
            "Model provider settings require a gateway session.",
        )?;
        match request {
            Request::Update {
                provider,
                model,
                default_effort,
            } => {
                let effort = match default_effort {
                    Given::Absent => {
                        return Err(invalid("update names nothing to change".into()));
                    }
                    Given::Cleared => None,
                    Given::Value(level) => Some(level),
                };
                let Some(model) = model else {
                    return Err(invalid(
                        "`default_effort` is a model's setting; name the model with `model`".into(),
                    ));
                };
                let caller = ConfigChangeCaller::from_tool(NAME, context)?;
                let settings = change_settings(
                    state,
                    caller,
                    SettingsEntity::ModelProvider(&provider),
                    |document| {
                        let entry = document
                            .models
                            .get_mut(&model)
                            .filter(|entry| entry.provider_id == provider)
                            .ok_or_else(|| {
                                ApiError::validation(format!(
                                    "provider '{provider}' serves no model '{model}'; list returns each provider's models"
                                ))
                            })?;
                        entry.default_effort = effort;
                        Ok(SettingsEdit {
                            action: "set_model_default_effort",
                            summary: match effort {
                                Some(level) => {
                                    format!("Default effort of model {model} set to {level}")
                                }
                                None => format!("Default effort of model {model} cleared"),
                            },
                        })
                    },
                )
                .await
                .map_err(map_settings_error)?;
                Ok(json!({
                    "provider": provider,
                    "model": model,
                    "default_effort": settings.models.get(&model).and_then(|entry| entry.default_effort),
                }))
            }
        }
    }
}

fn invalid(message: String) -> ToolError {
    ToolError::InvalidParameters {
        name: NAME.into(),
        message,
    }
    .before_execution()
}

/// A refusal of the edit or of the document it produced changed nothing;
/// any other failure leaves it open whether the change was applied.
fn map_settings_error(error: ApiError) -> ToolError {
    match error.cause() {
        Some(GatewayError::ValidationError(message)) => invalid(message.clone()),
        _ => ToolError::ExecutionFailed {
            name: NAME.into(),
            message: error.to_string(),
        },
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
            "providers": {"local": {"protocol": "openai", "base_url": "http://127.0.0.1:65535/v1"}},
            "default_model": "local:fast",
            "models": {"local:fast": {
                "provider_id": "local", "model_id": "fast-wire", "aliases": [],
                "context_window": null, "generation_preset": null
            }},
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

        // The same value again changes nothing, so nothing more is recorded.
        ModelProviderTool.execute(update, &context).await.unwrap();
        assert_eq!(provider_changes(&state).await.len(), 1);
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
