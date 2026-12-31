//! Choosing who starts a conversation is independent of editing definitions.
use super::{NAME, agent_id, failed, insert_without_effect, invalid, map, scope, scope_word};
use crate::{service, state::AppState};
use serde_json::{Map, Value, json};
use swage_core::{GatewayError, ToolError};
use swage_storage::Topic;
use swage_tool::context::ToolContext;
use uuid::Uuid;

pub(crate) async fn named_topic(state: &AppState, name: &str) -> Result<Topic, ToolError> {
    let scopes = state.topic_store.list_scopes().await.map_err(failed)?;
    let name = name.trim();
    if let Ok(id) = name.parse::<Uuid>()
        && let Some(topic) = scopes.iter().find(|topic| topic.id == id)
    {
        return Ok(topic.clone());
    }
    let mut matching = scopes.iter().filter(|topic| {
        topic.display_name().eq_ignore_ascii_case(name)
            || (topic.is_general && name.eq_ignore_ascii_case("General"))
    });
    if let Some(topic) = matching.next()
        && matching.next().is_none()
    {
        return Ok(topic.clone());
    }
    let choices = scopes
        .iter()
        .map(|topic| format!("{} ({})", topic.display_name(), topic.id))
        .collect::<Vec<_>>()
        .join(", ");
    Err(invalid(format!(
        "'{name}' does not identify one topic. Available topics: {choices}"
    )))
}

async fn target(
    params: &Value,
    state: &AppState,
    ctx: &dyn ToolContext,
) -> Result<Option<Uuid>, ToolError> {
    if let Some(value) = params.get("topic") {
        if params.get("scope").is_some_and(|s| s != "topic") {
            return Err(invalid("A named topic cannot have global scope."));
        }
        let name = value
            .as_str()
            .ok_or_else(|| invalid("'topic' must be a name or id"))?;
        return Ok(Some(named_topic(state, name).await?.id));
    }
    if params["action"] == "list" && params.get("scope").is_none() {
        return Ok(Some(
            super::super::knowledge::session_topic(NAME, state, ctx)
                .await?
                .0,
        ));
    }
    scope(params, state, ctx).await
}

pub(super) async fn list(
    gateway: &AppState,
    params: &Value,
    ctx: &dyn ToolContext,
) -> Result<Value, ToolError> {
    let topic_id = target(params, gateway, ctx).await?;
    let definitions = service::agent_catalogue(gateway.storage.as_ref(), topic_id)
        .await
        .map_err(map)?;
    let assistant_name_available = !definitions
        .iter()
        .any(|entry| entry.definition.id == "assistant");
    let (location, configured, default_id) = if let Some(id) = topic_id {
        let topic = gateway
            .topic_store
            .get(id)
            .await
            .map_err(failed)?
            .ok_or_else(|| invalid("Topic no longer exists"))?;
        let choice = service::default_agent::choice(gateway, &topic)
            .await
            .map_err(map)?;
        (topic.location(), choice.configured, choice.effective)
    } else {
        let configured = gateway.active_config().default_agent.clone();
        let effective = configured
            .as_deref()
            .filter(|id| {
                definitions
                    .iter()
                    .any(|d| d.selectable && d.definition.id == *id)
            })
            .unwrap_or(service::BUILTIN_ASSISTANT_ID)
            .to_owned();
        let general = gateway.topic_store.general_scope().await.map_err(failed)?;
        (general.location(), configured, effective)
    };
    let definitions = definitions
        .into_iter()
        .map(|effective| {
            let scope = if effective.is_builtin {
                "built-in"
            } else {
                scope_word(effective.definition.topic_id)
            };
            let mut fields = match serde_json::to_value(&effective.definition) {
                Ok(Value::Object(fields)) => fields,
                _ => Map::new(),
            };
            fields.remove("topic_id");
            fields.insert(
                "is_default".into(),
                json!(effective.definition.id == default_id),
            );
            if effective.definition.id == service::BUILTIN_ASSISTANT_ID && assistant_name_available
            {
                fields.insert("id".into(), json!("assistant"));
            }
            fields.insert("scope".into(), json!(scope));
            fields.insert("selectable".into(), json!(effective.selectable));
            insert_without_effect(
                &mut fields,
                &service::tools_without_effect(gateway, &location, &effective.definition)?,
            );
            Ok(Value::Object(fields))
        })
        .collect::<Result<Vec<_>, GatewayError>>()
        .map_err(map)?;
    let mut response = json!({"definitions":definitions});
    if let Some(id) = configured {
        response["default_agent"] =
            if assistant_name_available && id == service::BUILTIN_ASSISTANT_ID {
                json!("assistant")
            } else {
                json!(id)
            };
    }
    Ok(response)
}

pub(super) async fn save(
    gateway: &AppState,
    params: &Value,
    ctx: &dyn ToolContext,
) -> Result<Value, ToolError> {
    let topic = target(params, gateway, ctx).await?;
    if params.get("topic").is_some()
        && let Some(allowed) = ctx.call_admission().and_then(|a| a.allowed_change())
        && allowed != json!({"topic_id":topic})
    {
        return Err(invalid(
            "The topic has changed since you were asked. Nothing was changed.",
        ));
    }
    let id = if params["action"] == "set_default" {
        Some(agent_id(params)?)
    } else {
        None
    };
    let caller = crate::config_change::ConfigChangeCaller::from_tool(NAME, ctx)?;
    service::default_agent::save(gateway, topic, id, caller)
        .await
        .map_err(|error| super::super::configuration_call_error(NAME, error))?;
    Ok(json!({"status": "saved"}))
}
