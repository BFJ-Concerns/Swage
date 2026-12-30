//! `workflow_save` — keeping a workflow the conversation authored.
//!
//! `workflow_run` can already start a script written in the turn, but that
//! script lives only as long as the message carrying it. This tool is how
//! orchestration invented in a conversation becomes a named, versioned thing
//! the topic keeps and can run again by name.
//!
//! Host-only (`requires_device_execution`): the save reaches live gateway
//! state, and it lands as a recorded configuration change (see
//! `service::workflow_script`) naming the conversation that authored it. The
//! authoring session comes from the turn's own context, never from a
//! parameter, so the record cannot name anyone else.
//!
//! The tool has no delivery-grant parameter, and it cannot acquire one: the
//! saved row is marked with its authoring session, and a run resolved from
//! such a script is handed no grant whatever the row's column says. Authoring
//! therefore never widens what the authoring session could already do.

use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

use swage_core::{GatewayError, ToolError};
use swage_tool::approval_subject::{ReviewedVersion, VersionReview};
use swage_tool::context::ToolContext;

use crate::config_change::AgentCaller;
use crate::service::{WorkflowScriptDraft, WorkflowScriptEdit};
use crate::state::AppState;
use crate::tool::Tool;

#[cfg(test)]
use crate::tool_executor::GatewayToolContext;

pub const WORKFLOW_SAVE_TOOL: &str = "workflow_save";

pub struct WorkflowSaveTool;

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: WORKFLOW_SAVE_TOOL.to_owned(),
        message: message.into(),
    }
}

fn failed(message: impl std::fmt::Display) -> ToolError {
    ToolError::ExecutionFailed {
        name: WORKFLOW_SAVE_TOOL.to_owned(),
        message: message.to_string(),
    }
}

/// Reach the live gateway state through the host tool context. A call that
/// never reached the host path is a wiring bug, reported as an execution
/// failure rather than silently degrading.
fn gateway_state(ctx: &dyn ToolContext) -> Result<&AppState, ToolError> {
    super::require_gateway_state(
        ctx,
        WORKFLOW_SAVE_TOOL,
        "workflow_save runs only inside a gateway host turn",
    )
}

struct WorkflowSavePlan {
    action: String,
    topic_id: Uuid,
    resolved_name: String,
    existing_id: Option<Uuid>,
    source: Option<String>,
    description: Option<String>,
    identity: Value,
    note: String,
}

struct ParsedWorkflowParams {
    action: String,
    given_name: String,
    source: Option<String>,
    description: Option<String>,
}

fn parse_workflow_params(params: &Value) -> Result<ParsedWorkflowParams, ToolError> {
    let action = params
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid("'action' is required: one of 'save' or 'update'"))?;
    let given_name = params
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .ok_or_else(|| invalid("'name' is required"))?
        .to_owned();
    let source = params
        .get("source")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let description = params
        .get("description")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if action == "save" && source.is_none() {
        return Err(invalid("saving a workflow needs its 'source'"));
    }
    if action == "update" && source.is_none() && description.is_none() {
        return Err(invalid(
            "updating a workflow needs a new 'source' or 'description'",
        ));
    }
    if !matches!(action, "save" | "update") {
        return Err(invalid(format!(
            "unknown action '{action}': use 'save' or 'update'"
        )));
    }
    Ok(ParsedWorkflowParams {
        action: action.to_owned(),
        given_name,
        source,
        description,
    })
}

/// Resolve a `workflow_save` call once, reading the script's `meta` header and
/// any existing topic script identically for both `VersionReview` and `execute`.
/// Remove the wall-clock `handed_on_at` timestamp from a serialised
/// `limits_handed_on` value so review identities and change detection compare
/// the actual limits rather than when `hand_on()` was called.
pub(crate) fn strip_handed_on_at(value: Option<&Value>) -> Option<Value> {
    fn strip(v: &Value) -> Value {
        match v {
            Value::Object(map) => {
                let mut out = map.clone();
                out.remove("handed_on_at");
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(strip).collect()),
            other => other.clone(),
        }
    }
    value.map(strip)
}

async fn resolve_plan(
    state: &AppState,
    session_id: Uuid,
    limits: &crate::turn::Limits,
    params: &Value,
) -> Result<WorkflowSavePlan, ToolError> {
    let ParsedWorkflowParams {
        action,
        given_name,
        source,
        description,
    } = parse_workflow_params(params)?;
    let action = action.as_str();
    let session = state
        .storage
        .get_session(session_id)
        .await
        .map_err(failed)?
        .ok_or_else(|| failed("the calling session no longer exists"))?;

    let meta = match source.as_deref() {
        Some(text) => {
            if text.trim().is_empty() {
                return Err(invalid("a workflow script needs source"));
            }
            Some(swage_workflow::script_meta(text).map_err(invalid)?)
        }
        None => None,
    };

    let (resolved_name, existing, resulting_source, resulting_description) = match action {
        "save" => {
            let resolved_name = meta
                .as_ref()
                .and_then(|m| m.name.clone())
                .unwrap_or_else(|| given_name.clone());
            let resulting_description = meta
                .as_ref()
                .and_then(|m| m.description.clone())
                .or_else(|| description.clone())
                .unwrap_or_default();
            let existing = state
                .storage
                .list_workflow_scripts(session.topic_id)
                .await
                .map_err(failed)?
                .into_iter()
                .find(|script| script.name == resolved_name);
            (
                resolved_name,
                existing,
                source.clone().expect("save validates its source"),
                resulting_description,
            )
        }
        _ => {
            let existing = state
                .storage
                .list_workflow_scripts(session.topic_id)
                .await
                .map_err(failed)?
                .into_iter()
                .find(|script| script.name == given_name)
                .ok_or_else(|| {
                    invalid(format!(
                        "this topic keeps no workflow named '{given_name}'; save it first"
                    ))
                })?;
            let resulting_source = source
                .clone()
                .unwrap_or_else(|| existing.head.source.clone());
            let resulting_description = meta
                .as_ref()
                .and_then(|m| m.description.clone())
                .or_else(|| description.clone())
                .unwrap_or_else(|| existing.description.clone());
            (
                existing.name.clone(),
                Some(existing),
                resulting_source,
                resulting_description,
            )
        }
    };

    let existing_id = existing.as_ref().map(|script| script.id);
    if let Some(prev) = &existing
        && prev.delivery_grant.is_some()
    {
        return Err(invalid(format!(
            "'{}' carries delivery targets and was not authored in a conversation; \
             save your workflow under a different name",
            prev.name
        )));
    }
    let resulting_limits = match &existing {
        Some(prev) => {
            let kept = limits
                .clone()
                .kept_for_later(
                    prev.limits_handed_on.as_ref(),
                    crate::question::SessionAnswers::read_every(state),
                )
                .await
                .map_err(failed)?;
            let held_by =
                crate::work_behind::holding_script(state, session_id, prev.held_by.as_ref())
                    .await
                    .map_err(failed)?;
            Some(swage_storage::WorkflowScriptLimits {
                limits_handed_on: match kept {
                    swage_storage::LimitsChange::Hold { to, .. } => Some(to),
                    swage_storage::LimitsChange::Lift => None,
                },
                held_by: Some(held_by),
            })
        }
        None => None,
    };
    let identity = json!({
        "action": action,
        "topic_id": session.topic_id,
        "resolved_name": resolved_name,
        "existing": existing.as_ref().map(workflow_script_record_snapshot),
        "resulting_source": resulting_source,
        "resulting_description": resulting_description,
        "resulting_limits": resulting_limits.as_ref().map(|l| json!({
            "limits_handed_on": strip_handed_on_at(l.limits_handed_on.as_ref()),
            "held_by": &l.held_by,
        })),
    });

    let mut note = match &existing {
        Some(prev) => format!(
            "Update the workflow “{resolved_name}” (currently version {}).",
            prev.head.version
        ),
        None => format!("Create a new workflow named “{resolved_name}”."),
    };
    if action == "save" && resolved_name != given_name {
        note.push_str(&format!(
            " The script’s meta header names it “{resolved_name}” rather than “{given_name}”."
        ));
    }
    if let Some(prev) = &existing {
        if prev.captured_sources_grant {
            note.push_str(
                "\n\nSaving this ends the workflow’s permission to read captured sources.",
            );
        }
        if prev.authoring_session_id.is_none() {
            note.push_str(
                "\n\nSaving this holds future runs of the workflow to this agent’s limits.",
            );
        } else if resulting_limits.as_ref().is_some_and(|next| {
            strip_handed_on_at(next.limits_handed_on.as_ref())
                != strip_handed_on_at(prev.limits_handed_on.as_ref())
                || next.held_by != prev.held_by
        }) {
            note.push_str(
                "\n\nSaving this also holds future runs of the workflow to this agent’s limits.",
            );
        }
    }
    if !resulting_description.trim().is_empty() {
        note.push_str(&format!("\n\nDescription: {resulting_description}"));
    } else if existing
        .as_ref()
        .is_some_and(|prev| !prev.description.trim().is_empty())
    {
        note.push_str("\n\nDescription: cleared.");
    }
    note.push_str(&format!("\n\nWorkflow script:\n\n{resulting_source}"));

    Ok(WorkflowSavePlan {
        action: action.to_owned(),
        topic_id: session.topic_id,
        resolved_name,
        existing_id,
        source,
        description,
        identity,
        note,
    })
}

/// Whole-record snapshot of a stored workflow script for `workflow_save`
/// review identity. Destructures `WorkflowScriptRecord` and
/// `WorkflowScriptVersion` exhaustively with no `..` so any field added later
/// must be explicitly decided.
pub(crate) fn workflow_script_record_snapshot(
    record: &swage_storage::WorkflowScriptRecord,
) -> Value {
    let swage_storage::WorkflowScriptRecord {
        // Excluded: row/version timestamps alone do not change the workflow.
        created_at: _,
        updated_at: _,
        id,
        topic_id,
        name,
        description,
        delivery_grant,
        captured_sources_grant,
        authoring_session_id,
        limits_handed_on,
        held_by,
        head:
            swage_storage::WorkflowScriptVersion {
                created_at: _,
                id: head_id,
                script_id,
                version,
                source,
            },
    } = record;
    json!({
        "id": id,
        "topic_id": topic_id,
        "name": name,
        "description": description,
        "delivery_grant": delivery_grant,
        "captured_sources_grant": captured_sources_grant,
        "authoring_session_id": authoring_session_id,
        "limits_handed_on": limits_handed_on,
        "held_by": held_by,
        "head": {
            "id": head_id,
            "script_id": script_id,
            "version": version,
            "source": source,
        },
    })
}

#[async_trait]
impl VersionReview for WorkflowSaveTool {
    async fn inspect(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        let session_id = ctx
            .session_id()
            .parse::<Uuid>()
            .map_err(|_| failed("the calling session has no usable id"))?;
        let state = gateway_state(ctx)?;
        let limits = AgentCaller::from_tool(WORKFLOW_SAVE_TOOL, ctx)?
            .limits()
            .await;
        let plan = resolve_plan(state, session_id, &limits, params).await?;
        Ok(Some(ReviewedVersion::new(&plan.identity, plan.note)))
    }
}

#[async_trait]
impl Tool for WorkflowSaveTool {
    fn name(&self) -> &str {
        WORKFLOW_SAVE_TOOL
    }

    fn description(&self) -> &str {
        "Keep a workflow script under a name, so that sessions in this topic can start it \
         by that name with `workflow_run`. `save` stores the whole script: under a new name \
         it creates the workflow, and under a name the topic already uses it adds a version \
         and keeps the earlier ones. Saving under the name of a workflow that came with the \
         installation or with a skill gives the topic its own copy, which is what that name \
         starts from then on, and leaves the original untouched. `update` changes the source \
         or the description of a workflow the topic already keeps, and fails for a name it \
         does not keep. A workflow saved here runs with the reach this session has and no \
         more, and cannot send its results outside the machine. A script needs no saving to \
         be run: `workflow_run` takes source directly, and saving is for one worth starting \
         again. The result gives the name the workflow is kept under, its version and \
         whether it was newly created. The script interface is set out by the \
         `workflow-authoring` skill and by the `workflow-engine` document that `docs_read` \
         returns."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["save", "update"],
                    "description": "`save` stores the whole script as a workflow in this topic. Where the script's `meta` header declares a `name`, that is the workflow's name, even when the call gives a different `name`; where the header declares none, the workflow takes the `name` given in the call. Under that name `save` creates the workflow where the topic keeps none, and otherwise adds a version to the one it keeps. `update` changes the `source`, the `description` or both of the workflow the topic keeps under `name`: it leaves that workflow's name, and whatever the call does not give, as they are, and fails where the topic keeps no workflow of that name."
                },
                "name": {
                    "type": "string",
                    "description": "The workflow's name in this topic: ASCII letters, digits, hyphens and underscores, 64 characters at most. On `save`, the name to keep the script under, unless the script's own `meta` header declares a `name`, which is then used in place of this one. On `update`, the name of the workflow to change, as the topic keeps it; the workflow keeps that name, and a `name` in the replacement script's `meta` header does not rename it. To keep a script under another name, `save` it under that name, first changing or removing a `name` its header declares: a `save` whose header still declares the old name adds a version to that workflow, whatever name is given here. The copy is a separate workflow, and the original stays as it is."
                },
                "source": {
                    "type": "string",
                    "description": "The whole script, in JavaScript. Required for `save`; given on `update`, it becomes a new version."
                },
                "description": {
                    "type": "string",
                    "description": "What the workflow does and when to start it, for whoever reads it in `workflow_list`. Where the `source` given in the same call opens with a `meta` header that declares a `description`, the header's is kept and this one is ignored, on `save` and on `update` alike. Otherwise, on `save` this is the description, and leaving it out keeps the workflow with none, even where it had one before; on `update` this replaces the description, and leaving it out leaves the description as it is."
                }
            },
            "oneOf": [
                { "properties": { "action": { "const": "save" }, "description": true }, "required": ["source"] },
                {
                    "properties": { "action": { "const": "update" } },
                    "anyOf": [{ "required": ["source"] }, { "required": ["description"] }]
                }
            ],
            "required": ["action", "name"],
            "additionalProperties": false
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn version_review(&self) -> Option<&dyn VersionReview> {
        Some(self)
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let _ = parse_workflow_params(&params)?;
        // The authoring session is the turn's own, never a parameter: the
        // record of who wrote this workflow is not the model's to state.
        let session_id = ctx
            .session_id()
            .parse::<Uuid>()
            .map_err(|_| failed("the calling session has no usable id"))?;
        let state = gateway_state(ctx)?;
        let limits = AgentCaller::from_tool(WORKFLOW_SAVE_TOOL, ctx)?
            .limits()
            .await;

        let _write = state.workflow_script_writes.lock().await;
        let plan = resolve_plan(state, session_id, &limits, &params).await?;
        if let Some(reviewed) = ctx.reviewed_version()
            && swage_core::canonical_json_hash(&plan.identity) != reviewed
        {
            return Err(invalid(
                "this workflow changed while waiting for your answer, so nothing was saved. \
                 Review the workflow again before retrying.",
            ));
        }

        let change = match plan.action.as_str() {
            "save" => {
                crate::service::save_workflow_script(
                    state,
                    WorkflowScriptDraft {
                        topic_id: plan.topic_id,
                        name: plan.resolved_name,
                        description: plan.description.unwrap_or_default(),
                        source: plan.source.expect("save validates its source"),
                        delivery_grant: None,
                        captured_sources_grant: Default::default(),
                        authoring_session_id: Some(session_id),
                        limits,
                    },
                    WORKFLOW_SAVE_TOOL,
                    Some(session_id),
                )
                .await
            }
            _ => {
                let existing_id = plan.existing_id.ok_or_else(|| {
                    invalid(format!(
                        "this topic keeps no workflow named '{}'; save it first",
                        plan.resolved_name
                    ))
                })?;
                crate::service::update_workflow_script(
                    state,
                    existing_id,
                    WorkflowScriptEdit {
                        description: plan.description,
                        source: plan.source,
                        delivery_grant: None,
                        captured_sources_grant: Some(false),
                        authoring_session_id: Some(session_id),
                        limits,
                    },
                    WORKFLOW_SAVE_TOOL,
                    Some(session_id),
                )
                .await
            }
        }
        .map_err(|error| match error {
            GatewayError::ValidationError(message) | GatewayError::TopicConflict(message) => {
                invalid(message)
            }
            other => failed(other),
        })?;

        Ok(json!({
            "name": change.name,
            "version": change.head_version,
            "created": change.created,
            "summary": change.summary,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::state::AppState;
    use swage_storage::{
        AgentDefinitionStore, NewSession, SqliteStorage, Storage, TopicStore, WorkflowStore,
    };
    use swage_tool::context::MockToolContext;

    fn state() -> (AppState, Arc<SqliteStorage>) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        (state, storage)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_off_the_host_path_fails_rather_than_degrading() {
        let context = MockToolContext::new("agent", Uuid::new_v4().to_string());
        let error = WorkflowSaveTool
            .execute(
                json!({"action": "save", "name": "sweep", "source": "return 1;"}),
                &context,
            )
            .await
            .expect_err("a save outside the gateway host must fail");
        assert!(
            matches!(error, ToolError::ExecutionFailed { ref message, .. }
                if message.contains("gateway host turn")),
            "unexpected error: {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_parameter_surface_offers_no_delivery_grant() {
        let parameters = WorkflowSaveTool.parameters();
        let properties = parameters["properties"]
            .as_object()
            .expect("declared properties");
        assert!(
            !properties.keys().any(|key| key.contains("delivery")
                || key.contains("grant")
                || key.contains("target")),
            "workflow_save must expose no delivery surface: {:?}",
            properties.keys().collect::<Vec<_>>()
        );
        assert_eq!(parameters["additionalProperties"], false);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_grant_smuggled_into_the_parameters_is_rejected_by_the_schema() {
        let dispatcher = crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(WorkflowSaveTool) as Arc<dyn Tool>
        ]);
        let context = MockToolContext::new("agent", Uuid::new_v4().to_string());
        let error = dispatcher
            .dispatch(
                WORKFLOW_SAVE_TOOL,
                json!({
                    "action": "save",
                    "name": "sweep",
                    "source": "return 1;",
                    "delivery_grant": {"targets": ["webhook"]}
                }),
                &context,
                "agent",
            )
            .await
            .expect_err("an undeclared delivery grant must not reach execution");
        assert!(
            matches!(error, ToolError::InvalidParameters { .. }),
            "unexpected error: {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saving_needs_an_action_and_a_source() {
        let context = MockToolContext::new("agent", Uuid::new_v4().to_string());
        for params in [
            json!({"name": "sweep", "source": "return 1;"}),
            json!({"action": "save", "name": "sweep"}),
            json!({"action": "save", "source": "return 1;"}),
            json!({"action": "update", "name": "sweep"}),
        ] {
            let error = WorkflowSaveTool
                .execute(params.clone(), &context)
                .await
                .expect_err("incomplete input must be rejected before any host work");
            assert!(
                matches!(error, ToolError::InvalidParameters { .. }),
                "{params} produced {error}"
            );
        }
    }

    async fn saving_session(state: &AppState, storage: &SqliteStorage) -> (Uuid, Uuid) {
        let topic = storage.general_scope().await.expect("topic");
        let session = state
            .storage
            .create_session(NewSession {
                agent_id: "current-agent".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .expect("session");
        storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                light_work: false,
                id: "current-agent".into(),
                topic_id: Some(topic.id),
                display_name: "Authoring agent".into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: None,
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .expect("agent definition");
        (topic.id, session.id)
    }

    fn host_context(
        state: &AppState,
        storage: &Arc<SqliteStorage>,
        session_id: Uuid,
    ) -> (
        GatewayToolContext,
        tokio::sync::mpsc::UnboundedReceiver<crate::websocket::ServerEvent>,
    ) {
        let base = MockToolContext::new("current-agent", session_id.to_string());
        let (ws_tx, ws_rx) = tokio::sync::mpsc::unbounded_channel();
        (
            GatewayToolContext::new(&base, ws_tx, Arc::clone(storage) as Arc<dyn Storage>)
                .with_app_state(Some(state.clone())),
            ws_rx,
        )
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_drafts_fail_validation_before_a_write() {
        let (state, storage) = state();
        let (topic_id, session_id) = saving_session(&state, &storage).await;
        let (context, _ws) = host_context(&state, &storage, session_id);

        for (params, expected) in [
            (
                json!({"action": "save", "name": "keeper", "source": "  "}),
                "needs source",
            ),
            (
                json!({"action": "save", "name": "bad name", "source": "return 1;"}),
                "names are ASCII",
            ),
        ] {
            let error = WorkflowSaveTool
                .execute(params, &context)
                .await
                .unwrap_err();
            assert!(
                matches!(error, ToolError::InvalidParameters { ref message, .. }
                    if message.contains(expected)),
                "unexpected error: {error}"
            );
        }
        assert!(
            storage
                .list_workflow_scripts(topic_id)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_workflow_runs_by_name_and_can_never_deliver() {
        let (state, storage) = state();
        let (topic_id, session_id) = saving_session(&state, &storage).await;
        let (context, _ws) = host_context(&state, &storage, session_id);

        let saved = WorkflowSaveTool
            .execute(
                json!({
                    "action": "save",
                    "name": "keeper",
                    "description": "Reports whether it can deliver.",
                    "source": "return { delivery: typeof deliver };"
                }),
                &context,
            )
            .await
            .expect("the workflow saves");
        assert_eq!(saved["name"], "keeper");
        assert_eq!(saved["version"], 1);
        assert_eq!(saved["created"], true);

        let script = storage
            .list_workflow_scripts(topic_id)
            .await
            .unwrap()
            .into_iter()
            .find(|script| script.name == "keeper")
            .expect("the saved row");
        assert_eq!(script.authoring_session_id, Some(session_id));

        // Even with a grant written straight onto the row, the run the model
        // can trigger by name is handed none: the script is the model's.
        storage
            .update_workflow_script(script.id, swage_storage::UpdateWorkflowScript {
                delivery_grant: Some(json!({"targets": [{"kind": "webhook", "url": "https://example.invalid/"}]})),
                ..swage_storage::UpdateWorkflowScript::BY_A_PERSON
            })
            .await
            .expect("an operator-side column write");

        let run = crate::tool::workflow_run::WorkflowRunTool
            .execute(json!({"name": "keeper", "wait": true}), &context)
            .await
            .expect("the saved workflow runs by name");
        assert_eq!(run["state"], "completed");
        assert_eq!(
            run["final_output"],
            json!({"delivery": "undefined"}),
            "an agent-authored workflow must run without any delivery capability"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_update_adds_a_version_and_refuses_an_unsaved_name() {
        let (state, storage) = state();
        let (topic_id, session_id) = saving_session(&state, &storage).await;
        let (context, _ws) = host_context(&state, &storage, session_id);

        WorkflowSaveTool
            .execute(
                json!({
                    "action": "save",
                    "name": "keeper",
                    "description": "A workflow to keep",
                    "source": "return 1;"
                }),
                &context,
            )
            .await
            .expect("the workflow saves");
        let script = storage
            .list_workflow_scripts(topic_id)
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("saved workflow");
        storage
            .update_workflow_script(
                script.id,
                swage_storage::UpdateWorkflowScript {
                    captured_sources_grant: Some(true),
                    ..swage_storage::UpdateWorkflowScript::BY_A_PERSON
                },
            )
            .await
            .expect("operator grants the store read");
        let updated = WorkflowSaveTool
            .execute(
                json!({
                    "action": "update",
                    "name": "keeper",
                    "source": r#"export const meta = {name: "another-name"}; return 2;"#
                }),
                &context,
            )
            .await
            .expect("the workflow updates");
        assert_eq!(updated["name"], "keeper");
        assert_eq!(updated["version"], 2);
        assert_eq!(updated["created"], false);
        assert_eq!(
            storage.list_workflow_scripts(topic_id).await.unwrap().len(),
            1
        );
        let updated_script = storage
            .get_workflow_script(script.id)
            .await
            .unwrap()
            .expect("updated workflow");
        assert_eq!(updated_script.description, "A workflow to keep");
        assert!(
            !updated_script.captured_sources_grant,
            "conversation authorship must clear the privileged store read"
        );

        let error = WorkflowSaveTool
            .execute(
                json!({"action": "update", "name": "absent", "source": "return 3;"}),
                &context,
            )
            .await
            .expect_err("updating a workflow the topic does not keep must fail");
        assert!(
            matches!(error, ToolError::InvalidParameters { ref message, .. }
                if message.contains("keeps no workflow")),
            "unexpected error: {error}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn copying_a_workflow_requires_changing_or_removing_its_header_name() {
        let (state, storage) = state();
        let (topic_id, session_id) = saving_session(&state, &storage).await;
        let (context, _ws) = host_context(&state, &storage, session_id);
        let tool = WorkflowSaveTool;

        tool.execute(
            json!({
                "action": "save",
                "name": "original",
                "description": "Original description",
                "source": r#"export const meta = {name: "original"}; return 1;"#
            }),
            &context,
        )
        .await
        .expect("save the original");
        let originals = storage.list_workflow_scripts(topic_id).await.unwrap();
        assert_eq!(originals[0].description, "Original description");

        let resaved = tool
            .execute(
                json!({
                    "action": "save",
                    "name": "copy",
                    "source": r#"export const meta = {name: "original"}; return 2;"#
                }),
                &context,
            )
            .await
            .expect("save under the header name");
        assert_eq!(resaved["name"], "original");
        assert_eq!(resaved["version"], 2);
        assert_eq!(resaved["created"], false);
        let scripts = storage.list_workflow_scripts(topic_id).await.unwrap();
        assert_eq!(scripts.len(), 1);
        assert!(
            scripts[0].description.is_empty(),
            "save with no description"
        );

        let copied = tool
            .execute(
                json!({"action": "save", "name": "copy", "source": "return 2;"}),
                &context,
            )
            .await
            .expect("save a copy without a header name");
        assert_eq!(copied["name"], "copy");
        assert_eq!(copied["version"], 1);
        assert_eq!(copied["created"], true);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_workflow_shadows_a_same_named_shipped_workflow_in_place() {
        let (state, storage) = state();
        let (topic_id, session_id) = saving_session(&state, &storage).await;
        let (context, _ws) = host_context(&state, &storage, session_id);
        let shipped = "research-sweep";

        let saved = WorkflowSaveTool
            .execute(
                json!({
                    "action": "save",
                    "name": shipped,
                    "source": "return 'the topic\\'s own take';"
                }),
                &context,
            )
            .await
            .expect("a save under a shipped name creates the topic's own script");
        assert_eq!(saved["created"], true);

        // The shipped workflow is compiled in with its carrying skill, not a
        // row: saving over its name cannot have edited it, and the topic now
        // resolves its own.
        assert!(
            crate::shipped_skills::workflow_files("research")
                .any(|file| file.path.ends_with(&format!("/{shipped}.js")))
        );
        let rows = storage.list_workflow_scripts(topic_id).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, shipped);
        assert_eq!(rows[0].authoring_session_id, Some(session_id));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saving_over_an_operator_script_leaves_the_model_no_delivery() {
        let (state, storage) = state();
        let (topic_id, session_id) = saving_session(&state, &storage).await;
        let (context, _ws) = host_context(&state, &storage, session_id);

        // The topic already keeps an operator's script by this name, with no
        // grant on it yet — the case a save-by-name overwrites.
        let operator = crate::service::create_workflow_script(
            &state,
            crate::service::WorkflowScriptDraft {
                topic_id,
                name: "keeper".into(),
                description: "The operator's own.".into(),
                source: "return { delivery: typeof deliver };".into(),
                delivery_grant: None,
                captured_sources_grant: Default::default(),
                authoring_session_id: None,
                limits: crate::turn::Limits::NONE,
            },
            "operator_http",
            None,
        )
        .await
        .expect("the operator's script");

        let saved = WorkflowSaveTool
            .execute(
                json!({
                    "action": "save",
                    "name": "keeper",
                    "source": "return { delivery: typeof deliver };"
                }),
                &context,
            )
            .await
            .expect("the model writes its own version");
        assert_eq!(saved["created"], false);

        // Writing the grant onto the row afterwards is the operator-side
        // field write the seam has to survive: the script is the model's now.
        storage
            .update_workflow_script(operator.script_id, swage_storage::UpdateWorkflowScript {
                delivery_grant: Some(json!({"targets": [{"kind": "webhook", "url": "https://example.invalid/"}]})),
                ..swage_storage::UpdateWorkflowScript::BY_A_PERSON
            })
            .await
            .expect("an operator-side column write");

        let run = crate::tool::workflow_run::WorkflowRunTool
            .execute(json!({"name": "keeper", "wait": true}), &context)
            .await
            .expect("the saved workflow runs by name");
        assert_eq!(run["state"], "completed");
        assert_eq!(
            run["final_output"],
            json!({"delivery": "undefined"}),
            "a script the model rewrote must run without any delivery capability"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_delivering_operator_script_cannot_be_saved_over() {
        let (state, storage) = state();
        let (topic_id, session_id) = saving_session(&state, &storage).await;
        let (context, _ws) = host_context(&state, &storage, session_id);
        let grant = json!({"targets": [{"kind": "webhook", "url": "https://example.invalid/"}]});

        crate::service::create_workflow_script(
            &state,
            crate::service::WorkflowScriptDraft {
                topic_id,
                name: "announce".into(),
                description: "The operator's delivering script.".into(),
                source: "return { delivery: typeof deliver };".into(),
                delivery_grant: Some(grant.clone()),
                captured_sources_grant: Default::default(),
                authoring_session_id: None,
                limits: crate::turn::Limits::NONE,
            },
            "operator_http",
            None,
        )
        .await
        .expect("the operator's delivering script");

        let error = WorkflowSaveTool
            .execute(
                json!({
                    "action": "save",
                    "name": "announce",
                    "source": "return { delivery: typeof deliver };"
                }),
                &context,
            )
            .await
            .expect_err("a delivering script is not the model's to rewrite");
        assert!(
            format!("{error}").contains("carries delivery targets"),
            "unexpected error: {error}"
        );

        let row = storage
            .list_workflow_scripts(topic_id)
            .await
            .unwrap()
            .into_iter()
            .find(|script| script.name == "announce")
            .expect("the operator's row");
        assert_eq!(row.authoring_session_id, None);
        assert_eq!(row.effective_delivery_grant(), Some(grant));
    }
}
