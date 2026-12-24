//! The stored logins as an agent sees them: which it may use, without their
//! values, and asking the person to store one it lacks (`crate::login`).

use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

use swage_core::{GatewayError, ToolError};
use swage_storage::NewLoginRequest;
use swage_tool::context::ToolContext;
use swage_tool::session_policy::CallEffect;

use crate::tool::Tool;
use crate::tool_executor::GatewayToolContext;

const TOOL: &str = "login";

/// Where the person enters a login an agent asked for, which the agent tells
/// them.
const WHERE_TO_ENTER_IT: &str = "In Swage itself: the box in this conversation there, or \
     Settings, under Logins. A login sent as a message, in a linked chat app or by voice reaches \
     the model.";

pub struct LoginTool;

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: TOOL.into(),
        message: message.into(),
    }
}

fn failed(error: GatewayError) -> ToolError {
    match error {
        GatewayError::ValidationError(message) => invalid(message),
        other => ToolError::ExecutionFailed {
            name: TOOL.into(),
            message: other.to_string(),
        },
    }
}

#[async_trait]
impl Tool for LoginTool {
    fn name(&self) -> &str {
        TOOL
    }

    fn effect(&self, _params: &Value) -> CallEffect {
        CallEffect::Observe
    }

    fn description(&self) -> &str {
        "List the stored logins you may use, without their values, or ask the person to store one."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {"type": "string", "enum": ["list", "ask"]},
                "name": {
                    "type": "string",
                    "description": "For ask: what the login is to be listed as."
                },
                "purpose": {
                    "type": "string",
                    "description": "For ask: what it is for, which the person reads."
                },
                "kind": {
                    "type": "string",
                    "enum": ["password", "token", "totp_secret", "ssh_key"],
                    "description": "For ask: what kind of login it is. Defaults to password."
                },
                "username": {
                    "type": "string",
                    "description": "For ask: the user name it signs in with, where known."
                },
                "site": {
                    "type": "string",
                    "description": "For ask: the address of the one website it is for, such as https://example.org. Omit for a login a program uses."
                }
            },
            "additionalProperties": false,
            "required": ["action"]
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let outside = "logins can be listed and asked for only within a turn";
        let gateway = super::require_gateway_context(ctx, TOOL, outside)?;
        match params["action"].as_str() {
            Some("list") => list(gateway, outside).await,
            Some("ask") => ask(&params, gateway, outside).await,
            _ => Err(invalid("'action' is `list` or `ask`")),
        }
    }
}

async fn list(gateway: &GatewayToolContext, outside: &str) -> Result<Value, ToolError> {
    let access = gateway.turn_access().ok_or_else(|| invalid(outside))?;
    let logins = access
        .offered_logins()
        .await
        .into_iter()
        .map(|(login, standing)| {
            let mut entry = json!({
                "name": crate::login::resource(&login).to_string(),
                "kind": login.material_kind,
                "standing": standing,
                "reference": login.reference,
            });
            if let Some(site) = &login.scope_id {
                entry["only_on"] = json!(site);
            }
            if let Some(purpose) = login.details.purpose {
                entry["purpose"] = json!(purpose);
            }
            if let Some(username) = login.details.username {
                entry["username"] = json!(username);
            }
            entry
        })
        .collect::<Vec<_>>();
    Ok(json!({ "logins": logins }))
}

async fn ask(
    params: &Value,
    gateway: &GatewayToolContext,
    outside: &str,
) -> Result<Value, ToolError> {
    let state = gateway.app_state().ok_or_else(|| invalid(outside))?;
    let text = |field: &str| {
        params[field]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let request = crate::login::request::ask(
        state,
        NewLoginRequest {
            session_id: Uuid::parse_str(gateway.session_id())
                .map_err(|_| invalid("the calling session id is invalid"))?,
            turn_id: gateway.turn_id(),
            agent_id: gateway.agent_id().to_owned(),
            name: text("name").ok_or_else(|| invalid("`ask` needs a `name`"))?,
            purpose: text("purpose").ok_or_else(|| invalid("`ask` needs a `purpose`"))?,
            material_kind: text("kind").unwrap_or_else(|| "password".into()),
            username: text("username"),
            site: text("site"),
        },
    )
    .await
    .map_err(failed)?;
    Ok(json!({
        "asked_for": request.name,
        "entered_at": WHERE_TO_ENTER_IT,
    }))
}
