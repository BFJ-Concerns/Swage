//! Granted authoring surface for durable task definitions.
use crate::{
    state::AppState,
    tool::{
        Tool,
        tools_question::{self, DefinedTools},
    },
};

#[cfg(test)]
use crate::tool_executor::GatewayToolContext;
use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::{GatewayError, ToolError};
use swage_tool::approval_subject::{ReviewedVersion, VersionReview};
use swage_tool::context::ToolContext;

pub struct TaskDefinitionTool;
pub(crate) const NAME: &str = swage_tool::configuration::TASK_DEFINITION.kind();
fn state(ctx: &dyn ToolContext) -> Result<&AppState, ToolError> {
    super::require_gateway_state(
        ctx,
        NAME,
        "task-definition configuration runs only in a gateway host turn",
    )
}
fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: NAME.into(),
        message: message.into(),
    }
}
fn map(error: GatewayError) -> ToolError {
    match error {
        GatewayError::ValidationError(message) => invalid(message),
        other => ToolError::ExecutionFailed {
            name: NAME.into(),
            message: other.to_string(),
        },
    }
}

/// Exhaustive snapshot of the stored task definition fields an approval turns
/// on; omits only `created_at` and `updated_at` timestamps so restoring an
/// identical definition still matches while any field change invalidates it.
fn task_snapshot(def: &swage_storage::TaskDefinition) -> Value {
    let swage_storage::TaskDefinition {
        id,
        instructions,
        model_id,
        tool_permissions,
        output_schema,
        output_max_retries,
        // Timestamps do not change what the task does.
        created_at: _,
        updated_at: _,
    } = def;
    json!({
        "id": id,
        "instructions": instructions,
        "model_id": model_id,
        "tool_permissions": tool_permissions,
        "output_schema": output_schema,
        "output_max_retries": output_max_retries,
    })
}

/// What a task that exists may use once a call with `params` has replaced its
/// definition, where that is not what it may use now. A new task has no tools
/// to change, and a deleted one is no longer done by anybody.
pub(crate) async fn changed_tools(
    state: &AppState,
    params: &Value,
) -> Result<Option<DefinedTools>, ToolError> {
    let (Some("upsert"), Some(id)) = (params["action"].as_str(), params["id"].as_str()) else {
        return Ok(None);
    };
    let stored = state
        .storage
        .get_task_definition(id)
        .await
        .map_err(|error| map(error.into()))?;
    let then = tool_permissions(params);
    Ok(stored.and_then(|task| {
        if task.tool_permissions == then {
            return None;
        }
        let snapshot = json!({
            "existing": task_snapshot(&task),
            "params": params,
        });
        Some(DefinedTools::with_snapshot(
            json!({ "kind": "task", "id": id }),
            task.tool_permissions,
            then,
            snapshot,
        ))
    }))
}

/// Format every field that `params` sets or changes on a task definition,
/// with its new value, for the review note and limits-change question.
pub(crate) fn format_task_changes(
    params: &Value,
    existing: Option<&swage_storage::TaskDefinition>,
    include_tools: bool,
) -> String {
    let mut lines = Vec::new();
    let json_text =
        |value: &Value| serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    if let Some(instructions) = params.get("instructions").and_then(Value::as_str)
        && existing.is_none_or(|prev| prev.instructions != instructions)
    {
        lines.push(format!("- Instructions:\n\n{instructions}"));
    }
    let new_model = params.get("model_id").and_then(Value::as_str);
    if existing.is_none_or(|prev| prev.model_id.as_deref() != new_model) {
        match new_model {
            Some(model) => lines.push(format!("- Model: “{model}”")),
            None if existing.is_some() || params.get("model_id").is_some() => {
                lines.push("- Model: cleared (keep delegating context’s model)".to_owned());
            }
            None => {}
        }
    }
    if include_tools {
        let new_tools = tool_permissions(params);
        if existing.is_none_or(|prev| prev.tool_permissions != new_tools) {
            match new_tools {
                Some(tools) => lines.push(format!("- Tool permissions:\n\n{}", json_text(&tools))),
                None if existing.is_some() || params.get("tool_permissions").is_some() => {
                    lines.push(
                        "- Tool permissions: cleared (every tool the delegating agent has)"
                            .to_owned(),
                    );
                }
                None => {}
            }
        }
    }
    let new_schema = params
        .get("output_schema")
        .filter(|value| !value.is_null())
        .cloned();
    if existing.is_none_or(|prev| prev.output_schema != new_schema) {
        match new_schema {
            Some(schema) => lines.push(format!("- Output schema:\n\n{}", json_text(&schema))),
            None if existing.is_some() || params.get("output_schema").is_some() => {
                lines.push("- Output schema: cleared (free-form reply)".to_owned());
            }
            None => {}
        }
    }
    let new_retries = params
        .get("output_max_retries")
        .and_then(Value::as_u64)
        .and_then(|value| u32::try_from(value).ok());
    if existing.is_none_or(|prev| prev.output_max_retries != new_retries) {
        match new_retries {
            Some(n) => lines.push(format!("- Output max retries: {n}")),
            None if existing.is_some() || params.get("output_max_retries").is_some() => {
                lines.push("- Output max retries: cleared (use default)".to_owned());
            }
            None => {}
        }
    }
    lines.join("\n")
}

async fn version_identity(
    state: &AppState,
    params: &Value,
) -> Result<Option<(Value, String)>, ToolError> {
    let action = match params.get("action").and_then(Value::as_str) {
        Some(action @ ("upsert" | "delete")) => action,
        _ => return Ok(None),
    };
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("'id' is required"))?;
    let existing = state
        .storage
        .get_task_definition(id)
        .await
        .map_err(|error| map(error.into()))?;
    let identity = json!({
        "action": action,
        "id": id,
        "existing": existing.as_ref().map(task_snapshot),
        "params": params,
    });
    let mut note = match (action, existing.is_some()) {
        ("upsert", true) => format!("Replace task definition '{id}'."),
        ("upsert", false) => format!("Create task definition '{id}'."),
        ("delete", _) => format!("Delete task definition '{id}'."),
        _ => unreachable!(),
    };
    if action == "upsert" {
        let details = format_task_changes(params, existing.as_ref(), true);
        if !details.is_empty() {
            note.push_str("\n\n");
            note.push_str(&details);
        }
    }
    Ok(Some((identity, note)))
}

#[async_trait]
impl VersionReview for TaskDefinitionTool {
    async fn inspect(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        let gateway = state(ctx)?;
        Ok(version_identity(gateway, params)
            .await?
            .map(|(identity, note)| ReviewedVersion::new(&identity, note)))
    }
}

/// The tools the call gives the task, or `None` for no list of its own.
fn tool_permissions(params: &Value) -> Option<Value> {
    params
        .get("tool_permissions")
        .filter(|tools| !tools.is_null())
        .cloned()
}

#[async_trait]
impl Tool for TaskDefinitionTool {
    fn effect(&self, params: &Value) -> swage_tool::session_policy::CallEffect {
        use swage_tool::session_policy::CallEffect;
        if params.get("action").and_then(Value::as_str) == Some("list") {
            CallEffect::Observe
        } else {
            CallEffect::Act
        }
    }

    fn name(&self) -> &str {
        NAME
    }
    fn description(&self) -> &str {
        "Create, list, update, or delete durable task definitions: a named work contract — \
         instructions, a preferred model, narrowed tool grants and an output contract — that a \
         delegated child turn runs under when a delegation names it. Set `action` to `upsert` \
         (create a definition, or replace one whole: an upsert stores exactly the fields given, \
         so a field left out is cleared — restate every field that should remain), `list` (every \
         stored definition), or `delete`.\n\n\
         Reach for this when the person wants a repeatable contract for work handed to a child \
         turn, or wants one changed. A task definition has no entry in the new-session picker and \
         no name people choose; for an agent a person can pick when starting a session — with a \
         display name, a description and standing instructions of its own — use \
         `agent_definition` instead.\n\n\
         Every upsert and delete is written to the audit trail with the definition's whole state \
         before and after. Deleting is permanent (the definition can be recreated); a delegation \
         that names a deleted definition is refused. `tool_permissions` can only narrow what the \
         delegating context grants, never widen it."
    }
    fn parameters(&self) -> Value {
        let string_array = |description: &str| json!({"type":"array","items":{"type":"string"},"description":description});
        json!({
            "type":"object",
            "properties":{
                "action":{
                    "type":"string",
                    "enum":["upsert","list","delete"],
                    "description":"What to do: `upsert` stores the definition exactly as given, creating or replacing it whole; `list` returns every stored definition; `delete` removes one."
                },
                "id":{
                    "type":"string",
                    "description":"The definition's stable identifier — lowercase ASCII letters, digits and hyphens — that a delegation names to run under it. Required for upsert and delete."
                },
                "instructions":{
                    "type":"string",
                    "description":"The complete contract the child turn works to, as it will read it. Required on upsert; it replaces any stored text."
                },
                "model_id":{
                    "type":["string","null"],
                    "description":"The id of a model in the gateway's configured catalogue the child turn uses. Omit or null to keep the delegating context's model."
                },
                "tool_permissions":{
                    "type":["object","null"],
                    "description":"The allow list narrows the tools the child turn starts with to those also granted by the delegating context. A denied tool stays unavailable throughout the turn. Omitting `tool_permissions` or passing null on upsert clears the task's stored tool limits and leaves those grants unchanged.",
                    "properties":{
                        "allow":string_array("The tools the child keeps. Give exact tool names or bundle names. Only bundles in this definition's `bundles` apply here. The only wildcard is `*` on its own. It covers all granted tools."),
                        "deny":string_array("Withhold tools even when allowed. Give exact tool names, glob patterns matching tool names (`*`, `?`, `[...]`), or exact bundle names. A bundle name selects the local bundle in `bundles` if present, otherwise the bundle of that name in the configuration active when the task runs."),
                        "bundles":{
                            "type":"object",
                            "description":"Map each local bundle name to a list of literal tool names. Patterns and nested bundles do not expand here. A name shared by a tool and a bundle reaches both when listed in `allow` or `deny`. Use `{}` for no local bundles.",
                            "additionalProperties":{"type":"array","items":{"type":"string"}}
                        },
                        "require_approval":{
                            "type":"array",
                            "items":{
                                "oneOf":[
                                    {"type":"string"},
                                    {
                                        "type":"object",
                                        "properties":{
                                            "tool":{"type":"string"},
                                            "timeout":{"type":["integer","null"],"minimum":0},
                                            "timeout_policy":{"type":["string","null"],"enum":["deny","allow",null]}
                                        },
                                        "required":["tool"],
                                        "additionalProperties":false
                                    }
                                ]
                            }
                        }
                    },
                    "required":["allow","deny","bundles","require_approval"],
                    "additionalProperties":false
                },
                "output_schema":{
                    "type":["object","null"],
                    "description":"A JSON Schema the child's final reply must satisfy; a reply that does not is retried. Omit or null for a free-form reply."
                },
                "output_max_retries":{
                    "type":["integer","null"],
                    "minimum":0,
                    "maximum":u32::MAX,
                    "description":"How many times a reply failing `output_schema` is retried before the delegation fails. Omit or null for the configured default."
                }
            },
            "oneOf":[
                {"properties":{"action":{"const":"list"}}},
                {"properties":{"action":{"const":"delete"}},"required":["id"]},
                {
                    "properties":{
                        "action":{"const":"upsert"}, "model_id":true, "tool_permissions":true,
                        "output_schema":true, "output_max_retries":true
                    },
                    "required":["id","instructions"]
                }
            ],
            "required":["action"],
            "additionalProperties":false
        })
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    fn version_review(&self) -> Option<&dyn VersionReview> {
        Some(self)
    }
    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let gateway = state(ctx)?;
        let action = params
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid("'action' is required"))?;
        match action {
            "list" => gateway
                .storage
                .list_task_definitions()
                .await
                .map(|definitions| json!({"definitions":definitions}))
                .map_err(|e| ToolError::ExecutionFailed {
                    name: NAME.into(),
                    message: e.to_string(),
                }),
            "upsert" => {
                let id = params
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("'id' is required"))?
                    .to_owned();
                let instructions = params
                    .get("instructions")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("'instructions' is required"))?
                    .to_owned();
                let output_max_retries = params
                    .get("output_max_retries")
                    .filter(|value| !value.is_null())
                    .map(|value| {
                        value
                            .as_u64()
                            .and_then(|value| u32::try_from(value).ok())
                            .ok_or_else(|| {
                                invalid(format!(
                                    "'output_max_retries' must be an integer between 0 and {}",
                                    u32::MAX
                                ))
                            })
                    })
                    .transpose()?;
                let definition = swage_storage::NewTaskDefinition {
                    id,
                    instructions,
                    model_id: params
                        .get("model_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    tool_permissions: tool_permissions(&params),
                    output_schema: params
                        .get("output_schema")
                        .filter(|v| !v.is_null())
                        .cloned(),
                    output_max_retries,
                };
                crate::service::validate_task_definition(&definition).map_err(map)?;
                let asked = changed_tools(gateway, &params).await?;
                let approved = tools_question::yes_to(asked.as_ref(), NAME, &params, ctx).await?;
                let write = gateway.task_definition_writes.lock().await;
                let guard = gateway.config_updates.lock().await;
                let now = changed_tools(gateway, &params).await?;
                tools_question::still_as_asked(NAME, now.as_ref(), asked.as_ref(), &approved, ctx)?;
                if !approved.is_fresh()
                    && let Some(reviewed) = ctx.reviewed_version()
                {
                    let current = version_identity(gateway, &params)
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
                let change = crate::service::upsert_task_definition_locked(
                    gateway,
                    guard,
                    definition,
                    NAME,
                    ctx.session_id().parse().ok(),
                )
                .await
                .map_err(map)?;
                drop(write);
                tools_question::tell(gateway, ctx, notice).await;
                Ok(json!({"id":change.id,"summary":change.summary}))
            }
            "delete" => {
                let asked = changed_tools(gateway, &params).await?;
                let approved = tools_question::yes_to(asked.as_ref(), NAME, &params, ctx).await?;
                let write = gateway.task_definition_writes.lock().await;
                let guard = gateway.config_updates.lock().await;
                let now = changed_tools(gateway, &params).await?;
                tools_question::still_as_asked(NAME, now.as_ref(), asked.as_ref(), &approved, ctx)?;
                if !approved.is_fresh()
                    && let Some(reviewed) = ctx.reviewed_version()
                {
                    let current = version_identity(gateway, &params)
                        .await?
                        .map(|(identity, _)| swage_core::canonical_json_hash(&identity));
                    if current.as_deref() != Some(reviewed.as_str()) {
                        return Err(invalid(
                            "another change to this definition was saved meanwhile, so nothing was done",
                        ));
                    }
                }
                let id = params
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| invalid("'id' is required"))?;
                let deleted = crate::service::delete_task_definition_locked(
                    gateway,
                    guard,
                    id,
                    NAME,
                    ctx.session_id().parse().ok(),
                )
                .await
                .map(|v| json!({"id":v.id,"summary":v.summary}))
                .map_err(map);
                drop(write);
                deleted
            }
            other => Err(invalid(format!("unknown action '{other}'"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_protocol::client::{question::QuestionSubject, resource::Resource};
    use swage_provider::LlmProvider;
    use swage_storage::{AuditStore, SqliteStorage, TaskDefinitionStore, TopicStore};
    use swage_tool::context::MockToolContext;
    use tokio::sync::mpsc;

    use super::*;
    use crate::test_support::MockProvider;
    use crate::tool::tools_question::fixture::Person;

    fn context() -> (GatewayToolContext, Arc<SqliteStorage>) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let provider = Arc::new(MockProvider::new(vec![]));
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            provider as Arc<dyn LlmProvider>,
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let base = MockToolContext::new("author", "not-a-session");
        let (ws_tx, _ws_rx) = mpsc::unbounded_channel();
        let context = GatewayToolContext::new(
            &base,
            ws_tx,
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
        )
        .with_app_state(Some(state));
        (context, storage)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn tool_validates_and_audits_whole_definition_mutations() {
        let (context, storage) = context();
        let tool = TaskDefinitionTool;

        let invalid = tool
            .execute(
                json!({"action":"upsert","id":"Bad Id","instructions":"Contract."}),
                &context,
            )
            .await
            .expect_err("invalid identifiers must be rejected");
        assert!(matches!(invalid, ToolError::InvalidParameters { .. }));
        assert!(storage.list_task_definitions().await.unwrap().is_empty());

        let invalid = tool
            .execute(
                json!({
                    "action":"upsert",
                    "id":"review",
                    "instructions":"Contract.",
                    "output_max_retries":u64::from(u32::MAX) + 1
                }),
                &context,
            )
            .await
            .expect_err("retry counts above the durable contract must be rejected");
        assert!(matches!(invalid, ToolError::InvalidParameters { .. }));
        assert!(storage.list_task_definitions().await.unwrap().is_empty());
        assert!(storage.list_audit_events().await.unwrap().is_empty());

        tool.execute(
            json!({
                "action":"upsert",
                "id":"review",
                "instructions":"First contract.",
                "model_id":"gpt-5.6",
                "tool_permissions":{
                    "allow":["file_read"],
                    "deny":[],
                    "bundles":{},
                    "require_approval":[]
                },
                "output_schema":{"type":"object"},
                "output_max_retries":2
            }),
            &context,
        )
        .await
        .expect("create");

        // Leaving the tools out clears the task's list, which is the
        // person's to allow; its other fields are not.
        let refusing = Person::who(false);
        let refused_by = context.clone().with_questions(Some(refusing.clone()));
        let reworded = json!({
            "action":"upsert",
            "id":"review",
            "instructions":"First contract.",
            "model_id":"gpt-5.6",
            "tool_permissions":{
                "allow":["file_read"],
                "deny":[],
                "bundles":{},
                "require_approval":[]
            },
            "output_schema":{"type":"object"},
            "output_max_retries":2
        });
        tool.execute(reworded, &refused_by)
            .await
            .expect("its tools stay as they are");
        assert!(refusing.asked().is_empty());
        let edited = json!({
            "action":"upsert",
            "id":"review",
            "instructions":"Edited contract."
        });
        tool.execute(edited.clone(), &refused_by)
            .await
            .expect_err("the person said no");
        assert_eq!(
            refusing.asked(),
            [QuestionSubject::for_resource(&Resource::the_limits())]
        );
        let kept = storage
            .get_task_definition("review")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kept.instructions, "First contract.");
        assert!(kept.tool_permissions.is_some());
        let allowed_by = context.clone().with_questions(Some(Person::who(true)));
        tool.execute(edited, &allowed_by).await.expect("update");

        let listed = tool
            .execute(json!({"action":"list"}), &context)
            .await
            .expect("list");
        assert_eq!(listed["definitions"][0]["instructions"], "Edited contract.");
        let changes: Vec<_> = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.entity_kind == "task_definition")
            .collect();
        assert_eq!(changes.len(), 3);
        let edited = changes
            .iter()
            .find(|event| event.metadata["new_state"]["instructions"] == "Edited contract.")
            .expect("update audit");
        assert_eq!(
            edited.metadata["new_state"]["instructions"],
            "Edited contract."
        );
        assert_eq!(edited.metadata["prior_state"]["model_id"], "gpt-5.6");
        assert_eq!(
            edited.metadata["prior_state"]["tool_permissions"],
            json!({
                "allow":["file_read"],
                "deny":[],
                "bundles":{},
                "require_approval":[]
            })
        );
        assert_eq!(
            edited.metadata["prior_state"]["output_schema"],
            json!({"type":"object"})
        );
        assert_eq!(edited.metadata["prior_state"]["output_max_retries"], 2);
        assert_eq!(edited.metadata["new_state"]["model_id"], Value::Null);
        assert_eq!(
            edited.metadata["new_state"]["tool_permissions"],
            Value::Null
        );
        assert_eq!(edited.metadata["new_state"]["output_schema"], Value::Null);
        assert_eq!(
            edited.metadata["new_state"]["output_max_retries"],
            Value::Null
        );

        tool.execute(json!({"action":"delete","id":"review"}), &context)
            .await
            .expect("delete");
        assert!(
            storage
                .get_task_definition("review")
                .await
                .unwrap()
                .is_none()
        );
        let deleted = storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .find(|event| event.metadata["action"] == "delete_task_definition")
            .expect("delete audit");
        assert_eq!(
            deleted.metadata["prior_state"]["instructions"],
            "Edited contract."
        );
        assert_eq!(
            deleted.metadata["prior_state"]["tool_permissions"],
            Value::Null
        );
        assert_eq!(
            deleted.metadata["prior_state"]["output_schema"],
            Value::Null
        );
        assert_eq!(
            deleted.metadata["prior_state"]["output_max_retries"],
            Value::Null
        );
        assert!(deleted.metadata["new_state"].is_null());
    }
}
