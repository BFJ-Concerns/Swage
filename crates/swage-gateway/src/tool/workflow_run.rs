use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_protocol::client::workflow::WorkflowBudget;
use swage_tool::approval_subject::{ReviewedVersion, VersionReview};
use swage_tool::context::ToolContext;
use uuid::Uuid;

use crate::{
    config_change::AgentCaller,
    tool::Tool,
    tool::workflow_list::{workflow_catalogue_error_summary, workflows_for_session},
    workflow::{GatewayWorkflowLauncher, WorkflowLauncher},
};

#[cfg(test)]
use crate::tool_executor::GatewayToolContext;

pub struct WorkflowRunTool;

fn append_workflow_inputs(note: &mut String, args: &Value, budget: Option<&WorkflowBudget>) {
    if !args.is_null() {
        let formatted = serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
        note.push_str(&format!("\n\nArguments:\n\n{formatted}"));
    }
    if let Some(budget) = budget
        && let Ok(formatted) = serde_json::to_string_pretty(budget)
    {
        note.push_str(&format!("\n\nBudget:\n\n{formatted}"));
    }
}

async fn append_workflow_grants(
    state: &crate::state::AppState,
    note: &mut String,
    script: &crate::workflow::resolution::EffectiveWorkflow,
) {
    let mut destinations = Vec::new();
    if let Some(targets) = script.delivery_grant.as_ref().and_then(Value::as_array) {
        for target in targets {
            let label = match target.get("kind").and_then(Value::as_str) {
                Some("webhook") => {
                    let origin = target
                        .get("url")
                        .and_then(Value::as_str)
                        .and_then(|url| reqwest::Url::parse(url).ok())
                        .map(|parsed| parsed.origin().ascii_serialization())
                        .unwrap_or_else(|| "unreadable address".to_owned());
                    match target.get("name").and_then(Value::as_str) {
                        Some(name) => format!("Webhook “{name}” ({origin})"),
                        None => format!("Webhook ({origin})"),
                    }
                }
                Some("surface") => {
                    let surface_label = match target
                        .get("surface_id")
                        .and_then(Value::as_str)
                        .and_then(|id| Uuid::parse_str(id).ok())
                    {
                        Some(id) => match state.storage.get_page(id).await.ok().flatten() {
                            Some(surface) => format!("Surface “{}” ({id})", surface.title),
                            None => format!("Surface {id}"),
                        },
                        None => "Surface".to_owned(),
                    };
                    match target.get("name").and_then(Value::as_str) {
                        Some(name) => format!("{surface_label} as “{name}”"),
                        None => surface_label,
                    }
                }
                Some(other) => match target.get("name").and_then(Value::as_str) {
                    Some(name) => format!("{other} “{name}”"),
                    None => other.to_owned(),
                },
                None => target.to_string(),
            };
            destinations.push(format!("- {label}"));
        }
    }
    if destinations.is_empty() {
        note.push_str("\n\nMay send results to: Swage only (no external delivery grants).");
    } else {
        note.push_str(&format!(
            "\n\nMay send results to:\n\n{}",
            destinations.join("\n")
        ));
    }
    if script.captured_sources_grant {
        note.push_str("\n\nMay read captured sources from this topic.");
    }
    if let Some(skill) = &script.carrying_skill {
        note.push_str(&format!("\n\nCarried by skill: “{skill}”."));
    }
    if let Some(task) = &script.task {
        note.push_str(&format!("\n\nRuns under task: “{task}”."));
    }
}

#[async_trait]
impl VersionReview for WorkflowRunTool {
    async fn inspect(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty());
        let source = params
            .get("source")
            .and_then(Value::as_str)
            .filter(|source| !source.trim().is_empty());
        if name.is_some() && source.is_some() {
            return Err(ToolError::InvalidParameters {
                name: self.name().into(),
                message: "provide either `name` or `source`, not both".into(),
            });
        }
        let args = params.get("args").cloned().unwrap_or(Value::Null);
        let budget = params
            .get("budget")
            .cloned()
            .map(serde_json::from_value::<WorkflowBudget>)
            .transpose()
            .map_err(|error| ToolError::InvalidParameters {
                name: self.name().into(),
                message: error.to_string(),
            })?;
        if let Some(source) = source {
            let identity = crate::workflow::resolution::EffectiveWorkflow::inline_run_identity(
                source,
                &args,
                budget.as_ref(),
            );
            let mut note = format!("Inline workflow script:\n\n{source}");
            append_workflow_inputs(&mut note, &args, budget.as_ref());
            return Ok(Some(ReviewedVersion::new(&identity, note)));
        }
        let Some(name) = name else {
            return Ok(None);
        };
        let session_id =
            Uuid::parse_str(ctx.session_id()).map_err(|error| ToolError::InvalidParameters {
                name: self.name().into(),
                message: error.to_string(),
            })?;
        let gateway = super::require_gateway_context(
            ctx,
            self.name(),
            "workflow_run requires gateway execution",
        )?;
        let state = gateway
            .app_state()
            .ok_or_else(|| ToolError::ExecutionFailed {
                name: self.name().into(),
                message: "workflow gateway state is unavailable".into(),
            })?;
        let session = state
            .storage
            .get_session(session_id)
            .await
            .map_err(|error| ToolError::ExecutionFailed {
                name: self.name().into(),
                message: error.to_string(),
            })?
            .ok_or_else(|| ToolError::ExecutionFailed {
                name: self.name().into(),
                message: format!("session {session_id} was not found"),
            })?;
        let skills = crate::skill::discover_available_for_session(state, session_id)
            .await
            .map_err(|error| ToolError::ExecutionFailed {
                name: self.name().into(),
                message: error.to_string(),
            })?;
        let script = crate::workflow::resolution::resolve_workflow_by_name(
            state,
            session.topic_id,
            name,
            &skills,
        )
        .await
        .map_err(|error| ToolError::ExecutionFailed {
            name: self.name().into(),
            message: error.to_string(),
        })?;
        let Some(script) = script else {
            let catalogue =
                workflows_for_session(state, session_id)
                    .await
                    .map_err(|listing_error| ToolError::ExecutionFailed {
                        name: self.name().into(),
                        message: format!(
                            "workflow script {name:?} was not found; additionally failed to list available workflows: {listing_error}"
                        ),
                    })?;
            return Err(ToolError::ExecutionFailed {
                name: self.name().into(),
                message: workflow_catalogue_error_summary(
                    name,
                    &catalogue,
                    swage_agent::agent::MAX_MODEL_TOOL_ERROR_DETAIL_CHARS,
                ),
            });
        };
        let identity = script.reviewed_run_identity(&args, budget.as_ref());
        let mut note = format!("Workflow “{name}”:\n\n{}", script.source);
        append_workflow_grants(state, &mut note, &script).await;
        append_workflow_inputs(&mut note, &args, budget.as_ref());
        Ok(Some(ReviewedVersion::new(&identity, note)))
    }
}

#[async_trait]
impl Tool for WorkflowRunTool {
    fn version_review(&self) -> Option<&dyn VersionReview> {
        Some(self)
    }

    fn name(&self) -> &str {
        "workflow_run"
    }
    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("name"),
        }
    }

    fn description(&self) -> &str {
        "Start a workflow run. A workflow is a script that carries out a job as many agent \
         calls, each one recorded, so that an interrupted run carries on from where it \
         stopped. Where an available workflow already does what is being asked for, start \
         it instead of carrying the work out by hand in the conversation.\n\n\
         Give either `name`, for a workflow this session can already see, or `source`, for \
         a script written in this session, which runs without being saved, can reach no \
         further than this session can, and delivers nothing outside the run. \
         `workflow_list` lists the names. Where it is not among your tools, name \
         `tool:workflow_list` in the `needs` of a call that takes it, such as one of \
         `shell`, and then call it.\n\n\
         The call returns the run's `id`, `state` and `view_url` (its page) as soon as it \
         starts. If this turn needs the result, set `wait` true: it then returns when the \
         run first leaves `running`, or after ten minutes with the run going on. \
         `completed` has the script's return value in `final_output`. `parked` means the \
         run is waiting, and `workflow_run_status` says for what. A later ending, a \
         failure included, reaches this conversation like a delegated result, without \
         starting a turn, so do not poll for it. Stopping your reply does not stop the \
         run. When the person asks to stop it, `workflow` does, which you can have in the \
         same way as `workflow_list`.\n\n\
         Before you write a script, read `workflow-engine` with `docs_read`: it sets out \
         the script's interface. `model_list` gives the model ids and effort levels its \
         calls can name."
    }
    fn execution_outcome(
        &self,
        result: &Value,
    ) -> swage_protocol::client::conversation::ToolExecution {
        use swage_protocol::client::conversation::{
            ToolCompletion, ToolExecution, ToolExecutionStage, ToolOutcome,
        };

        match result["state"].as_str() {
            Some("failed") => ToolExecution::failed(),
            Some("cancelled") => ToolExecution {
                outcome: ToolOutcome::Cancelled,
                stage: ToolExecutionStage::Finished,
                completion: ToolCompletion::Confirmed,
            },
            Some("interrupted") => ToolExecution {
                outcome: ToolOutcome::Failed,
                stage: ToolExecutionStage::Started,
                completion: ToolCompletion::Unknown,
            },
            _ => ToolExecution::succeeded(),
        }
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "description": "Which workflow to start, what to hand it, and whether to wait for it.",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "The name of an available workflow, in place of `source`."
                },
                "source": {
                    "type": "string",
                    "description": "The JavaScript source of a workflow to run once, unsaved."
                },
                "args": {
                    "description": "The JSON value the script reads as `args`, in the shape the workflow asks for."
                },
                "budget": {
                    "type": "object",
                    "description": "Limits on the run. Each is optional.",
                    "properties": {
                        "max_agent_calls": {"type": "integer", "description": "Most agent calls the run may make."},
                        "max_total_tokens": {"type": "integer", "description": "Most tokens the run's agent calls may use between them."},
                        "reserved_closing_tokens": {"type": "integer", "description": "Tokens kept back from the run's ordinary work and released to it when it winds down."},
                        "max_concurrent_agent_calls": {"type": "integer", "description": "Most agent calls in flight at once."}
                    }
                },
                "wait": {
                    "type": "boolean",
                    "default": false,
                    "description": "True waits until the run first leaves `running`, for at most ten minutes. Left out or false, the call returns as the run starts."
                }
            },
            "additionalProperties": false
        })
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        for key in ["name", "source"] {
            if params.get(key).is_some_and(|value| {
                !value.is_null() && value.as_str().is_none_or(|text| text.trim().is_empty())
            }) {
                return Err(ToolError::InvalidParameters {
                    name: self.name().into(),
                    message: format!("{key} must be a non-empty string"),
                });
            }
        }
        let name = params.get("name").and_then(Value::as_str);
        let source = params.get("source").and_then(Value::as_str);
        if matches!((name, source), (Some(_), Some(_)) | (None, None)) {
            return Err(ToolError::InvalidParameters {
                name: self.name().into(),
                message: "provide exactly one of name or source".into(),
            });
        }
        Ok(())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        self.validate_call(&params)?;
        let name = params.get("name").and_then(Value::as_str);
        let source = params.get("source").and_then(Value::as_str);
        let args = params.get("args").cloned().unwrap_or(Value::Null);
        let budget = params
            .get("budget")
            .cloned()
            .map(serde_json::from_value::<WorkflowBudget>)
            .transpose()
            .map_err(|error| ToolError::InvalidParameters {
                name: self.name().into(),
                message: error.to_string(),
            })?;
        let wait = params.get("wait").and_then(Value::as_bool).unwrap_or(false);
        let session_id =
            Uuid::parse_str(ctx.session_id()).map_err(|error| ToolError::InvalidParameters {
                name: self.name().into(),
                message: error.to_string(),
            })?;
        let gateway = super::require_gateway_context(
            ctx,
            self.name(),
            "workflow_run requires gateway execution",
        )?;
        let state = gateway
            .app_state()
            .ok_or_else(|| ToolError::ExecutionFailed {
                name: self.name().into(),
                message: "workflow gateway state is unavailable".into(),
            })?;
        let limits = AgentCaller::from_tool("workflow_run", ctx)?.limits().await;
        let launcher = GatewayWorkflowLauncher::new(state.clone())
            .called_by(ctx)
            .within(limits);
        let reviewed = ctx.reviewed_version();
        let result = match (name, source) {
            (Some(name), None) => {
                launcher
                    .start_by_name_expecting(
                        session_id,
                        name,
                        args,
                        budget,
                        wait,
                        reviewed.as_deref(),
                    )
                    .await
            }
            (None, Some(source)) => {
                if let Some(expected) = reviewed.as_deref() {
                    let identity =
                        crate::workflow::resolution::EffectiveWorkflow::inline_run_identity(
                            source,
                            &args,
                            budget.as_ref(),
                        );
                    if swage_core::canonical_json_hash(&identity) != expected {
                        return Err(ToolError::ExecutionFailed {
                            name: self.name().into(),
                            message: "the inline workflow script changed while waiting for your \
                                      answer, so nothing was started. Review it again before \
                                      retrying."
                                .into(),
                        });
                    }
                }
                launcher
                    .start_inline(session_id, source, args, budget, wait)
                    .await
            }
            _ => unreachable!("name/source validation is exhaustive"),
        };
        match result {
            Ok(value) => Ok(value),
            Err(message)
                if name.is_some_and(|name| {
                    message == format!("workflow script {name:?} was not found")
                }) =>
            {
                let catalogue = workflows_for_session(state, session_id).await.map_err(|listing_error| ToolError::ExecutionFailed {
                    name: self.name().into(),
                    message: format!("{message}; additionally failed to list available workflows: {listing_error}"),
                })?;
                Err(ToolError::ExecutionFailed {
                    name: self.name().into(),
                    message: workflow_catalogue_error_summary(
                        name.expect("not-found enrichment requires a named workflow"),
                        &catalogue,
                        swage_agent::agent::MAX_MODEL_TOOL_ERROR_DETAIL_CHARS,
                    ),
                })
            }
            Err(message) => Err(ToolError::ExecutionFailed {
                name: self.name().into(),
                message,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn declared_headline_renders_the_call_argument() {
        let tool = WorkflowRunTool;
        assert_eq!(
            swage_tool::tool::display_summary(
                &tool.display_hints(),
                &json!({"name": "research-sweep", "args": {"query": "example"}})
            )
            .as_deref(),
            Some("research-sweep")
        );
    }

    use std::sync::Arc;

    use super::*;
    use crate::state::AppState;
    use sha2::{Digest, Sha256};
    use swage_core::{CompletionRequest, ToolError};
    use swage_provider::{LlmProvider, ProviderConfig, openai::OpenAiProvider};
    use swage_storage::{
        NewSession, SessionStore, SqliteStorage, Storage, TopicStore, WorkflowStore,
    };
    use swage_tool::context::MockToolContext;

    #[test]
    fn cancelled_and_interrupted_runs_are_not_successful_calls() {
        use swage_protocol::client::conversation::{ToolCompletion, ToolOutcome};

        let cancelled = WorkflowRunTool.execution_outcome(&json!({"state": "cancelled"}));
        assert_eq!(cancelled.outcome, ToolOutcome::Cancelled);
        assert_eq!(cancelled.completion, ToolCompletion::Confirmed);

        let interrupted = WorkflowRunTool.execution_outcome(&json!({"state": "interrupted"}));
        assert_eq!(interrupted.outcome, ToolOutcome::Failed);
        assert_eq!(interrupted.completion, ToolCompletion::Unknown);
    }

    #[tokio::test]
    async fn dispatcher_returns_actionable_error_for_ambiguous_workflow_input() {
        let dispatcher =
            crate::tool::ToolDispatcher::allow_all(
                vec![Arc::new(WorkflowRunTool) as Arc<dyn Tool>],
            );
        let root = tempfile::tempdir().unwrap();
        let mut context = MockToolContext::new("agent", Uuid::new_v4().to_string());
        context.working_directory = root.path().to_path_buf();

        for approved in [false, true] {
            for params in [json!({}), json!({"name": "saved", "source": "return null"})] {
                let result = if approved {
                    dispatcher
                        .dispatch_approved("workflow_run", params, &context, "agent")
                        .await
                } else {
                    dispatcher
                        .dispatch("workflow_run", params, &context, "agent")
                        .await
                };
                let error =
                    result.expect_err("ambiguous input should be refused through the dispatcher");
                assert_eq!(
                    error.execution(),
                    swage_protocol::client::conversation::ToolExecution::refused()
                );
                assert!(
                    swage_agent::agent::format_tool_error_for_model(&error)
                        .contains("provide exactly one of name or source")
                );
                assert!(
                    matches!(
                        error,
                        ToolError::InvalidParameters { ref message, .. }
                            if message == "provide exactly one of name or source"
                    ),
                    "unexpected dispatcher error: {error}"
                );
            }
        }

        for params in [json!({"name": "saved"}), json!({"source": "return null"})] {
            let error = dispatcher
                .dispatch("workflow_run", params, &context, "agent")
                .await
                .expect_err("one workflow input should pass schema validation and reach execution");
            assert!(
                error
                    .to_string()
                    .contains("workflow_run requires gateway execution"),
                "one workflow input did not reach execution: {error}"
            );
        }
    }

    #[test]
    fn provider_projection_describes_the_workflow_input_choice() {
        let dispatcher =
            crate::tool::ToolDispatcher::allow_all(
                vec![Arc::new(WorkflowRunTool) as Arc<dyn Tool>],
            );
        let provider =
            OpenAiProvider::from_config(ProviderConfig::new("key", "model", "http://localhost"));
        let snapshot = provider.provider_request_snapshot(
            &CompletionRequest {
                messages: vec![],
                model: None,
                effort: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: dispatcher.tool_definitions(),
            },
            false,
        );
        let schema = &snapshot["body"]["tools"][0]["function"]["parameters"];

        assert_eq!(
            schema["description"],
            WorkflowRunTool.parameters()["description"]
        );
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["properties"]["name"]["type"], "string");
        assert_eq!(schema["properties"]["source"]["type"], "string");
        assert!(schema.get("oneOf").is_none());
        assert!(schema.get("not").is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn inline_source_runs_with_session_bounds_without_delivery_and_is_inspectable() {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let session = storage
            .create_session_with_dispatch_bounds(
                NewSession {
                    agent_id: "current-agent".into(),
                    ..swage_storage::fixtures::new_session(topic.id)
                },
                swage_storage::SessionDispatchBounds {
                    agent_ids: vec!["ancestor-agent".into()],
                    task_definition_ids: vec!["ancestor-task".into()],
                    ..Default::default()
                },
            )
            .await
            .expect("session");
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let base = MockToolContext::new("current-agent", session.id.to_string());
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let context =
            GatewayToolContext::new(&base, ws_tx, Arc::clone(&storage) as Arc<dyn Storage>)
                .with_app_state(Some(state.clone()));
        let source = "return { answer: 42, delivery: typeof deliver };";

        let result = WorkflowRunTool
            .execute(json!({"source": source, "wait": true}), &context)
            .await
            .expect("inline workflow completes");
        let run_id: Uuid = serde_json::from_value(result["id"].clone()).expect("run id");
        assert_eq!(result["state"], "completed");
        assert_eq!(
            result["final_output"],
            json!({"answer": 42, "delivery": "undefined"})
        );
        assert_eq!(result["source"], source);

        let record = storage
            .get_workflow_run(run_id)
            .await
            .expect("run query")
            .expect("run record");
        assert_eq!(
            record.dispatch_bound_agent_ids,
            vec!["ancestor-agent", "current-agent"]
        );
        assert_eq!(
            record.dispatch_bound_task_definition_ids,
            vec!["ancestor-task"]
        );
        assert_eq!(record.source.as_deref(), Some(source));
        let expected_hash = Sha256::digest(source.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(record.source_hash, expected_hash);
        assert_eq!(result["source_hash"], expected_hash);

        let crate::error::Json(detail) = crate::workflow::get_run(
            axum::extract::State(state.clone()),
            crate::error::Path(run_id),
        )
        .await
        .expect("run detail");
        assert_eq!(detail.run.source.as_deref(), Some(source));
        assert_eq!(detail.run.source_hash, expected_hash);

        let crate::error::Json(list) = crate::workflow::list_runs(
            axum::extract::State(state),
            crate::error::Path(topic.id),
            axum::extract::Query(crate::workflow::WorkflowRunListQuery::default()),
        )
        .await
        .expect("list runs");
        let listed = list
            .runs
            .iter()
            .find(|run| run.id == run_id)
            .expect("listed run");
        assert_eq!(listed.source.as_deref(), Some(source));
        assert_eq!(listed.source_hash, expected_hash);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_named_workflow_error_lists_the_effective_catalogue() {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        storage
            .create_workflow_script(swage_storage::NewWorkflowScript {
                topic_id: topic.id,
                name: "operator-report".into(),
                description: "Produce an operator report.".into(),
                source: "return {};".into(),
                delivery_grant: None,
                captured_sources_grant: Default::default(),
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("saved workflow");
        let session = storage
            .create_session(NewSession {
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .expect("session");
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state.skill_switches.switch_on_unrecorded(&[
            "assembly",
            "commission",
            "maestro",
            "shakedown",
        ]);
        let base = MockToolContext::new("current-agent", session.id.to_string());
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let context =
            GatewayToolContext::new(&base, ws_tx, Arc::clone(&storage) as Arc<dyn Storage>)
                .with_app_state(Some(state));

        let error = WorkflowRunTool
            .execute(json!({"name": "not-a-workflow"}), &context)
            .await
            .expect_err("unknown name should fail");
        let model_visible = swage_agent::agent::format_tool_error_for_model(&error);
        assert!(
            matches!(error, ToolError::ExecutionFailed { .. }),
            "unknown name should be an execution failure: {error}"
        );
        assert!(model_visible.contains("not-a-workflow"));
        assert!(model_visible.contains("15 workflows are available"));
        assert!(model_visible.contains("`workflow_list`"));
        assert!(model_visible.contains("Showing "));
        assert!(model_visible.contains(" of 15 names"));
        // The preview is character-bounded and alphabetical: the first
        // carried name always fits, so it is the one that proves names reach
        // the model at all.
        assert!(model_visible.contains("blind-rederivation"));
        assert!(
            !model_visible.contains("..."),
            "the production error must reach the model without silent truncation: {model_visible}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn version_review_fails_when_named_workflow_is_absent() {
        let root = tempfile::tempdir().expect("test root");
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .expect("session");
        let config = swage_config::ResolvedConfig::default();
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let base = MockToolContext::new("current-agent", session.id.to_string());
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let context =
            GatewayToolContext::new(&base, ws_tx, Arc::clone(&storage) as Arc<dyn Storage>)
                .with_app_state(Some(state));

        let err = match WorkflowRunTool
            .inspect(&json!({"name": "created-later"}), &context)
            .await
        {
            Ok(_) => panic!(
                "absent named workflow must fail version inspection rather than return Ok(None)"
            ),
            Err(err) => err,
        };
        assert!(matches!(err, ToolError::ExecutionFailed { .. }), "{err}");

        // Once saved under that name, inspection succeeds and binds the script.
        let source = r#"export const meta = { name: "created-later" }; return 42;"#;
        storage
            .create_workflow_script(swage_storage::NewWorkflowScript {
                topic_id: topic.id,
                name: "created-later".into(),
                description: "Created later".into(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: Default::default(),
                authoring_session_id: Some(session.id),
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .expect("save workflow");
        let reviewed = WorkflowRunTool
            .inspect(&json!({"name": "created-later"}), &context)
            .await
            .expect("inspect should succeed once saved");
        assert!(
            reviewed.is_some(),
            "named workflow must produce a ReviewedVersion"
        );
    }
}

#[cfg(test)]
mod run_page_tests {
    use super::*;
    use crate::{state::AppState, tool_executor::GatewayToolContext};
    use std::sync::Arc;
    use swage_storage::{SessionStore, SqliteStorage, Storage, TopicStore, WorkflowStore};
    use swage_tool::context::MockToolContext;

    #[tokio::test(flavor = "multi_thread")]
    async fn inline_run_result_and_detail_keep_the_view_address_name_origin_and_wake() {
        let root = tempfile::tempdir().expect("test root");
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let session = storage
            .create_session(swage_storage::fixtures::new_session(topic.id))
            .await
            .expect("session");
        let config = swage_config::ResolvedConfig::default();
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let base = MockToolContext::new("current-agent", session.id.to_string());
        let (ws_tx, _ws_rx) = tokio::sync::mpsc::unbounded_channel();
        let context =
            GatewayToolContext::new(&base, ws_tx, Arc::clone(&storage) as Arc<dyn Storage>)
                .with_app_state(Some(state.clone()));
        let result = WorkflowRunTool.execute(json!({"source": r#"export const meta = { name: "three-whys" }; await wait({timerMs: 600000}); return 1;"#}), &context).await.expect("launch");
        let id: Uuid = serde_json::from_value(result["id"].clone()).expect("id");
        // Wait for the host's durable timer parking, rather than putting a
        // wake time in the fixture that the projection merely echoes.
        let parked = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let record = storage
                    .get_workflow_run(id)
                    .await
                    .expect("read")
                    .expect("run");
                if record.state == "parked" {
                    break record;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("parked");
        let detail =
            crate::workflow::get_run(axum::extract::State(state.clone()), crate::error::Path(id))
                .await
                .expect("detail")
                .0;
        let wire = serde_json::to_value(&detail).expect("wire");
        let storage_state = state.clone();
        crate::workflow::cancel_run(
            axum::extract::State(state),
            crate::config_change::RouteCaller::default(),
            crate::error::Path(id),
        )
        .await
        .expect("cancel");
        let started_by = crate::work_behind::kept(&storage_state, "workflow_run", id)
            .await
            .expect("read")
            .expect("the work behind the run is kept as it starts");
        assert_eq!(started_by.sessions, [session.id]);
        assert_eq!(result["view_url"], format!("/workflow-runs/{id}"));
        assert_eq!(wire["run"]["script_name"], "three-whys");
        assert_eq!(
            wire["run"]["dispatching_session_id"],
            session.id.to_string()
        );
        assert_eq!(
            wire["run"]["wake_at"],
            serde_json::to_value(parked.wake_at).expect("wake")
        );
        assert!(!wire["run"]["wake_at"].is_null());
    }
}
