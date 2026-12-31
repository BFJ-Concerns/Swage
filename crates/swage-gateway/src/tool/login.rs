//! The stored logins as an agent sees them: which it may use, without their
//! values, and asking the person to store one it lacks (`crate::login`).

use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

use swage_core::{GatewayError, ToolError};
use swage_storage::NewLoginRequest;
use swage_tool::context::ToolContext;
use swage_tool::session_policy::CallEffect;
use swage_tool::tool::AboutOtherTools;

use crate::tool::Tool;
use crate::tool_executor::GatewayToolContext;

const TOOL: &str = "login";

/// Where the person enters a login an agent asked for, which the agent tells
/// them.
const WHERE_TO_ENTER_IT: &str = "In Swage itself: in the box the conversation now shows there, \
     or in Settings, under Logins. Tell the person so in your reply, and that they should not say \
     it or send it to you, because it would then stay in the conversation. If they are speaking \
     to you or writing from a linked chat app, they need to open Swage to enter it.";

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

    fn fixed_concurrency(&self) -> swage_tool::session_policy::CallConcurrency {
        // A second `ask` under the same name corrects the first request, so
        // login calls must keep their reply order even while arguments arrive.
        swage_tool::session_policy::CallConcurrency::Serial
    }

    fn fixed_effect(&self) -> CallEffect {
        CallEffect::Observe
    }

    fn description(&self) -> &str {
        "List the stored logins you may use, or ask the person to store one you lack. A \
         login is a password, an access token, an SSH key or an app's one-time codes, \
         which Swage keeps under a name. You use it by its name or its reference, and no \
         call shows you its value.\n\n\
         When a website or a program has to be signed in to, look in `list` first. Where \
         nothing there fits, `ask` for a login if a password, a token, a key or an \
         authenticator app's setup key is enough to sign in: the person enters it once, \
         and it serves again, in a program or with nobody there. It does not serve where \
         they have to take the step themselves: a code sent to their phone, a check that a \
         person is there, a website that signs in through another provider, or a sign-in \
         they would rather do themselves and not have kept. On a website, \
         `browser_hand_over` gives them the page for such a step, while they are there to \
         take it. Never have the person tell you a password or a code: it would reach you \
         and stay in the conversation.\n\n\
         In `list`, `standing` is `has` or `can_take` where you may use the login with \
         nobody asked, and `must_ask` where using it waits for the person's yes. `only_on` \
         names the one website a login is kept for. A login that is kept from you is not \
         listed, and the person can open it to you in Settings, under Logins. To sign in \
         on a website, give the `reference` as the `text` of `browser_act`'s `type`. A \
         login without `only_on` can also be fetched by a program as it runs, which \
         `shell` describes. One-time codes give the code valid at that moment.\n\n\
         `ask` returns before anything is stored. The person enters the login in Swage, \
         where no model sees it. `entered_at` says where that is, and they may not be \
         looking at it, so tell them. The request waits until they answer, so it can be \
         made with nobody there. A later message, in this conversation or in the one that \
         handed you this work, says under what name the login is stored or that they chose \
         not to give it. One they store or open to you in Settings answers the request \
         too, where it has the `name` and `kind` you gave and can be used where you asked. \
         Meanwhile do other work, or end your turn: asking or listing again brings the \
         answer no sooner.\n\n\
         To put right a request that still waits, `ask` again under the same `name`, \
         giving `kind` and `site` even where they were right. A `username` left out stays \
         as it was, and a new `purpose` alone changes nothing. Another `name` makes a \
         second request beside the first, and one that a login you may use already has is \
         refused."
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        &[
            AboutOtherTools {
                tools: &["browser_hand_over"],
                text: " On a website, `browser_hand_over` gives them the page for such a step, \
                    while they are there to take it.",
            },
            AboutOtherTools {
                tools: &["browser_act"],
                text: " To sign in on a website, give the `reference` as the `text` of \
                    `browser_act`'s `type`.",
            },
        ]
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list", "ask"],
                    "description": "`list` returns the logins you may use and takes nothing else. `ask` asks the person to store one, and needs `name` and `purpose`."
                },
                "name": {
                    "type": "string",
                    "description": "For `ask`: a short name that tells the person which account this is. They read it, can change it, and see the login under it in their list. Programs fetch the login by it. No two logins share a name, so one for another website, or a one-time code beside a password, needs a name of its own."
                },
                "purpose": {
                    "type": "string",
                    "description": "For `ask`: what you need the login for, said to the person in a sentence. They read it as they decide whether to store it, and it is kept with the login."
                },
                "kind": {
                    "type": "string",
                    "enum": ["password", "token", "totp_secret", "ssh_key"],
                    "description": "For `ask`: what the person is to enter. `password` where left out. `token` is an access token or API key. `totp_secret` is the setup key a site shows for an authenticator app, from which Swage works out each one-time code. `ssh_key` is a private key."
                },
                "username": {
                    "type": "string",
                    "description": "For `ask`: the user name or address the login goes with, where you know it."
                },
                "site": {
                    "type": "string",
                    "description": "For `ask`: the address of the website whose page asks for the login, as scheme, host and any port, such as https://example.org, with no page in it. The login is then typed on that site alone, not even on a subdomain of it, and no program can fetch it. Leave it out for a login that a program uses."
                }
            },
            "additionalProperties": false,
            "oneOf": [
                { "properties": { "action": { "const": "list" } } },
                {
                    "properties": { "action": { "const": "ask" }, "kind": true, "username": true, "site": true },
                    "required": ["name", "purpose"]
                }
            ],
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
        .map_err(|why| ToolError::ExecutionFailed {
            name: TOOL.into(),
            message: format!("the stored logins cannot be read: {why}"),
        })?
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
            schedule_ids: Vec::new(),
            schedule_routing: Vec::new(),
        },
    )
    .await
    .map_err(failed)?;
    Ok(json!({
        "asked_for": request.name,
        "entered_at": WHERE_TO_ENTER_IT,
    }))
}
