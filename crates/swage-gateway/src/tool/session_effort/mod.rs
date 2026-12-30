//! Granted tool for the reasoning effort of the session that calls it.
//!
//! A conversational front on `crate::conversation_effort`, the service the
//! composer's Effort menu reads and changes a conversation's effort
//! through, so an agent's change is kept, recorded and announced as the
//! person's is. The session is always the caller's own: no tool lists
//! sessions, so a call has nowhere to learn another's id.
//!
//! `definition` holds everything the model reads, the shape of each
//! action's result included.

mod definition;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use swage_core::{Effort, ToolError};
use swage_tool::{
    configuration, context::ToolContext, normalisation::without_ignored_arguments,
    session_policy::CallEffect,
};
use uuid::Uuid;

use crate::config_change::ConfigChangeCaller;
use crate::error::ApiError;
use crate::state::AppState;
use crate::tool::Given;

pub struct SessionEffortTool;

const NAME: &str = configuration::SESSION_EFFORT.kind();

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Read,
    Set {
        #[serde(default)]
        effort: Given<Effort>,
    },
}

/// The session's effort as its next turn would take it: the level chosen
/// for it, the model that turn runs on, and what that model offers.
async fn standing(state: &AppState, session_id: Uuid) -> Result<Value, ApiError> {
    let session = crate::permission_preset::read_session(state, session_id).await?;
    let topic = state
        .topic_store
        .get(session.topic_id)
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .ok_or_else(|| ApiError::internal(format!("topic {} was not found", session.topic_id)))?;
    let mut config = crate::turn::effective_session_config(
        crate::turn::load_agent_config(state, &topic.location(), &session.agent_id, topic.id, None)
            .await
            .map_err(|error| ApiError::internal(error.to_string()))?,
        session.selected_model_id.as_deref(),
    );
    crate::turn::restore_session_model(state, &mut config, &session)
        .await
        .map_err(ApiError::from)?;
    let key = &config.models.default;
    let described = config.models.entries.get(key).and_then(|entry| {
        config
            .providers
            .entries
            .get(&entry.provider_id)
            .map(|provider| (entry, &provider.protocol))
    });
    let mut result = json!({
        "effort": crate::conversation_effort::chosen_effort(&session),
        "model": (!key.is_empty()).then_some(key),
        "model_default_effort": Value::Null,
        "effort_levels": Value::Null,
        // Nothing describing the model, the loss cannot be ruled out.
        "change_costs_cache": true,
    });
    if let Some((entry, protocol)) = described {
        let choices = entry.effort_choices(protocol);
        let (default, _) = crate::tool::model_provider::served_default_effort(
            config.model_default_effort(entry),
            &entry.served_effort(protocol),
        );
        result["model_default_effort"] = json!(default);
        result["effort_levels"] = json!(choices.levels);
        if choices.switch_on.is_some() {
            result["effort_switches_reasoning"] = json!(true);
        }
        result["change_costs_cache"] = json!(choices.change_costs_cache);
    }
    Ok(result)
}

#[async_trait]
impl super::Tool for SessionEffortTool {
    fn effect(&self, params: &Value) -> CallEffect {
        if params.get("action").and_then(Value::as_str) == Some("read") {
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
            "A session's effort can be read and changed only inside a gateway session.",
        )?;
        let session_id = Uuid::parse_str(context.session_id()).map_err(|_| {
            super::invalid_configuration_call(NAME, "The calling session has no valid ID.".into())
        })?;
        let failed = |error| super::configuration_call_error(NAME, error);
        match request {
            Request::Read => standing(state, session_id).await.map_err(failed),
            Request::Set { effort } => {
                if effort == Given::Absent {
                    return Err(super::invalid_configuration_call(
                        NAME,
                        "set needs `effort`: a level, or null for the model's default".into(),
                    ));
                }
                let caller = ConfigChangeCaller::from_tool(NAME, context)?;
                let change = crate::conversation_effort::apply(
                    state,
                    session_id,
                    effort.into_option(),
                    caller,
                )
                .await
                .map_err(failed)?;
                let mut result = standing(state, session_id).await.map_err(failed)?;
                result["previous_effort"] = json!(change.previous);
                result["status"] = json!(if change.changed {
                    "changed"
                } else {
                    "unchanged"
                });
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

    use super::*;
    use crate::test_support::SwageHomeGuard;
    use crate::tool::Tool;
    use crate::tool_executor::GatewayToolContext;

    /// A gateway whose Settings hold a Claude model and a model of another
    /// family, and the context a turn of one session on the Claude model
    /// would hand the tool.
    async fn session_on(
        model: Option<&str>,
    ) -> (GatewayToolContext, AppState, Uuid, SwageHomeGuard) {
        let home = SwageHomeGuard::new();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap();
        if let Some(model) = model {
            storage
                .set_session_selected_model(session.id, Some(model.to_owned()))
                .await
                .unwrap();
        }
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let document = serde_json::from_value(json!({
            "default_provider": "claude",
            "providers": {
                "claude": {"protocol": "anthropic", "base_url": "http://127.0.0.1:65535"},
                "local": {"protocol": "openai", "base_url": "http://127.0.0.1:65534/v1"}
            },
            "default_model": "claude:opus",
            "models": {
                "claude:opus": {"provider_id": "claude", "model_id": "claude-opus-5-5", "aliases": [], "default_effort": "medium", "capabilities": {"effort": {"control": "levels", "levels": ["low", "medium", "high"], "can_disable": false}}},
                "local:plain": {"provider_id": "local", "model_id": "plain-wire", "aliases": [], "capabilities": {"effort": {"control": "levels", "levels": ["low", "high"], "can_disable": false}}}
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

    async fn effort_changes(state: &AppState, session_id: Uuid) -> Vec<Value> {
        state
            .storage
            .list_audit_events_by_session(session_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.entity_kind == NAME)
            .map(|event| event.metadata)
            .collect()
    }

    /// Read gives what the session's next turn takes, a set is in force for
    /// that turn and recorded against the tool, and null hands the session
    /// back to its model's default.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_reads_and_changes_its_own_effort() {
        let (context, state, session_id, _home) = session_on(None).await;
        let call = |arguments: Value| SessionEffortTool.execute(arguments, &context);

        let read = call(json!({"action": "read"})).await.unwrap();
        assert_eq!(
            read,
            json!({
                "effort": null,
                "model": "claude:opus",
                "model_default_effort": "medium",
                "effort_levels": ["low", "medium", "high"],
                "change_costs_cache": true,
            })
        );

        let set = call(json!({"action": "set", "effort": "high"}))
            .await
            .unwrap();
        assert_eq!(set["effort"], "high");
        assert_eq!(set["previous_effort"], Value::Null);
        assert_eq!(set["status"], "changed");
        assert_eq!(set["model"], "claude:opus");
        let session = state
            .storage
            .get_session(session_id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            crate::conversation_effort::chosen_effort(&session),
            Some(Effort::High)
        );

        let again = call(json!({"action": "set", "effort": "high"}))
            .await
            .unwrap();
        assert_eq!(again["status"], "unchanged");
        assert_eq!(again["previous_effort"], "high");

        let cleared = call(json!({"action": "set", "effort": null}))
            .await
            .unwrap();
        assert_eq!(cleared["effort"], Value::Null);
        assert_eq!(cleared["previous_effort"], "high");
        assert_eq!(cleared["status"], "changed");

        let changes = effort_changes(&state, session_id).await;
        assert_eq!(changes.len(), 2, "{changes:?}");
        for change in &changes {
            assert_eq!(change["source"], NAME);
            assert_eq!(change["action"], "set_session_effort");
        }
    }

    /// The model the session's next turn runs on decides the levels, the
    /// default and whether a change costs the cache.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_result_follows_the_sessions_own_model() {
        let (context, _state, _session_id, _home) = session_on(Some("local:plain")).await;
        let read = SessionEffortTool
            .execute(json!({"action": "read"}), &context)
            .await
            .unwrap();
        assert_eq!(read["model"], "local:plain");
        assert_eq!(read["effort_levels"], json!(["low", "high"]));
        assert_eq!(read["model_default_effort"], Value::Null);
        assert_eq!(read["change_costs_cache"], false);
    }

    /// A model nothing describes gives no levels or default, and cannot
    /// rule the loss of the cache out.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_model_nothing_describes_cannot_rule_out_the_cache_loss() {
        let (context, _state, _session_id, _home) = session_on(Some("gone:model")).await;
        let read = SessionEffortTool
            .execute(json!({"action": "read"}), &context)
            .await
            .unwrap();
        assert_eq!(read["model"], "gone:model");
        assert_eq!(read["effort_levels"], Value::Null);
        assert_eq!(read["model_default_effort"], Value::Null);
        assert_eq!(read["change_costs_cache"], true);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_set_without_an_effort_changes_nothing() {
        let (context, state, session_id, _home) = session_on(None).await;
        let error = SessionEffortTool
            .execute(json!({"action": "set"}), &context)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("effort"), "{error}");
        assert!(effort_changes(&state, session_id).await.is_empty());
    }
}
