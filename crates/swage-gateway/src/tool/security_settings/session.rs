//! The preset of the session the tool call belongs to, which is read here
//! and never changed: the person switches it from the composer
//! (`crate::permission_preset`).
use serde_json::{Map, Value, json};
use swage_core::ToolError;
use swage_tool::context::ToolContext;

use super::NAME;
use crate::config_change::ConfigChangeCaller;
use crate::permission_preset::{held_to, read_session, session_preset};
use crate::state::AppState;
use crate::tool::{configuration_call_error, invalid_configuration_call};

/// The refusal an agent reads when it would change a session's preset.
const THE_PERSONS_TO_SWITCH: &str = "A conversation's permission preset is the person's to change, \
     and no tool changes it. Tell them they can switch it from the Permissions menu in the \
     conversation.";

pub(super) async fn read(
    state: &AppState,
    context: &dyn ToolContext,
    fields: Map<String, Value>,
) -> Result<Value, ToolError> {
    if fields.get("action").and_then(Value::as_str) != Some("read") {
        return Err(invalid_configuration_call(
            NAME,
            THE_PERSONS_TO_SWITCH.into(),
        ));
    }
    let caller = ConfigChangeCaller::from_tool(NAME, context)?;
    let (_, Some(session_id)) = caller.audit_fields() else {
        unreachable!("a tool caller has a session id")
    };
    let failure = |error| configuration_call_error(NAME, error);
    let session = read_session(state, session_id).await.map_err(failure)?;
    // The turn that asks may be held to the preset of the work that started
    // it, so the answer is what this turn runs under.
    let work = crate::work_behind::of_session(state, session_id)
        .await
        .map_err(|error| failure(error.into()))?;
    let own = session_preset(state, &session)
        .await
        .map_err(|error| failure(error.into()))?;
    let preset = held_to(state, &session, own, &work)
        .await
        .map_err(|error| failure(error.into()))?;
    Ok(json!({"permission_preset": preset}))
}
