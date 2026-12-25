//! The preset of the session the tool call belongs to, which is read here
//! and changed with `conversation` (`crate::permission_preset`).
use serde_json::{Map, Value, json};
use swage_core::ToolError;
use swage_tool::context::ToolContext;

use super::NAME;
use crate::config_change::ConfigChangeCaller;
use crate::permission_preset::{held_to, read_session, session_preset};
use crate::state::AppState;
use crate::tool::{configuration_call_error, invalid_configuration_call};

/// The refusal an agent reads when it would change a session's preset.
const SWITCHED_ELSEWHERE: &str = "A conversation's permission preset is only read here. Where \
     the person has asked for it to change, `switch_permission_preset` of `conversation` puts \
     the change to them for their yes. Without that tool, tell them that the Permissions menu \
     in the conversation changes it";

pub(super) async fn read(
    state: &AppState,
    context: &dyn ToolContext,
    fields: Map<String, Value>,
) -> Result<Value, ToolError> {
    if fields.get("action").and_then(Value::as_str) != Some("read") {
        return Err(invalid_configuration_call(NAME, SWITCHED_ELSEWHERE.into()));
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
