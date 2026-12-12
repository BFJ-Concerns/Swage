//! The installation and topic security settings and the calling session’s preset.
//!
//! A conversational front on `crate::security_settings`, the service the
//! settings surface reads and saves through.

mod definition;
mod session;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::security_settings::{SaveSecuritySettingsRequest, SettingsScope};
use swage_tool::{
    configuration, context::ToolContext, normalisation::without_ignored_arguments,
    session_policy::CallEffect,
};
use uuid::Uuid;

use crate::config_change::ConfigChangeCaller;
use crate::security_settings::{read_security_settings, save_security_settings};

pub struct SecuritySettingsTool;

const NAME: &str = configuration::SECURITY_SETTINGS.kind();

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Install,
    Topic,
    Session,
}

#[async_trait]
impl super::Tool for SecuritySettingsTool {
    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        definition::DESCRIPTION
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

    fn effect(&self, params: &Value) -> CallEffect {
        if params["action"] == "read" {
            CallEffect::Observe
        } else {
            CallEffect::Act
        }
    }

    async fn execute(&self, params: Value, context: &dyn ToolContext) -> Result<Value, ToolError> {
        let Value::Object(mut fields) = params else {
            return Err(super::invalid_configuration_call(
                NAME,
                "Supply a settings object.".into(),
            ));
        };
        let scope: Scope = serde_json::from_value(fields.remove("scope").unwrap_or(Value::Null))
            .map_err(|error| super::invalid_configuration_call(NAME, error.to_string()))?;
        let state = super::require_gateway_state(
            context,
            NAME,
            "Security settings require a gateway session.",
        )?;
        let scope = match scope {
            Scope::Session => return session::settings(state, context, fields).await,
            Scope::Install => {
                if fields.remove("topic_id").is_some_and(|id| !id.is_null()) {
                    return Err(super::invalid_configuration_call(
                        NAME,
                        "Omit topic_id for install scope.".into(),
                    ));
                }
                SettingsScope::Install
            }
            Scope::Topic => {
                let id: Option<Uuid> = serde_json::from_value(fields.remove("topic_id").unwrap_or(Value::Null))
                    .map_err(|_| super::invalid_configuration_call(NAME, "Omit topic_id to use the current session's topic, or use a topic ID from the topic list.".into()))?;
                let topic_id = match id {
                    Some(id) => id,
                    None => {
                        let (id, location, _) =
                            super::knowledge::session_topic(NAME, state, context).await?;
                        if location.is_general() {
                            return Err(super::invalid_configuration_call(
                                NAME,
                                "This session has no topic. Use topic_id to name one.".into(),
                            ));
                        }
                        id
                    }
                };
                SettingsScope::Topic { topic_id }
            }
        };
        let action = fields.remove("action");
        let result = match action.as_ref().and_then(Value::as_str) {
            Some("read") if fields.is_empty() => read_security_settings(state, scope).await,
            Some("save") if !fields.is_empty() => {
                let request: SaveSecuritySettingsRequest =
                    serde_json::from_value(Value::Object(fields)).map_err(|error| {
                        super::invalid_configuration_call(NAME, error.to_string())
                    })?;
                let caller = ConfigChangeCaller::from_tool(NAME, context)?;
                save_security_settings(state, scope, request, caller).await
            }
            Some("read") => {
                return Err(super::invalid_configuration_call(
                    NAME,
                    "Use save to supply settings.".into(),
                ));
            }
            Some("save") => {
                return Err(super::invalid_configuration_call(
                    NAME,
                    "Supply at least one setting to save.".into(),
                ));
            }
            _ => {
                return Err(super::invalid_configuration_call(
                    NAME,
                    "Use read or save.".into(),
                ));
            }
        };
        result
            .map(|settings| json!(settings))
            .map_err(|error| super::configuration_call_error(NAME, error))
    }
}
