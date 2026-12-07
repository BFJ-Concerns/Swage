//! Granted tool for topics and each topic's own settings.
//!
//! A conversational front on `service::topic`, the service the web UI's
//! topic routes use.

mod definition;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_tool::{
    configuration, context::ToolContext, normalisation::without_ignored_arguments,
    session_policy::CallEffect,
};
use uuid::Uuid;

use crate::config_change::ConfigChangeCaller;
use crate::service::{TopicService, UpdateTopicRequest};

pub struct TopicTool;

const NAME: &str = configuration::TOPIC.kind();

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    List,
    Update {
        topic_id: Uuid,
        name: Option<String>,
        description: Option<String>,
        tags: Option<Vec<String>>,
    },
}

#[async_trait]
impl super::Tool for TopicTool {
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
        if params["action"] == "list" {
            CallEffect::Observe
        } else {
            CallEffect::Act
        }
    }

    async fn execute(&self, params: Value, context: &dyn ToolContext) -> Result<Value, ToolError> {
        let request = serde_json::from_value(params)
            .map_err(|error| super::invalid_configuration_call(NAME, error.to_string()))?;
        let state = super::require_gateway_state(
            context,
            NAME,
            "Topic settings require a gateway session.",
        )?;
        match request {
            Request::List => TopicService::for_gateway(state)
                .list_topics()
                .await
                .map(|topics| json!(topics))
                .map_err(|error| super::configuration_call_error(NAME, error.into())),
            Request::Update {
                topic_id,
                name,
                description,
                tags,
            } => {
                let caller = ConfigChangeCaller::from_tool(NAME, context)?;
                crate::service::topic::update_topic(
                    state,
                    topic_id,
                    UpdateTopicRequest {
                        name,
                        description,
                        tags,
                    },
                    caller,
                )
                .await
                .map(|topic| json!(topic))
                .map_err(|error| super::configuration_call_error(NAME, error.into()))
            }
        }
    }
}
