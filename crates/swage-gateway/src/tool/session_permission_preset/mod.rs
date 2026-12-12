//! Granted tool for the permission preset of the session a turn runs in.
//!
//! A conversational front on `crate::permission_preset`. The switch it makes
//! is one the running turn makes to its own session, so it takes the
//! session's transition from the turn's admission
//! (`session_authority::Admission::transition`).

mod definition;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::permission::{PermissionPreset, PermissionPresetResponse};
use swage_tool::{
    configuration, context::ToolContext, normalisation::without_ignored_arguments,
    session_policy::CallEffect,
};

use crate::config_change::ConfigChangeCaller;
use crate::permission_preset::{
    SwitchOrigin, SwitchOutcome, read_session, session_preset, switch_from,
};

pub struct SessionPermissionPresetTool;

const NAME: &str = configuration::SESSION_PERMISSION_PRESET.kind();

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Read,
    Switch { preset: PermissionPreset },
}

#[async_trait]
impl super::Tool for SessionPermissionPresetTool {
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
        let request = serde_json::from_value(params)
            .map_err(|error| super::invalid_configuration_call(NAME, error.to_string()))?;
        let host = super::require_gateway_context(
            context,
            NAME,
            "Session presets require a gateway session.",
        )?;
        let state = super::require_gateway_state(
            context,
            NAME,
            "Session presets require a gateway session.",
        )?;
        let caller = ConfigChangeCaller::from_tool(NAME, context)?;
        let (_, Some(session_id)) = caller.audit_fields() else {
            unreachable!("a tool caller has a session id")
        };
        let result = match request {
            Request::Read => {
                let session = read_session(state, session_id)
                    .await
                    .map_err(|error| super::configuration_call_error(NAME, error))?;
                session_preset(state, &session)
                    .await
                    .map(|preset| json!(PermissionPresetResponse::Current { preset }))
                    .map_err(Into::into)
            }
            Request::Switch { preset } => {
                let admission = host.admission().ok_or_else(|| {
                    super::invalid_configuration_call(
                        NAME,
                        "A preset switch requires a running session turn.".into(),
                    )
                })?;
                switch_from(
                    state,
                    session_id,
                    preset,
                    SwitchOrigin::Tool { caller, admission },
                )
                .await
                .map(|outcome| match outcome {
                    SwitchOutcome::Settled {
                        previous_preset,
                        preset,
                    } => json!({
                        "status": if previous_preset == preset { "unchanged" } else { "changed" },
                        "previous_preset": previous_preset,
                        "preset": preset,
                    }),
                    SwitchOutcome::ConfirmationRequired(response) => json!(response),
                })
            }
        };
        result.map_err(|error| super::configuration_call_error(NAME, error))
    }
}
