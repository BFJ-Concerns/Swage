//! Granted authoring surface for durable agent definitions — the agents a
//! person can pick when starting a session.
//!
//! The tool is a conversational front on `service::agent_definition`: every
//! write goes through that module's audited mutations, so the trail carries
//! the whole definition before and after. The tool adds what a conversation
//! needs and a whole-definition service does not: `create` refuses to
//! overwrite, `update` merges the named fields over the stored definition so
//! an omitted field is never silently cleared, and a definition's scope is
//! read from the calling session rather than taken from the model.
use async_trait::async_trait;
use serde_json::{Map, Value, json};
use swage_core::{GatewayError, ToolError};
use swage_protocol::client::context::ToolWithoutEffect;
use swage_protocol::client::settings_labels::SETTINGS_DOCUMENT;
use swage_storage::{AgentDefinition, NewAgentDefinition};
use swage_tool::approval_subject::{ReviewedVersion, VersionReview};
use swage_tool::context::ToolContext;
use swage_tool::normalisation::IgnoredArguments;
use swage_tool::tool::ToolDisplayHints;
use uuid::Uuid;

use crate::service;
use crate::state::AppState;
use crate::tool::tools_question::{self, DefinedTools};
use crate::tool::{Given, Tool};

pub struct AgentDefinitionTool;

pub const NAME: &str = swage_tool::configuration::AGENT_DEFINITION.kind();
const ACTIONS: &[&str] = &[
    "create",
    "update",
    "delete",
    "list",
    "set_default",
    "clear_default",
];
const SCOPES: &[&str] = &["global", "topic"];

fn state(ctx: &dyn ToolContext) -> Result<&AppState, ToolError> {
    super::require_gateway_state(
        ctx,
        NAME,
        "agent-definition configuration runs only in a gateway host turn",
    )
}

/// A call this tool refuses before it writes anything.
fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: NAME.into(),
        message: message.into(),
    }
    .before_execution()
}

fn failed(error: impl ToString) -> ToolError {
    ToolError::ExecutionFailed {
        name: NAME.into(),
        message: error.to_string(),
    }
}

fn map(error: GatewayError) -> ToolError {
    match error {
        GatewayError::ValidationError(message) => invalid(message),
        other => failed(other),
    }
}

fn given_string(params: &Value, key: &str) -> Result<Given<String>, ToolError> {
    match params.get(key) {
        None => Ok(Given::Absent),
        Some(Value::Null) => Ok(Given::Cleared),
        Some(Value::String(text)) => Ok(Given::Value(text.clone())),
        Some(_) => Err(invalid(format!("'{key}' must be a string"))),
    }
}

fn given_object(params: &Value, key: &str) -> Result<Given<Value>, ToolError> {
    match params.get(key) {
        None => Ok(Given::Absent),
        Some(Value::Null) => Ok(Given::Cleared),
        Some(value @ Value::Object(_)) => Ok(Given::Value(value.clone())),
        Some(_) => Err(invalid(format!("'{key}' must be an object"))),
    }
}

fn given_strings(params: &Value, key: &str) -> Result<Given<Vec<String>>, ToolError> {
    match params.get(key) {
        None => Ok(Given::Absent),
        Some(Value::Null) => Ok(Given::Cleared),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| invalid(format!("'{key}' must be an array of strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Given::Value),
        Some(_) => Err(invalid(format!("'{key}' must be an array of strings"))),
    }
}

/// A boolean argument, `None` where it is left out. Null is refused: the
/// mark is removed with false.
fn given_bool(params: &Value, key: &str) -> Result<Option<bool>, ToolError> {
    match params.get(key) {
        None => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(other) => Err(invalid(format!("{key} must be true or false, got {other}"))),
    }
}

fn given_u32(params: &Value, key: &str) -> Result<Given<u32>, ToolError> {
    match params.get(key) {
        None => Ok(Given::Absent),
        Some(Value::Null) => Ok(Given::Cleared),
        Some(value) => value
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .map(Given::Value)
            .ok_or_else(|| {
                invalid(format!(
                    "'{key}' must be an integer between 0 and {}",
                    u32::MAX
                ))
            }),
    }
}

/// A field `create` cannot do without.
fn required(given: Given<String>, key: &str) -> Result<String, ToolError> {
    given
        .into_option()
        .ok_or_else(|| invalid(format!("'{key}' is required to create an agent definition")))
}

/// A field `update` may replace but never clear: the stored text stands
/// unless new text is given.
fn replaced(given: Given<String>, current: String, key: &str) -> Result<String, ToolError> {
    match given {
        Given::Value(value) => Ok(value),
        Given::Absent => Ok(current),
        Given::Cleared => Err(invalid(format!(
            "'{key}' cannot be cleared; give the new text or leave the field out to keep it"
        ))),
    }
}

/// A field `update` may replace or clear.
fn revised<T>(given: Given<T>, current: Option<T>) -> Option<T> {
    match given {
        Given::Value(value) => Some(value),
        Given::Cleared => None,
        Given::Absent => current,
    }
}

fn agent_id(params: &Value) -> Result<String, ToolError> {
    params
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| invalid("'id' is required"))
}

/// The scope a call names, resolved to a stored row's key: `None` for a
/// global definition, the calling session's topic for `topic`. The topic is
/// the session's own — a call never names another topic.
async fn scope(
    params: &Value,
    state: &AppState,
    ctx: &dyn ToolContext,
) -> Result<Option<Uuid>, ToolError> {
    match params.get("scope").and_then(Value::as_str) {
        None | Some("global") => Ok(None),
        Some("topic") => {
            let (topic_id, _, _) = super::knowledge::session_topic(NAME, state, ctx).await?;
            Ok(Some(topic_id))
        }
        Some(other) => Err(invalid(format!(
            "unknown scope '{other}'; use one of {}",
            SCOPES.join(", ")
        ))),
    }
}

fn scope_word(topic_id: Option<Uuid>) -> &'static str {
    if topic_id.is_some() {
        "topic"
    } else {
        "global"
    }
}

fn scope_phrase(topic_id: Option<Uuid>) -> &'static str {
    if topic_id.is_some() {
        "in this session's topic"
    } else {
        "globally"
    }
}

async fn scope_for_session(
    params: &Value,
    state: &AppState,
    session_id: Uuid,
) -> Result<Option<Uuid>, ToolError> {
    match params.get("scope").and_then(Value::as_str) {
        None | Some("global") => Ok(None),
        Some("topic") => {
            let session = state
                .storage
                .get_session(session_id)
                .await
                .map_err(failed)?
                .ok_or_else(|| failed("the calling session no longer exists"))?;
            Ok(Some(session.topic_id))
        }
        Some(other) => Err(invalid(format!(
            "unknown scope '{other}'; use one of {}",
            SCOPES.join(", ")
        ))),
    }
}

/// Look up the stored agent definition addressed by `params` in `session_id`'s
/// scope (best-effort, for wording/diff rendering).
pub(crate) async fn stored_for_session(
    state: &AppState,
    session_id: Uuid,
    params: &Value,
) -> Option<AgentDefinition> {
    let id = params.get("id").and_then(Value::as_str)?;
    let topic_id = scope_for_session(params, state, session_id).await.ok()?;
    stored(state, id, topic_id).await.ok().flatten()
}

/// Exhaustive snapshot of the stored agent definition fields an approval turns
/// on; omits only `created_at` and `updated_at` timestamps so restoring an
/// identical definition still matches while any field change invalidates it.
fn agent_snapshot(def: &AgentDefinition) -> Value {
    let AgentDefinition {
        id,
        topic_id,
        display_name,
        description,
        instructions,
        model_id,
        tool_permissions,
        skills,
        output_schema,
        output_max_retries,
        light_work,
        // Timestamps do not change what the agent does.
        created_at: _,
        updated_at: _,
    } = def;
    json!({
        "id": id,
        "topic_id": topic_id,
        "display_name": display_name,
        "description": description,
        "instructions": instructions,
        "model_id": model_id,
        "tool_permissions": tool_permissions,
        "skills": skills,
        "output_schema": output_schema,
        "output_max_retries": output_max_retries,
        "light_work": light_work,
    })
}

/// What an agent that exists may call once a call with `params`, made in
/// `session_id`, has added, updated, or removed a definition of it, where that
/// is not what it may call now. Uses the exact same identifier and scope
/// resolution as `execute` so review and save can never disagree.
pub(crate) async fn changed_tools(
    state: &AppState,
    session_id: Uuid,
    params: &Value,
) -> Result<Option<DefinedTools>, ToolError> {
    let action = match params.get("action").and_then(Value::as_str) {
        Some(action @ ("create" | "update" | "delete")) => action,
        _ => return Ok(None),
    };
    let Some(id) = params.get("id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let topic_id = scope_for_session(params, state, session_id).await?;
    let here = stored(state, id, topic_id).await?;
    let general_def = match topic_id {
        Some(_) => stored(state, id, None).await?,
        None => None,
    };
    let general = general_def
        .as_ref()
        .map(|definition| definition.tool_permissions.clone());
    let target = json!({
        "kind": "agent",
        "id": id,
        "scope": topic_id.map(|id| id.to_string()),
    });
    let snapshot = json!({
        "existing": here.as_ref().map(agent_snapshot),
        "general": general_def.as_ref().map(agent_snapshot),
        "params": params,
    });
    let (now, then, force_review) = match (action, here) {
        ("create", None) => {
            let now = match general {
                Some(now) => now,
                None if left_behind(state, id, topic_id).await? => None,
                // With nothing to stand in front of and no conversation of
                // its own there is no agent yet.
                None => return Ok(None),
            };
            let then = given_object(params, "tool_permissions")?.into_option();
            (now, then, false)
        }
        ("update", Some(here)) => {
            let given = given_object(params, "tool_permissions")?;
            let after = revised(given, here.tool_permissions.clone());
            (
                here.tool_permissions,
                after,
                params.get("tool_permissions").is_some(),
            )
        }
        // With none left, the settings alone decide.
        ("delete", Some(here)) => (here.tool_permissions, general.flatten(), false),
        _ => return Ok(None),
    };
    Ok((force_review || now != then)
        .then_some(DefinedTools::with_snapshot(target, now, then, snapshot)))
}

/// Format every field that `params` sets or changes on an agent definition,
/// with its new value, for the review note and limits-change question.
pub(crate) fn format_agent_changes(
    params: &Value,
    existing: Option<&AgentDefinition>,
    include_tools: bool,
) -> String {
    let mut lines = Vec::new();
    let json_text =
        |value: &Value| serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    if let Some(name) = params.get("display_name").and_then(Value::as_str)
        && existing.is_none_or(|prev| prev.display_name != name)
    {
        lines.push(format!("- Display name: “{name}”"));
    }
    if let Some(description) = params.get("description").and_then(Value::as_str)
        && existing.is_none_or(|prev| prev.description != description)
    {
        lines.push(format!("- Description: {description}"));
    }
    if let Some(instructions) = params.get("instructions").and_then(Value::as_str)
        && existing.is_none_or(|prev| prev.instructions != instructions)
    {
        lines.push(format!("- Instructions:\n\n{instructions}"));
    }
    if let Some(model_val) = params.get("model_id") {
        let new_model = model_val.as_str();
        if existing.is_none_or(|prev| prev.model_id.as_deref() != new_model) {
            match new_model {
                Some(model) => lines.push(format!("- Model: “{model}”")),
                None => lines.push("- Model: cleared (use default)".to_owned()),
            }
        }
    }
    if let Some(light_work) = params.get("light_work").and_then(Value::as_bool)
        && existing.is_none_or(|prev| prev.light_work != light_work)
    {
        lines.push(format!(
            "- Light work: {}",
            if light_work { "yes" } else { "no" }
        ));
    }
    if include_tools && let Some(tools) = params.get("tool_permissions") {
        let new_tools = if tools.is_null() {
            None
        } else {
            Some(tools.clone())
        };
        if existing.is_none_or(|prev| prev.tool_permissions != new_tools) {
            match new_tools {
                Some(tools) => lines.push(format!("- Tool permissions:\n\n{}", json_text(&tools))),
                None => lines.push(
                    "- Tool permissions: cleared (every tool your settings allow)".to_owned(),
                ),
            }
        }
    }
    if let Some(skills) = params.get("skills") {
        let new_skills: Vec<String> = if skills.is_null() {
            Vec::new()
        } else {
            serde_json::from_value(skills.clone()).unwrap_or_default()
        };
        if existing.is_none_or(|prev| prev.skills != new_skills) {
            if !new_skills.is_empty() {
                lines.push(format!("- Skills: {}", new_skills.join(", ")));
            } else if skills.is_null() {
                lines.push("- Skills: cleared".to_owned());
            } else {
                lines.push("- Skills: none".to_owned());
            }
        }
    }
    if let Some(schema) = params.get("output_schema") {
        let new_schema = if schema.is_null() {
            None
        } else {
            Some(schema.clone())
        };
        if existing.is_none_or(|prev| prev.output_schema != new_schema) {
            match new_schema {
                Some(schema) => lines.push(format!("- Output schema:\n\n{}", json_text(&schema))),
                None => lines.push("- Output schema: cleared (free-form reply)".to_owned()),
            }
        }
    }
    if let Some(retries) = params.get("output_max_retries") {
        let new_retries = retries.as_u64().and_then(|v| u32::try_from(v).ok());
        if existing.is_none_or(|prev| prev.output_max_retries != new_retries) {
            match new_retries {
                Some(n) => lines.push(format!("- Output max retries: {n}")),
                None => lines.push("- Output max retries: cleared (use default)".to_owned()),
            }
        }
    }
    lines.join("\n")
}

/// Snapshot of a non-limits `agent_definition` mutation for [`VersionReview`],
/// binding both the stored definition (if any) and the proposed fields.
async fn version_identity(
    state: &AppState,
    params: &Value,
    ctx: &dyn ToolContext,
) -> Result<Option<(Value, String)>, ToolError> {
    let action = match params.get("action").and_then(Value::as_str) {
        Some(action @ ("create" | "update" | "delete")) => action,
        _ => return Ok(None),
    };
    let id = agent_id(params)?;
    let topic_id = scope(params, state, ctx).await?;
    let existing = stored(state, &id, topic_id).await?;
    let general = match topic_id {
        Some(_) => stored(state, &id, None).await?,
        None => None,
    };
    let identity = json!({
        "action": action,
        "id": id,
        "topic_id": topic_id,
        "existing": existing.as_ref().map(agent_snapshot),
        "general": general.as_ref().map(agent_snapshot),
        "params": params,
    });
    let scope_text = scope_phrase(topic_id);
    let mut note = match action {
        "create" => format!("Create agent definition '{id}' {scope_text}."),
        "update" => format!("Update agent definition '{id}' {scope_text}."),
        "delete" => format!("Delete agent definition '{id}' {scope_text}."),
        _ => unreachable!(),
    };
    if matches!(action, "create" | "update") {
        let details = format_agent_changes(params, existing.as_ref(), true);
        if !details.is_empty() {
            note.push_str("\n\n");
            note.push_str(&details);
        }
    }
    Ok(Some((identity, note)))
}

#[async_trait]
impl VersionReview for AgentDefinitionTool {
    async fn inspect(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        let gateway = state(ctx)?;
        Ok(version_identity(gateway, params, ctx)
            .await?
            .map(|(identity, note)| ReviewedVersion::new(&identity, note)))
    }
}

/// Whether a session goes on under `id` with no definition of it, which one
/// stored at `topic_id` would govern: the topic's, or, for a general one,
/// those of every topic with no definition of its own.
async fn left_behind(
    state: &AppState,
    id: &str,
    topic_id: Option<Uuid>,
) -> Result<bool, ToolError> {
    // The built-in agents run under their ids without a stored definition,
    // and none can be stored for them.
    if service::is_built_in(id) {
        return Ok(false);
    }
    let sessions = state
        .storage
        .list_sessions_by_agent_id(id)
        .await
        .map_err(failed)?;
    let topics: std::collections::BTreeSet<Uuid> = sessions
        .into_iter()
        .map(|session| session.topic_id)
        .collect();
    if let Some(topic_id) = topic_id {
        return Ok(topics.contains(&topic_id));
    }
    for topic in topics {
        if stored(state, id, Some(topic)).await?.is_none() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What the call made in `ctx` changes of what an agent that exists may call
/// ([`changed_tools`]).
async fn changed_tools_in(
    gateway: &AppState,
    params: &Value,
    ctx: &dyn ToolContext,
) -> Result<Option<DefinedTools>, ToolError> {
    match session_id(ctx) {
        Some(session_id) => changed_tools(gateway, session_id, params).await,
        None => Ok(None),
    }
}

/// The definition stored at exactly this scope, if any — no shadowing: a
/// topic row and a global row with one id are two definitions.
async fn stored(
    state: &AppState,
    id: &str,
    topic_id: Option<Uuid>,
) -> Result<Option<AgentDefinition>, ToolError> {
    Ok(state
        .storage
        .list_agent_definitions(topic_id)
        .await
        .map_err(failed)?
        .into_iter()
        .find(|definition| definition.id == id))
}

fn session_id(ctx: &dyn ToolContext) -> Option<Uuid> {
    ctx.session_id().parse().ok()
}

/// A stored definition as the tool reports it: its fields with `scope` in
/// place of the row's topic id.
fn definition_json(definition: &AgentDefinition) -> Map<String, Value> {
    let mut fields = match serde_json::to_value(definition) {
        Ok(Value::Object(fields)) => fields,
        _ => Map::new(),
    };
    fields.remove("topic_id");
    fields.insert("scope".into(), json!(scope_word(definition.topic_id)));
    fields
}

/// What a stored definition names to no effect where it is stored: in its
/// topic, or in the general scope for one every topic sees.
async fn without_effect_at_its_scope(
    state: &AppState,
    definition: AgentDefinition,
) -> Result<Vec<ToolWithoutEffect>, GatewayError> {
    let topic = match definition.topic_id {
        Some(id) => state
            .topic_store
            .get(id)
            .await?
            .ok_or(GatewayError::TopicNotFound { id })?,
        None => state.topic_store.general_scope().await?,
    };
    let definition = service::stored_definition(definition).definition;
    service::tools_without_effect(state, &topic.location(), &definition)
}

/// What a create, update or list result says beside a definition's
/// `tools_without_effect`, as `tools_without_effect_note`: the names, why
/// each gives the agent nothing and where that is changed, and that the
/// person is to be told. `None` for a definition that names nothing to no
/// effect, which carries no note.
///
/// The calling agent reads this having just saved or listed the definition,
/// and may be about to report the agent as made. The note leaves it nothing
/// to try: what withholds a tool is the person's to change, and this tool
/// reaches none of it. A name under several rules is on a line for each, so
/// the note asks for what every line that lists a name says: an agent that
/// passed on one change would leave the person with a tool still withheld.
fn without_effect_note(tools: &[ToolWithoutEffect]) -> Option<String> {
    if tools.is_empty() {
        return None;
    }
    Some(format!(
        "An agent run under this definition starts without these tools, though the \
         definition names them:\n{}\n\n\
         Tell the person which of these names have no effect and, from every line that \
         lists a name, why and where that is changed, and do not describe the agent as \
         having them. What the installation's rules or a `config.toml` withhold is the \
         person's to change: no call to `{NAME}` grants it.",
        swage_context::tools_without_effect::lines(tools)
    ))
}

/// Put what a definition names to no effect among the fields a result shows
/// of it, with the note that explains a list that is not empty.
fn insert_without_effect(fields: &mut Map<String, Value>, tools: &[ToolWithoutEffect]) {
    fields.insert("tools_without_effect".into(), json!(tools));
    if let Some(note) = without_effect_note(tools) {
        fields.insert("tools_without_effect_note".into(), json!(note));
    }
}

/// The change the service reports, with the definition as it now stands.
async fn changed(
    state: &AppState,
    change: service::AgentDefinitionChange,
) -> Result<Value, ToolError> {
    let definition = match stored(state, &change.agent_id, change.topic_id)
        .await
        .map_err(ToolError::after_execution)?
    {
        Some(definition) => {
            let mut fields = definition_json(&definition);
            let tools = without_effect_at_its_scope(state, definition)
                .await
                .map_err(|error| failed(error).after_execution())?;
            insert_without_effect(&mut fields, &tools);
            Some(fields)
        }
        None => None,
    };
    Ok(json!({
        "id": change.agent_id,
        "scope": scope_word(change.topic_id),
        "summary": change.summary,
        "definition": definition,
    }))
}

#[async_trait]
impl Tool for AgentDefinitionTool {
    fn effect(&self, params: &Value) -> swage_tool::session_policy::CallEffect {
        use swage_tool::session_policy::CallEffect;
        match params.get("action").and_then(Value::as_str) {
            Some("list") => CallEffect::Observe,
            // The next sessions run under the chosen agent's instructions and
            // grants, as with `topic`'s `set_default_agent`, which makes the
            // same choice and is reviewed the same.
            Some("set_default" | "clear_default") => CallEffect::Admit,
            _ => CallEffect::Act,
        }
    }

    /// What an agent that exists may call is part of how limited it is.
    /// Whether adding or removing a definition changes that depends on what
    /// is stored, so those ask as they run ([`changed_tools`]).
    fn changes_limits(&self, params: &Value) -> bool {
        params["action"] == "update" && params.get("tool_permissions").is_some()
    }

    /// Choosing the starting agent and editing a definition are different
    /// things to allow, so each action is asked about apart.
    fn approval_action_argument(&self) -> Option<&str> {
        Some("action")
    }

    fn version_review(&self) -> Option<&dyn VersionReview> {
        Some(self)
    }

    fn name(&self) -> &str {
        NAME
    }

    fn description(&self) -> &str {
        "Create, update, delete or list agent definitions, and choose which agent new \
         conversations start with. A definition is a named agent a person can choose when \
         starting a session, with its own instructions, model, tool limits, skills and \
         form of reply. Use it when the person wants an agent made, changed or removed for \
         later sessions, asks which agents exist, or wants new conversations to open with \
         another. Nothing here changes the session you are in, unless it runs under the \
         definition changed, which then applies from its next turn. `action` says which of \
         these the call does:\n\n\
         - `create` needs `id`, `display_name`, `description` and `instructions`. It also \
         takes `model_id`, `light_work`, `tool_permissions`, `skills`, `output_schema` and \
         `output_max_retries`.\n\
         - `update` changes the fields it is given, and null clears an optional one. A \
         text replaces the whole of the stored one, so `list` first to change part of it.\n\
         - `delete` is permanent. A session running under the agent falls back to the \
         configuration's defaults, or, where a topic's definition is deleted, to a global \
         one with the same id. Its schedules stay but no longer run, and are returned in \
         `schedules_that_no_longer_run`: tell the person which. Each runs again once the \
         agent is created again where it was, or can be made anew for another agent with \
         `schedule`.\n\
         - `list` gives every definition this session's topic sees, shipped ones included. \
         `selectable` marks one a session can start as, and `is_default` the one new \
         conversations in this topic start with.\n\
         - `set_default` makes the agent `id` the one new conversations start with, and \
         `clear_default` removes that choice. A topic with no choice of its own follows \
         the installation's, and the installation without one starts with the built-in \
         assistant, as anywhere does while the agent chosen is deleted or cannot be \
         selected.\n\n\
         `scope` is every topic (`global`) unless you give `topic`, for this session's \
         topic alone. The built-in assistant and the memory curator cannot be changed or \
         deleted.\n\n\
         A definition only narrows the tools the configuration grants. Which tools wait \
         for the person's yes is not set here, and an agent can ask for a tool it does not \
         start with unless it is denied. `tools_without_effect` in a result names the \
         allowed tools that give the agent nothing as the installation stands, and the \
         note beside it says why, where that is changed and what to tell the person. How \
         much an agent reasons goes by its model's default effort, which is \
         `model_provider`'s."
    }

    fn display_hints(&self) -> ToolDisplayHints {
        ToolDisplayHints {
            summary_param: Some("id"),
        }
    }

    fn parameters(&self) -> Value {
        let string_array = |description: &str| json!({"type": "array", "items": {"type": "string"}, "description": description});
        let allow_rules = SETTINGS_DOCUMENT.label(&["tools", "allow"]);
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ACTIONS,
                    "description": "What the call does, as the tool's description sets out: \
                        `create`, `update` or `delete` a definition, `list` them, or `set_default` \
                        or `clear_default` for the starting agent. `create` is refused where the \
                        definition exists at that scope, and `update` where it does not."
                },
                "id": {
                    "type": "string",
                    "description": "The definition's lasting identifier, in lowercase ASCII \
                        letters, digits and hyphens. People know the agent by `display_name`, so \
                        find the id of one they name with `list`. Every action but `list` and \
                        `clear_default` needs it."
                },
                "scope": {
                    "type": "string",
                    "enum": SCOPES,
                    "description": "`global`, the default, or `topic`: where the definition is, or \
                        whose starting agent is chosen. A topic's definition hides a global one \
                        with the same id there. The installation's starting agent is a global \
                        definition or the built-in assistant, and a topic's is any agent `list` \
                        shows as `selectable`."
                },
                "display_name": {
                    "type": "string",
                    "description": "The name people see when they choose an agent and in the agent settings."
                },
                "description": {
                    "type": "string",
                    "description": "One or two sentences on what the agent is for, shown beside its name in the agent settings."
                },
                "instructions": {
                    "type": "string",
                    "description": "The agent's standing instructions, complete, as it will read them at the start of every session, after the operator's own guidance."
                },
                "model_id": {
                    "type": ["string", "null"],
                    "description": "The catalogue id of the model its sessions run on, unless the \
                        person picks another. Without one, a conversation opened under the agent \
                        starts on the default model, and work delegated to it runs on the model of \
                        the conversation that delegated. A refusal names the ids there are."
                },
                "light_work": {
                    "type": "boolean",
                    "description": "True where the work other agents delegate to this one is \
                        simple enough for a smaller model. It then runs on the Light work model, \
                        where one is chosen and the definition names no `model_id`. A conversation \
                        the person opens under the agent is not affected."
                },
                "tool_permissions": {
                    "type": ["object", "null"],
                    "description": "The tools the agent starts with, and those kept from it throughout. Left out on `create`, it has all that the configuration grants.",
                    "properties": {
                        "allow": string_array(&format!("The tools it starts with: tool names, bundles defined in `bundles` here, or `*` for all that the configuration grants. A tool counts only where the applicable {allow_rules} reach it too. A bundle from the installation's settings is not read here.")),
                        "deny": string_array("Tool names, bundles and patterns kept from it even where allowed. A bundle not defined in `bundles` is the installation's."),
                        "bundles": {
                            "type": "object",
                            "additionalProperties": {"type": "array", "items": {"type": "string"}},
                            "description": "Each bundle's name with the tools it stands for. Give an empty object where there are none."
                        }
                    },
                    "required": ["allow", "deny", "bundles"],
                    "additionalProperties": false
                },
                "skills": {
                    "type": ["array", "null"],
                    "items": {"type": "string"},
                    "description": "The names of the skills the agent has in use in every session, as the skill catalogue lists them."
                },
                "output_schema": {
                    "type": ["object", "null"],
                    "description": "A JSON Schema the agent's final reply must satisfy. One that does not is retried. Without it, replies are free-form."
                },
                "output_max_retries": {
                    "type": ["integer", "null"],
                    "minimum": 0,
                    "maximum": u32::MAX,
                    "description": "How many times a reply failing `output_schema` is retried before the turn fails, in place of the configured default."
                }
            },
            "oneOf": [
                { "properties": { "action": { "const": "list" } } },
                { "properties": { "action": { "const": "clear_default" } } },
                { "properties": { "action": { "enum": ["set_default", "delete"] } }, "required": ["id"] },
                {
                    "properties": {
                        "action": { "const": "create" },
                        "model_id": true, "light_work": true, "tool_permissions": true,
                        "skills": true, "output_schema": true, "output_max_retries": true
                    },
                    "required": ["id", "display_name", "description", "instructions"]
                },
                {
                    "properties": {
                        "action": { "const": "update" },
                        "display_name": true, "description": true, "instructions": true,
                        "model_id": true, "light_work": true, "tool_permissions": true,
                        "skills": true, "output_schema": true, "output_max_retries": true
                    },
                    "required": ["id"]
                }
            ],
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn ignored_arguments(&self) -> &[IgnoredArguments] {
        &[IgnoredArguments {
            action: "list",
            arguments: &[
                "id",
                "scope",
                "display_name",
                "description",
                "instructions",
                "model_id",
                "light_work",
                "tool_permissions",
                "skills",
                "output_schema",
                "output_max_retries",
            ],
        }]
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let gateway = state(ctx)?;
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("'action' is required"))?;
        match action {
            "list" => {
                let (topic_id, _, _) = super::knowledge::session_topic(NAME, gateway, ctx).await?;
                let definitions =
                    service::effective_agent_definitions(gateway.storage.as_ref(), topic_id)
                        .await
                        .map_err(map)?;
                let assistant_name_available = !definitions
                    .iter()
                    .any(|entry| entry.definition.id == "assistant");
                let topic = gateway
                    .topic_store
                    .get(topic_id)
                    .await
                    .map_err(failed)?
                    .ok_or_else(|| invalid("Topic no longer exists"))?;
                let choice = service::default_agent::choice(gateway, &topic)
                    .await
                    .map_err(map)?;
                let default_id = choice.effective;
                let location = topic.location();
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
                        if effective.definition.id == service::BUILTIN_ASSISTANT_ID
                            && assistant_name_available
                        {
                            fields.insert("id".into(), json!("assistant"));
                        }
                        fields.insert("scope".into(), json!(scope));
                        fields.insert("selectable".into(), json!(effective.selectable));
                        insert_without_effect(
                            &mut fields,
                            &service::tools_without_effect(
                                gateway,
                                &location,
                                &effective.definition,
                            )?,
                        );
                        Ok(Value::Object(fields))
                    })
                    .collect::<Result<Vec<_>, GatewayError>>()
                    .map_err(map)?;
                Ok(json!({"definitions": definitions}))
            }
            "set_default" | "clear_default" => {
                let topic = scope(&params, gateway, ctx).await?;
                let id = if action == "set_default" {
                    Some(agent_id(&params)?)
                } else {
                    None
                };
                let caller = crate::config_change::ConfigChangeCaller::from_tool(NAME, ctx)?;
                service::default_agent::save(gateway, topic, id, caller)
                    .await
                    .map_err(|error| super::configuration_call_error(NAME, error))?;
                Ok(json!({"status": "saved"}))
            }
            "create" => {
                let asked = changed_tools_in(gateway, &params, ctx).await?;
                let approved = tools_question::yes_to(asked.as_ref(), NAME, &params, ctx).await?;
                let write = gateway.agent_definition_writes.lock().await;
                let guard = gateway.config_updates.lock().await;
                let now = changed_tools_in(gateway, &params, ctx).await?;
                tools_question::still_as_asked(NAME, now.as_ref(), asked.as_ref(), &approved, ctx)?;
                if !approved.is_fresh()
                    && let Some(reviewed) = ctx.reviewed_version()
                {
                    let current = version_identity(gateway, &params, ctx)
                        .await?
                        .map(|(identity, _)| swage_core::canonical_json_hash(&identity));
                    if current.as_deref() != Some(reviewed.as_str()) {
                        return Err(invalid(
                            "another change to this definition was saved meanwhile, so nothing was done",
                        ));
                    }
                }
                let notice =
                    tools_question::notice(gateway, ctx, now.is_some(), NAME, &params).await;
                let id = agent_id(&params)?;
                let topic_id = scope(&params, gateway, ctx).await?;
                if stored(gateway, &id, topic_id).await?.is_some() {
                    return Err(invalid(format!(
                        "an agent definition '{id}' already exists {}; use action 'update' to change it",
                        scope_phrase(topic_id)
                    )));
                }
                let definition = NewAgentDefinition {
                    light_work: given_bool(&params, "light_work")?.unwrap_or(false),
                    id,
                    topic_id,
                    display_name: required(given_string(&params, "display_name")?, "display_name")?,
                    description: required(given_string(&params, "description")?, "description")?,
                    instructions: required(given_string(&params, "instructions")?, "instructions")?,
                    model_id: given_string(&params, "model_id")?.into_option(),
                    tool_permissions: given_object(&params, "tool_permissions")?.into_option(),
                    skills: given_strings(&params, "skills")?
                        .into_option()
                        .unwrap_or_default(),
                    output_schema: given_object(&params, "output_schema")?.into_option(),
                    output_max_retries: given_u32(&params, "output_max_retries")?.into_option(),
                };
                let change = service::upsert_agent_definition_locked(
                    gateway,
                    guard,
                    definition,
                    NAME,
                    session_id(ctx),
                )
                .await
                .map_err(map)?;
                let result = changed(gateway, change).await;
                drop(write);
                tools_question::tell(gateway, ctx, notice).await;
                result
            }
            "update" => {
                let asked = changed_tools_in(gateway, &params, ctx).await?;
                let approved = tools_question::yes_to(asked.as_ref(), NAME, &params, ctx).await?;
                let write = gateway.agent_definition_writes.lock().await;
                let guard = gateway.config_updates.lock().await;
                let now = changed_tools_in(gateway, &params, ctx).await?;
                tools_question::still_as_asked(NAME, now.as_ref(), asked.as_ref(), &approved, ctx)?;
                if !approved.is_fresh()
                    && let Some(reviewed) = ctx.reviewed_version()
                {
                    let current = version_identity(gateway, &params, ctx)
                        .await?
                        .map(|(identity, _)| swage_core::canonical_json_hash(&identity));
                    if current.as_deref() != Some(reviewed.as_str()) {
                        return Err(invalid(
                            "another change to this definition was saved meanwhile, so nothing was done",
                        ));
                    }
                }
                let id = agent_id(&params)?;
                let topic_id = scope(&params, gateway, ctx).await?;
                let Some(current) = stored(gateway, &id, topic_id).await? else {
                    return Err(invalid(format!(
                        "no agent definition '{id}' exists {}; use action 'create' to add one",
                        scope_phrase(topic_id)
                    )));
                };
                let tools = revised(
                    given_object(&params, "tool_permissions")?,
                    current.tool_permissions.clone(),
                );
                let notice = tools_question::notice(
                    gateway,
                    ctx,
                    tools != current.tool_permissions,
                    NAME,
                    &params,
                )
                .await;
                let definition = NewAgentDefinition {
                    light_work: given_bool(&params, "light_work")?.unwrap_or(current.light_work),
                    id,
                    topic_id,
                    display_name: replaced(
                        given_string(&params, "display_name")?,
                        current.display_name,
                        "display_name",
                    )?,
                    description: replaced(
                        given_string(&params, "description")?,
                        current.description,
                        "description",
                    )?,
                    instructions: replaced(
                        given_string(&params, "instructions")?,
                        current.instructions,
                        "instructions",
                    )?,
                    model_id: revised(given_string(&params, "model_id")?, current.model_id),
                    tool_permissions: tools,
                    skills: revised(given_strings(&params, "skills")?, Some(current.skills))
                        .unwrap_or_default(),
                    output_schema: revised(
                        given_object(&params, "output_schema")?,
                        current.output_schema,
                    ),
                    output_max_retries: revised(
                        given_u32(&params, "output_max_retries")?,
                        current.output_max_retries,
                    ),
                };
                let change = service::upsert_agent_definition_locked(
                    gateway,
                    guard,
                    definition,
                    NAME,
                    session_id(ctx),
                )
                .await
                .map_err(map)?;
                let result = changed(gateway, change).await;
                drop(write);
                tools_question::tell(gateway, ctx, notice).await;
                result
            }
            "delete" => {
                let asked = changed_tools_in(gateway, &params, ctx).await?;
                let approved = tools_question::yes_to(asked.as_ref(), NAME, &params, ctx).await?;
                let write = gateway.agent_definition_writes.lock().await;
                let guard = gateway.config_updates.lock().await;
                let now = changed_tools_in(gateway, &params, ctx).await?;
                tools_question::still_as_asked(NAME, now.as_ref(), asked.as_ref(), &approved, ctx)?;
                if !approved.is_fresh()
                    && let Some(reviewed) = ctx.reviewed_version()
                {
                    let current = version_identity(gateway, &params, ctx)
                        .await?
                        .map(|(identity, _)| swage_core::canonical_json_hash(&identity));
                    if current.as_deref() != Some(reviewed.as_str()) {
                        return Err(invalid(
                            "another change to this definition was saved meanwhile, so nothing was done",
                        ));
                    }
                }
                let notice =
                    tools_question::notice(gateway, ctx, now.is_some(), NAME, &params).await;
                let id = agent_id(&params)?;
                let topic_id = scope(&params, gateway, ctx).await?;
                let change = service::delete_agent_definition_locked(
                    gateway,
                    guard,
                    &id,
                    topic_id,
                    NAME,
                    session_id(ctx),
                )
                .await
                .map_err(map)?;
                drop(write);
                tools_question::tell(gateway, ctx, notice).await;
                let mut answer = json!({
                    "id": change.agent_id,
                    "scope": scope_word(change.topic_id),
                    "summary": change.summary,
                });
                if !change.schedules_without_agent.is_empty() {
                    answer["schedules_that_no_longer_run"] = change
                        .schedules_without_agent
                        .iter()
                        .map(|schedule| json!({ "id": schedule.id, "message": schedule.message }))
                        .collect();
                }
                Ok(answer)
            }
            other => Err(invalid(format!(
                "unknown action '{other}'; use one of {}",
                ACTIONS.join(", ")
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_config::model::{ModelCapabilitiesConfig, ModelEndpointConfig};
    use swage_provider::LlmProvider;
    use swage_storage::{
        AgentDefinitionStore, AuditStore, NewSession, NewTopic, SessionOrigin, SessionStore,
        SqliteStorage, Storage, TopicStore,
    };
    use swage_tool::context::MockToolContext;
    use tokio::sync::mpsc;

    use super::*;

    /// The refusal inside an error the tool declares it made before
    /// writing anything.
    fn refused(error: &ToolError) -> &ToolError {
        match error {
            ToolError::BeforeExecution { source } => source,
            other => panic!("expected a refusal before execution, got {other:?}"),
        }
    }
    use crate::test_support::MockProvider;
    use crate::tool_executor::GatewayToolContext;

    const CONFIGURED_MODEL: &str = "local-small";

    /// A session in a topic, on a gateway whose catalogue configures one
    /// model, with the tool context that session's turn would carry.
    async fn session_ctx() -> (GatewayToolContext, AppState, Arc<SqliteStorage>, Uuid) {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = TopicStore::create(
            storage.as_ref(),
            NewTopic {
                name: "Planning".into(),
                slug: "planning".into(),
            },
        )
        .await
        .unwrap();
        let session = storage
            .create_session(NewSession {
                topic_id: topic.id,
                agent_id: "gateway".into(),
                origin: SessionOrigin::Direct,
                metadata: None,
                active_workspace_attachment_id: None,
            })
            .await
            .unwrap();
        let mut config = swage_config::ResolvedConfig::default();
        config.models.entries.insert(
            CONFIGURED_MODEL.into(),
            ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "small".into(),
                aliases: vec![],
                context_window: None,
                generation_preset: None,
                default_effort: None,
                capabilities: ModelCapabilitiesConfig::default(),
                listed: Default::default(),
                checked: Default::default(),
                missing_from_listing: false,
                offered: true,
                from_listing: false,
                served_api: None,
            },
        );
        let provider = Arc::new(MockProvider::new(vec![]));
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            provider as Arc<dyn LlmProvider>,
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let base = MockToolContext {
            agent_id: "gateway".into(),
            session_id: session.id.to_string(),
            working_directory: std::env::temp_dir(),
            allowed_paths: vec![],
            user_info: None,
            call_id: None,
            turn_id: None,
        };
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let ctx = GatewayToolContext::new(&base, ws_tx, Arc::clone(&storage) as Arc<dyn Storage>)
            .with_app_state(Some(state.clone()));
        (ctx, state, storage, topic.id)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_partial_update_keeps_a_bundle_rename_already_under_way() {
        let (ctx, state, _, _) = session_ctx().await;
        let mut create = heron(None);
        let denying = |name: &str| json!({"allow":["*"],"deny":[name],"bundles":{}});
        create["tool_permissions"] = denying("review");
        AgentDefinitionTool.execute(create, &ctx).await.unwrap();
        let saving = state.config_updates.lock().await;
        let current = stored(&state, "heron", None).await.unwrap().unwrap();
        let mut edit = Box::pin(AgentDefinitionTool.execute(
            json!({
                "action":"update","id":"heron","display_name":"Changed"
            }),
            &ctx,
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut edit)
                .await
                .is_err()
        );
        service::replace_agent_tool_permissions(&state, &current, denying("checks"))
            .await
            .unwrap();
        drop(saving);
        edit.await.unwrap();
        let saved = stored(&state, "heron", None).await.unwrap().unwrap();
        assert_eq!(saved.display_name, "Changed");
        assert_eq!(saved.tool_permissions, Some(denying("checks")));
    }

    fn heron(scope: Option<&str>) -> Value {
        let mut call = json!({
            "action": "create",
            "id": "heron",
            "display_name": "Heron",
            "description": "Watches the water and strikes once.",
            "instructions": "Answer in one sentence.",
            "model_id": CONFIGURED_MODEL,
            "skills": ["source-checking"],
        });
        if let Some(scope) = scope {
            call["scope"] = json!(scope);
        }
        call
    }

    async fn definition_changes(storage: &SqliteStorage) -> Vec<swage_storage::AuditEvent> {
        storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| {
                event.event_kind == "configuration_change"
                    && event.entity_kind == "agent_definition"
            })
            .collect()
    }

    /// Whoever saves or lists a definition is told which of its tools the
    /// installation's rules leave without effect, with a note on why, until
    /// those rules name them.
    /// The starting agent is chosen here and with `topic`, and either is
    /// reviewed alike: widening what later sessions reach, under a subject
    /// of its own that no answer to another action covers.
    #[test]
    fn choosing_the_starting_agent_is_reviewed_as_the_topic_tool_s_choice_is() {
        use swage_protocol::client::question::QuestionSubject;
        use swage_tool::approval_subject::approval_subject;
        use swage_tool::session_policy::CallEffect;

        let topic = crate::tool::resource::resource_tools()
            .into_iter()
            .find(|tool| tool.name() == "topic")
            .expect("the topic tool");
        let theirs = topic.effect(&json!({"operation": "set_default_agent"}));
        assert_eq!(theirs, CallEffect::Admit);
        for action in ["set_default", "clear_default"] {
            assert_eq!(
                AgentDefinitionTool.effect(&json!({"action": action})),
                theirs
            );
            assert_eq!(
                approval_subject(&AgentDefinitionTool, &json!({"action": action})),
                QuestionSubject::ToolCall {
                    tool: NAME.into(),
                    action: Some(action.into()),
                }
            );
        }
        assert_eq!(
            AgentDefinitionTool.effect(&json!({"action": "update"})),
            CallEffect::Act
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_definition_is_reported_with_the_tools_it_names_without_effect() {
        let (ctx, state, _storage, _) = session_ctx().await;
        let tool = AgentDefinitionTool;
        let missing = json!([
            {"name": "channel", "reason": "not_allowed"},
            {"name": "settings", "reason": "not_allowed"},
        ]);

        let allow = |tools: &[&str]| {
            let mut config = state.active_config();
            config.runtime.tools.permissions.allow =
                tools.iter().map(|tool| (*tool).to_owned()).collect();
            *state.runtime_config.write().unwrap() = config;
        };
        allow(&["shell"]);

        let assert_explained = |definition: &Value| {
            let note = definition["tools_without_effect_note"].as_str().unwrap();
            assert!(note.contains("- `channel`, `settings`: "), "{note}");
        };

        for scope in ["global", "topic"] {
            let mut call = heron(Some(scope));
            call["tool_permissions"] =
                json!({"allow": ["settings", "channel"], "deny": [], "bundles": {}});
            let created = tool.execute(call, &ctx).await.expect("create");
            assert_eq!(created["definition"]["tools_without_effect"], missing);
            assert_explained(&created["definition"]);
        }
        let listed = |listing: Value| {
            listing["definitions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["id"] == "heron")
                .unwrap()
                .clone()
        };
        let list = json!({"action": "list"});
        let row = listed(tool.execute(list.clone(), &ctx).await.unwrap());
        assert_eq!(row["tools_without_effect"], missing);
        assert_explained(&row);

        allow(&["*"]);
        let row = listed(tool.execute(list, &ctx).await.unwrap());
        assert_eq!(row["tools_without_effect"], json!([]));
        assert!(row.get("tools_without_effect_note").is_none(), "{row}");
    }

    /// The agent creates a definition, changes one field of it without
    /// losing the rest, clears an optional field with null, and deletes it;
    /// each step leaves one record carrying the whole state either side.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_update_and_delete_record_the_whole_definition_either_side() {
        let (ctx, _state, storage, _) = session_ctx().await;
        let tool = AgentDefinitionTool;

        let created = tool.execute(heron(None), &ctx).await.expect("create");
        assert_eq!(created["id"], "heron");
        assert_eq!(created["scope"], "global");
        assert_eq!(created["definition"]["model_id"], CONFIGURED_MODEL);
        assert_eq!(created["definition"]["skills"], json!(["source-checking"]));
        assert!(created["definition"].get("topic_id").is_none());

        let renamed = tool
            .execute(
                json!({"action": "update", "id": "heron", "display_name": "Grey heron"}),
                &ctx,
            )
            .await
            .expect("update keeps what it is not given");
        assert_eq!(renamed["definition"]["display_name"], "Grey heron");
        assert_eq!(
            renamed["definition"]["instructions"],
            "Answer in one sentence."
        );
        assert_eq!(renamed["definition"]["model_id"], CONFIGURED_MODEL);
        assert_eq!(renamed["definition"]["skills"], json!(["source-checking"]));

        let cleared = tool
            .execute(
                json!({"action": "update", "id": "heron", "model_id": null, "skills": null}),
                &ctx,
            )
            .await
            .expect("null clears an optional field");
        assert!(cleared["definition"]["model_id"].is_null());
        assert_eq!(cleared["definition"]["skills"], json!([]));
        assert_eq!(cleared["definition"]["display_name"], "Grey heron");

        let kept_text = tool
            .execute(
                json!({"action": "update", "id": "heron", "instructions": null}),
                &ctx,
            )
            .await
            .expect_err("the instructions are never cleared by null");
        assert!(
            matches!(refused(&kept_text), ToolError::InvalidParameters { message, .. } if message.contains("instructions")),
            "{kept_text}"
        );

        let changes = definition_changes(&storage).await;
        assert_eq!(
            changes.len(),
            3,
            "create and two updates each leave one record"
        );
        assert!(changes.iter().all(|event| {
            event.metadata["action"] == "upsert_agent_definition"
                && event.metadata["source"] == NAME
                && event.entity_id == "heron@global"
        }));
        let creation = changes
            .iter()
            .find(|event| event.metadata["prior_state"].is_null())
            .expect("the creation records no prior state");
        assert_eq!(creation.metadata["new_state"]["display_name"], "Heron");
        let rename = changes
            .iter()
            .find(|event| event.metadata["prior_state"]["display_name"] == "Heron")
            .expect("the rename records the name it replaced");
        assert_eq!(rename.metadata["new_state"]["display_name"], "Grey heron");
        assert_eq!(rename.metadata["new_state"]["model_id"], CONFIGURED_MODEL);
        let clearing = changes
            .iter()
            .find(|event| event.metadata["prior_state"]["model_id"] == CONFIGURED_MODEL)
            .expect("the clearing records the model it dropped");
        assert!(clearing.metadata["new_state"]["model_id"].is_null());

        let deleted = tool
            .execute(json!({"action": "delete", "id": "heron"}), &ctx)
            .await
            .expect("delete");
        assert_eq!(deleted["id"], "heron");
        assert!(
            storage
                .list_agent_definitions(None)
                .await
                .unwrap()
                .is_empty()
        );
        let deletion = definition_changes(&storage)
            .await
            .into_iter()
            .find(|event| event.metadata["action"] == "delete_agent_definition")
            .expect("the deletion leaves a record");
        assert_eq!(
            deletion.metadata["prior_state"]["display_name"],
            "Grey heron"
        );
        assert!(deletion.metadata["new_state"].is_null());
    }

    /// The light work mark is set on create, kept by an update that does
    /// not mention it, removed by false, and never cleared by null.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_light_work_mark_is_set_kept_and_removed() {
        let (ctx, _state, _storage, _) = session_ctx().await;
        let tool = AgentDefinitionTool;

        let mut call = heron(None);
        call["light_work"] = json!(true);
        let created = tool.execute(call, &ctx).await.expect("create");
        assert_eq!(created["definition"]["light_work"], true);

        let renamed = tool
            .execute(
                json!({"action": "update", "id": "heron", "display_name": "Grey heron"}),
                &ctx,
            )
            .await
            .expect("update keeps what it is not given");
        assert_eq!(renamed["definition"]["light_work"], true);

        let refused_null = tool
            .execute(
                json!({"action": "update", "id": "heron", "light_work": null}),
                &ctx,
            )
            .await
            .expect_err("null is not a way to remove the mark");
        assert!(
            matches!(refused(&refused_null), ToolError::InvalidParameters { message, .. } if message.contains("light_work")),
            "{refused_null}"
        );

        let unmarked = tool
            .execute(
                json!({"action": "update", "id": "heron", "light_work": false}),
                &ctx,
            )
            .await
            .expect("false removes the mark");
        assert_eq!(unmarked["definition"]["light_work"], false);
    }

    /// `create` never overwrites and `update` never creates: each says which
    /// action the agent wanted, and a refused call writes and records nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_refuses_an_existing_id_and_update_refuses_a_missing_one() {
        let (ctx, _state, storage, _) = session_ctx().await;
        let tool = AgentDefinitionTool;

        let missing = tool
            .execute(
                json!({"action": "update", "id": "heron", "display_name": "Heron"}),
                &ctx,
            )
            .await
            .expect_err("nothing to update yet");
        assert!(
            matches!(refused(&missing), ToolError::InvalidParameters { message, .. } if message.contains("'create'")),
            "{missing}"
        );

        tool.execute(heron(None), &ctx).await.expect("create");
        let mut again = heron(None);
        again["instructions"] = json!("Something else entirely.");
        let duplicate = tool
            .execute(again, &ctx)
            .await
            .expect_err("a second create must not overwrite");
        assert!(
            matches!(refused(&duplicate), ToolError::InvalidParameters { message, .. } if message.contains("'update'")),
            "{duplicate}"
        );

        let stored = storage.list_agent_definitions(None).await.unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].instructions, "Answer in one sentence.");
        assert_eq!(definition_changes(&storage).await.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agent_list_dispatch_discards_only_declared_unused_arguments() {
        let (ctx, _, _, _) = session_ctx().await;
        let dispatcher =
            crate::tool::ToolDispatcher::allow_all(
                [Arc::new(AgentDefinitionTool) as Arc<dyn Tool>],
            );
        let plain = dispatcher
            .dispatch(NAME, json!({"action": "list"}), &ctx, "gateway")
            .await
            .unwrap();
        let padded = dispatcher
            .dispatch(
                NAME,
                json!({
                    "action": "list",
                    "scope": "",
                    "tool_permissions": {},
                    "id": null,
                    "output_max_retries": "",
                }),
                &ctx,
                "gateway",
            )
            .await
            .unwrap();
        assert_eq!(padded.result, plain.result);

        for params in [
            json!({"action": "list", "max_schema_retries": ""}),
            json!({"action": "update", "id": "heron", "scope": ""}),
        ] {
            assert!(
                dispatcher
                    .dispatch(NAME, params, &ctx, "gateway")
                    .await
                    .is_err()
            );
        }
    }

    /// A topic-scoped definition belongs to the calling session's topic, which
    /// the call never names; `list` shows the picker's view — the topic row
    /// hiding the global one, the shipped default offered and the curator
    /// listed but not offered.
    #[tokio::test(flavor = "multi_thread")]
    async fn topic_scope_comes_from_the_session_and_list_shows_the_pickers_view() {
        let (ctx, _state, storage, topic_id) = session_ctx().await;
        let tool = AgentDefinitionTool;

        tool.execute(heron(None), &ctx).await.expect("global heron");
        let mut local = heron(Some("topic"));
        local["display_name"] = json!("Heron (planning)");
        let created = tool.execute(local, &ctx).await.expect("topic heron");
        assert_eq!(created["scope"], "topic");
        let rows = storage
            .list_agent_definitions(Some(topic_id))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].topic_id, Some(topic_id));
        let changes = definition_changes(&storage).await;
        assert!(
            changes
                .iter()
                .any(|event| event.entity_id == format!("heron@{topic_id}")),
            "the topic row has its own audit identity"
        );

        let listed = tool
            .execute(json!({"action": "list"}), &ctx)
            .await
            .expect("list");
        let definitions = listed["definitions"].as_array().unwrap();
        let by_id = |id: &str| {
            definitions
                .iter()
                .find(|definition| definition["id"] == id)
                .unwrap_or_else(|| panic!("{id} listed"))
        };
        assert_eq!(by_id("heron")["display_name"], "Heron (planning)");
        assert_eq!(by_id("heron")["scope"], "topic");
        assert_eq!(by_id("heron")["selectable"], true);
        assert_eq!(by_id("assistant")["scope"], "built-in");
        assert_eq!(by_id("assistant")["selectable"], true);
        let curator = by_id(crate::memory::MEMORY_CURATOR_AGENT_ID);
        assert_eq!(curator["scope"], "built-in");
        assert_eq!(curator["selectable"], false);
        assert!(
            definitions
                .iter()
                .all(|definition| definition.get("topic_id").is_none())
        );

        tool.execute(
            json!({"action": "delete", "id": "heron", "scope": "topic"}),
            &ctx,
        )
        .await
        .expect("delete the topic row");
        let listed = tool
            .execute(json!({"action": "list"}), &ctx)
            .await
            .expect("list");
        let heron = listed["definitions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|definition| definition["id"] == "heron")
            .expect("the global heron shows once the topic row is gone");
        assert_eq!(heron["display_name"], "Heron");
        assert_eq!(heron["scope"], "global");

        let unknown = tool
            .execute(
                json!({"action": "delete", "id": "heron", "scope": "everywhere"}),
                &ctx,
            )
            .await
            .expect_err("a scope outside the two is refused");
        assert!(matches!(
            refused(&unknown),
            ToolError::InvalidParameters { .. }
        ));
    }

    /// Adding or removing a topic's definition changes what the agent of that
    /// name may call there, and so waits for the person's yes as an `update`
    /// of its tools does; one that leaves its tools alone asks nobody.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_definition_put_before_or_taken_from_an_agent_asks_where_its_tools_change() {
        use crate::tool::tools_question::fixture::Person;
        use swage_protocol::client::{question::QuestionSubject, resource::Resource};

        let (ctx, _state, storage, topic_id) = session_ctx().await;
        let tool = AgentDefinitionTool;
        let refusing = Person::who(false);
        let allowing = Person::who(true);
        let refused_by = ctx.clone().with_questions(Some(refusing.clone()));
        let allowed_by = ctx.with_questions(Some(allowing.clone()));
        let asked = |person: &Person| person.asked().len();
        let in_topic = async || {
            storage
                .list_agent_definitions(Some(topic_id))
                .await
                .unwrap()
                .len()
        };

        let mut general = heron(None);
        general["tool_permissions"] = json!({"allow": ["memory_read"], "deny": [], "bundles": {}});
        tool.execute(general.clone(), &refused_by).await.unwrap();
        let mut same = general;
        same["scope"] = json!("topic");
        tool.execute(same, &refused_by).await.unwrap();
        let delete = json!({"action": "delete", "id": "heron", "scope": "topic"});
        tool.execute(delete.clone(), &refused_by).await.unwrap();
        assert_eq!(asked(&refusing), 0, "its tools stayed as they were");

        tool.execute(heron(Some("topic")), &refused_by)
            .await
            .unwrap_err();
        assert_eq!((asked(&refusing), in_topic().await), (1, 0));
        tool.execute(heron(Some("topic")), &allowed_by)
            .await
            .unwrap();
        assert_eq!((asked(&allowing), in_topic().await), (1, 1));
        assert_eq!(
            allowing.asked(),
            [QuestionSubject::for_resource(&Resource::the_limits())]
        );

        // Without the topic's, the general one's shorter list holds again.
        tool.execute(delete.clone(), &refused_by).await.unwrap_err();
        assert_eq!((asked(&refusing), in_topic().await), (2, 1));
        tool.execute(delete, &allowed_by).await.unwrap();
        assert_eq!((asked(&allowing), in_topic().await), (2, 0));
        // And without that, whatever the settings grant.
        tool.execute(json!({"action": "delete", "id": "heron"}), &refused_by)
            .await
            .unwrap_err();
        assert_eq!(asked(&refusing), 3);
    }

    /// The conversations a deleted agent leaves go on with the tools the
    /// settings allow, so making it again with a list of its own changes
    /// theirs: the person is asked, or told where nothing is asked. An agent
    /// that has none, or whose tools stay as they are, is nobody's to allow.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_agent_made_again_asks_where_its_old_conversations_change_tools() {
        use crate::tool::tools_question::fixture::Person;
        use swage_protocol::client::{question::QuestionSubject, resource::Resource};

        for scope in [None, Some("topic")] {
            let (ctx, _state, storage, topic_id) = session_ctx().await;
            let tool = AgentDefinitionTool;
            let refusing = Person::who(false);
            let allowing = Person::who(true);
            let refused_by = ctx.clone().with_questions(Some(refusing.clone()));
            let allowed_by = ctx.with_questions(Some(allowing.clone()));
            let mut narrowed = heron(scope);
            narrowed["tool_permissions"] =
                json!({"allow": ["memory_read"], "deny": [], "bundles": {}});
            let there = async || {
                let topic = scope.map(|_| topic_id);
                !storage
                    .list_agent_definitions(topic)
                    .await
                    .unwrap()
                    .is_empty()
            };
            let delete = {
                let mut call = json!({"action": "delete", "id": "heron"});
                call["scope"] = json!(scope.unwrap_or("global"));
                call
            };

            tool.execute(narrowed.clone(), &refused_by).await.unwrap();
            assert!(refusing.asked().is_empty(), "nobody has talked to it yet");
            storage
                .create_session(NewSession {
                    topic_id,
                    agent_id: "heron".into(),
                    origin: SessionOrigin::Direct,
                    metadata: None,
                    active_workspace_attachment_id: None,
                })
                .await
                .unwrap();
            tool.execute(delete.clone(), &allowed_by).await.unwrap();
            assert_eq!(allowing.asked().len(), 1);

            tool.execute(narrowed.clone(), &refused_by)
                .await
                .unwrap_err();
            assert_eq!(
                refusing.asked(),
                [QuestionSubject::for_resource(&Resource::the_limits())]
            );
            assert!(!there().await);
            tool.execute(narrowed, &allowed_by).await.unwrap();
            assert_eq!(allowing.asked().len(), 2);
            assert!(there().await);

            // With no list of its own it leaves them what they have.
            tool.execute(delete, &allowed_by).await.unwrap();
            tool.execute(heron(scope), &refused_by).await.unwrap();
            assert_eq!(refusing.asked().len(), 1);
        }
    }

    /// The service's refusals reach the agent as parameter errors it can act
    /// on, and nothing is written or recorded for a refused definition.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_definition_is_a_parameter_error_and_writes_nothing() {
        let (ctx, _state, storage, _) = session_ctx().await;
        let tool = AgentDefinitionTool;

        let mut unknown_model = heron(None);
        unknown_model["model_id"] = json!("nowhere");
        let error = tool
            .execute(unknown_model, &ctx)
            .await
            .expect_err("a model outside the catalogue is refused");
        assert!(
            matches!(refused(&error), ToolError::InvalidParameters { message, .. } if message.contains(CONFIGURED_MODEL)),
            "{error}"
        );

        let mut reserved = heron(None);
        reserved["id"] = json!("gateway");
        let error = tool
            .execute(reserved, &ctx)
            .await
            .expect_err("the shipped default cannot be redefined");
        assert!(matches!(
            refused(&error),
            ToolError::InvalidParameters { .. }
        ));

        let mut approvals = heron(None);
        approvals["tool_permissions"] =
            json!({"allow": ["*"], "deny": [], "bundles": {}, "require_approval": []});
        let error = tool
            .execute(approvals, &ctx)
            .await
            .expect_err("approval requirements are configuration's");
        assert!(
            matches!(refused(&error), ToolError::InvalidParameters { message, .. } if message.contains("require_approval")),
            "{error}"
        );

        assert!(
            storage
                .list_agent_definitions(None)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(definition_changes(&storage).await.is_empty());
    }

    fn names_as_a_word(text: &str, word: &str) -> bool {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .any(|token| token == word)
    }

    /// The model picks and fills the tool from its text alone, so the
    /// description names every action and parameter, and every parameter
    /// says what it means.
    #[test]
    fn the_description_names_every_action_and_parameter_the_schema_offers() {
        let tool = AgentDefinitionTool;
        let description = tool.description();
        let schema = tool.parameters();
        let action_description = schema["properties"]["action"]["description"]
            .as_str()
            .unwrap();
        for action in ACTIONS {
            assert!(
                names_as_a_word(action_description, action),
                "the action parameter names {action}"
            );
            assert!(
                names_as_a_word(description, action),
                "the description names the action {action}"
            );
        }
        for (parameter, spec) in schema["properties"].as_object().expect("properties") {
            assert!(
                names_as_a_word(description, parameter),
                "the description names the parameter {parameter}"
            );
            assert!(
                spec["description"]
                    .as_str()
                    .is_some_and(|text| text.split_whitespace().count() >= 8),
                "the parameter {parameter} says what it means"
            );
        }
        assert_eq!(schema["properties"]["action"]["enum"], json!(ACTIONS));
        assert_eq!(schema["properties"]["scope"]["enum"], json!(SCOPES));
        assert_eq!(tool.display_hints().summary_param, Some("id"));
    }
}
