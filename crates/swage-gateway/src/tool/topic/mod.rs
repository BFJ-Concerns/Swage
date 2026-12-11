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
    configuration,
    context::ToolContext,
    normalisation::without_ignored_arguments,
    permission::{PermissionCheckResult, PermissionConfig},
    registry::ToolRegistry,
    session_policy::{CallEffect, TurnCallPolicy},
};
use uuid::Uuid;

use crate::config_change::ConfigChangeCaller;
use crate::service::UpdateTopicRequest;

pub struct TopicTool;

const NAME: &str = configuration::TOPIC.kind();

/// A listing can include security settings only when a separate read can
/// run under this dispatcher's grants and policy without asking for review.
pub(crate) fn can_read_topic_security(
    registry: &ToolRegistry,
    permissions: &PermissionConfig,
    policy: TurnCallPolicy,
) -> bool {
    let Some(tool) = registry.get(configuration::SECURITY_SETTINGS.kind()) else {
        return false;
    };
    matches!(
        policy.session.check_call(
            permissions,
            tool.as_ref(),
            &json!({"action": "read", "scope": "topic"}),
            policy.attendance,
            policy.sandboxed,
            |_| false,
        ),
        Ok(PermissionCheckResult::Allowed)
    )
}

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
        let message = "Topic settings require a gateway session.";
        let caller_context = super::require_gateway_context(context, NAME, message)?;
        let state = super::require_gateway_state(context, NAME, message)?;
        match request {
            Request::List => {
                crate::service::topic::list_topics(state, caller_context.can_read_topic_security())
                    .await
                    .map(|topics| json!(topics))
                    .map_err(|error| super::configuration_call_error(NAME, error.into()))
            }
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
