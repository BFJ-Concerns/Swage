mod definition;

use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::plugin::{PluginSettingsEdit, SavePluginSettingsSection};
use swage_tool::{
    configuration, context::ToolContext, normalisation::without_ignored_arguments,
    session_policy::CallEffect,
};

use crate::config_change::ConfigChangeCaller;
use crate::plugin::{PluginServiceError, settings};
use crate::state::AppState;

pub struct PluginSettingsTool;

const PLUGIN_SETTINGS: &str = configuration::PLUGIN_SETTINGS.kind();

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    List,
    Read {
        plugin: String,
        section: String,
        key: Option<String>,
    },
    Save {
        plugin: String,
        section: String,
        key: Option<String>,
        revision: u32,
        values: PluginSettingsEdit,
    },
}

#[async_trait]
impl super::Tool for PluginSettingsTool {
    fn name(&self) -> &str {
        PLUGIN_SETTINGS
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
        match params["action"].as_str() {
            Some("list" | "read") => CallEffect::Observe,
            _ => CallEffect::Act,
        }
    }

    async fn execute(&self, params: Value, context: &dyn ToolContext) -> Result<Value, ToolError> {
        let request = serde_json::from_value(params).map_err(|error| invalid(error.to_string()))?;
        let state = super::require_gateway_state(
            context,
            PLUGIN_SETTINGS,
            "Plugin settings require a gateway session.",
        )?;
        let settings = match request {
            Request::List => return list_sections(state).await,
            Request::Read {
                plugin,
                section,
                key,
            } => settings::read(state, &plugin, &section, key.as_deref()).await,
            Request::Save {
                plugin,
                section,
                key,
                revision,
                values,
            } => {
                let caller = ConfigChangeCaller::from_tool(PLUGIN_SETTINGS, context)?;
                settings::save(
                    state,
                    &plugin,
                    &section,
                    key.as_deref(),
                    SavePluginSettingsSection { revision, values },
                    caller,
                )
                .await
            }
        }
        .map_err(map_service_error)?;
        Ok(json!(settings))
    }
}

async fn list_sections(state: &AppState) -> Result<Value, ToolError> {
    let plugins: Vec<_> = state
        .plugins
        .list()
        .await
        .map_err(map_service_error)?
        .plugins
        .into_iter()
        .map(|plugin| {
            let sections: Vec<_> = plugin
                .provides
                .settings_sections
                .into_iter()
                .map(|section| {
                    let fields: BTreeMap<_, _> = section
                        .fields
                        .into_iter()
                        .map(|(name, field)| (name, field.label))
                        .collect();
                    let mut entry =
                        json!({ "name": section.name, "label": section.label, "fields": fields });
                    if let Some(dimension) = section.varies_by {
                        entry["varies_by"] = json!(dimension);
                    }
                    entry
                })
                .collect();
            json!({ "name": plugin.name, "sections": sections })
        })
        .collect();
    let mut models: Vec<_> = state.active_config().models.entries.into_keys().collect();
    models.sort();
    Ok(json!({ "plugins": plugins, "keys": { "model": models } }))
}

fn invalid(message: String) -> ToolError {
    ToolError::InvalidParameters {
        name: PLUGIN_SETTINGS.into(),
        message,
    }
    .before_execution()
}

fn map_service_error(error: PluginServiceError) -> ToolError {
    match error {
        PluginServiceError::Refused(_)
        | PluginServiceError::NotFound(_)
        | PluginServiceError::TopicNotFound(_)
        | PluginServiceError::Stale(_) => invalid(error.to_string()),
        PluginServiceError::Unrecorded(_) | PluginServiceError::Incomplete(_) => {
            ToolError::ExecutionFailed {
                name: PLUGIN_SETTINGS.into(),
                message: error.to_string(),
            }
            .after_execution()
        }
        PluginServiceError::Storage(_) => ToolError::ExecutionFailed {
            name: PLUGIN_SETTINGS.into(),
            message:
                "Plugin settings could not be accessed. Read the section before retrying a save."
                    .into(),
        },
    }
}
