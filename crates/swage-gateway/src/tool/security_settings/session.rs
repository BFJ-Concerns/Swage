//! Read and save the preset of the session the tool call belongs to.
use serde::Deserialize;
use serde_json::{Map, Value, json};
use swage_core::ToolError;
use swage_protocol::client::permission::PermissionPreset;
use swage_tool::context::ToolContext;

use super::NAME;
use crate::config_change::ConfigChangeCaller;
use crate::permission_preset::{
    SwitchOrigin, SwitchOutcome, read_session, session_preset, switch_from,
};
use crate::state::AppState;
use crate::tool::{configuration_call_error, invalid_configuration_call, require_gateway_context};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Read {},
    Save { permission_preset: PermissionPreset },
}

pub(super) async fn settings(
    state: &AppState,
    context: &dyn ToolContext,
    fields: Map<String, Value>,
) -> Result<Value, ToolError> {
    let request = serde_json::from_value(Value::Object(fields))
        .map_err(|error| invalid_configuration_call(NAME, error.to_string()))?;
    let caller = ConfigChangeCaller::from_tool(NAME, context)?;
    let (_, Some(session_id)) = caller.audit_fields() else {
        unreachable!("a tool caller has a session id")
    };
    let failure = |error| configuration_call_error(NAME, error);
    match request {
        Request::Read {} => {
            let session = read_session(state, session_id).await.map_err(failure)?;
            let preset = session_preset(state, &session)
                .await
                .map_err(|error| failure(error.into()))?;
            Ok(json!({"permission_preset": preset}))
        }
        Request::Save { permission_preset } => {
            let host = require_gateway_context(
                context,
                NAME,
                "Security settings require a gateway session.",
            )?;
            let admission = host.admission().ok_or_else(|| {
                invalid_configuration_call(
                    NAME,
                    "A preset switch requires a running session turn.".into(),
                )
            })?;
            match switch_from(
                state,
                session_id,
                permission_preset,
                SwitchOrigin::Tool { caller, admission },
            )
            .await
            .map_err(failure)?
            {
                SwitchOutcome::Settled {
                    previous_preset,
                    preset,
                } => Ok(json!({
                    "status": if previous_preset == preset { "unchanged" } else { "changed" },
                    "previous_preset": previous_preset,
                    "permission_preset": preset,
                })),
                SwitchOutcome::ConfirmationRequired(response) => Ok(json!(response)),
            }
        }
    }
}
