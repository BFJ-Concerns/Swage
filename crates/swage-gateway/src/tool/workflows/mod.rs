//! Workflow calls share one description per job. An old invocation keeps
//! its input and output contract, but reaches the same permission checks
//! and underlying services as a call made with the current vocabulary.

mod control;
mod inspect;
mod questions;
#[cfg(test)]
mod tests;

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_tool::{
    approval_subject::{ReviewedVersion, VersionReview},
    context::ToolContext,
    operation::{self, Operation},
    session_policy::CallEffect,
    tool::{AboutOtherTools, Tool},
};
use uuid::Uuid;

use super::workflow_definitions::{
    Grant, RUN_ID_IS_NOT_AN_ID, SCRIPTS_ABOUT_DOCS_READ, WORKFLOW_CONTROL, WORKFLOW_INSPECT,
    WORKFLOW_RUN, WORKFLOW_SCRIPTS, definition,
};
use super::{
    hold::WorkflowHoldTool, resource, run_event::RunEventPostTool, workflow_list::WorkflowListTool,
    workflow_run_account::WorkflowRunAccountTool, workflow_run_status::WorkflowRunStatusTool,
    workflow_save::WorkflowSaveTool,
};
use crate::{state::AppState, tool_executor::GatewayToolContext};

pub struct WorkflowTool(&'static str);

pub const SCRIPTS: WorkflowTool = WorkflowTool(WORKFLOW_SCRIPTS);
pub const INSPECT: WorkflowTool = WorkflowTool(WORKFLOW_INSPECT);
pub const CONTROL: WorkflowTool = WorkflowTool(WORKFLOW_CONTROL);

pub(super) fn full(name: &str) -> &'static (String, Value) {
    static DEFINITIONS: LazyLock<[(&str, (String, Value)); 4]> = LazyLock::new(|| {
        [
            WORKFLOW_RUN,
            WORKFLOW_SCRIPTS,
            WORKFLOW_INSPECT,
            WORKFLOW_CONTROL,
        ]
        .map(|name| {
            (
                name,
                definition(name, &Grant::ALL).expect("a workflow tool"),
            )
        })
    });
    &DEFINITIONS
        .iter()
        .find(|(tool, _)| *tool == name)
        .expect("a workflow tool")
        .1
}

pub(super) fn projected(name: &str, held: &dyn Fn(&str) -> bool) -> Option<(String, Value)> {
    let grants: Vec<_> = Grant::ALL.into_iter().filter(|g| held(g.name())).collect();
    definition(name, &grants)
}

pub(super) fn has(ctx: &dyn ToolContext, grant: Grant) -> bool {
    ctx.as_any()
        .downcast_ref::<GatewayToolContext>()
        .and_then(GatewayToolContext::session_dispatcher)
        .is_some_and(|dispatcher| dispatcher.offers_key(grant.name()))
}

pub(super) fn may_read(ctx: &dyn ToolContext, grant: Grant) -> bool {
    ctx.as_any()
        .downcast_ref::<GatewayToolContext>()
        .and_then(GatewayToolContext::session_dispatcher)
        .is_some_and(|d| d.may_include_reading(grant.name()))
}

fn previous(name: &str) -> Option<Arc<dyn Tool>> {
    Some(match Grant::named(name)? {
        Grant::List => Arc::new(WorkflowListTool),
        Grant::Save => Arc::new(WorkflowSaveTool),
        Grant::Status => Arc::new(WorkflowRunStatusTool),
        Grant::Account => Arc::new(WorkflowRunAccountTool),
        Grant::Hold => Arc::new(WorkflowHoldTool),
        Grant::Event => Arc::new(RunEventPostTool),
        Grant::Question | Grant::Workflow => resource::workflow_route(name)?,
        Grant::Run => return None,
    })
}

fn invalid(name: &str, message: impl ToString) -> ToolError {
    ToolError::InvalidParameters {
        name: name.into(),
        message: message.to_string(),
    }
}

fn failed(name: &str, message: impl ToString) -> ToolError {
    ToolError::ExecutionFailed {
        name: name.into(),
        message: message.to_string(),
    }
}

fn id(value: &Value, name: &str, field: &str) -> Result<Uuid, ToolError> {
    value
        .as_str()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| {
            invalid(
                name,
                if field == "run_id" {
                    RUN_ID_IS_NOT_AN_ID.into()
                } else {
                    format!("Invalid or missing {field}.")
                },
            )
        })
}

async fn topic(state: &AppState, ctx: &dyn ToolContext, name: &str) -> Result<Uuid, ToolError> {
    let session = ctx.session_id().parse().map_err(|e| invalid(name, e))?;
    state
        .storage
        .get_session(session)
        .await
        .map_err(|e| failed(name, e))?
        .map(|s| s.topic_id)
        .ok_or_else(|| failed(name, "The calling session no longer exists."))
}

async fn route(action: &str, id: Uuid, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
    resource::workflow_route("workflow")
        .expect("workflow routes")
        .execute(json!({"operation":action,"path":{"id":id}}), ctx)
        .await
}

async fn scripts(op: &Operation, p: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
    match op.grant.name {
        "workflow_list" => WorkflowListTool.execute(json!({}), ctx).await,
        "workflow_save" => WorkflowSaveTool.execute(p, ctx).await,
        _ => {
            let topic_id = if let Some(value) = p.get("topic_id").filter(|v| **v != "current") {
                id(value, WORKFLOW_SCRIPTS, "topic_id")?
            } else {
                let state = super::require_gateway_state(
                    ctx,
                    WORKFLOW_SCRIPTS,
                    "This tool needs a gateway session.",
                )?;
                topic(state, ctx, WORKFLOW_SCRIPTS).await?
            };
            let mut listed = route("list_workflow_scripts", topic_id, ctx).await?;
            if p["action"] == "list" {
                return Ok(json!({"workflows":listed["scripts"].take()}));
            }
            let saved = listed["scripts"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|s| s["name"] == p["name"])
                .ok_or_else(|| {
                    failed(
                        WORKFLOW_SCRIPTS,
                        "No workflow with that name was found in this topic.",
                    )
                })?;
            let mut read = route(
                "get_workflow_script",
                id(&saved["id"], WORKFLOW_SCRIPTS, "id")?,
                ctx,
            )
            .await?;
            read["version"] = read["head_version"].take();
            Ok(read)
        }
    }
}

/// The same save plan must be shown and checked for a call by either
/// name, including a former call that dispatch has already adapted.
pub(crate) fn save_parameters<'a>(name: &str, params: &'a Value) -> Option<&'a Value> {
    match name {
        "workflow_save" => Some(params),
        WORKFLOW_SCRIPTS
            if operation::permission_name(name, params).ok() == Some("workflow_save") =>
        {
            Some(if params.get("previous").is_some() {
                &params["call"]
            } else {
                params
            })
        }
        _ => None,
    }
}

#[async_trait]
impl VersionReview for WorkflowTool {
    async fn inspect(
        &self,
        params: &Value,
        ctx: &dyn ToolContext,
    ) -> Result<Option<ReviewedVersion>, ToolError> {
        match save_parameters(self.0, params) {
            Some(save) => WorkflowSaveTool.inspect(save, ctx).await,
            None => Ok(None),
        }
    }
}

#[async_trait]
impl Tool for WorkflowTool {
    fn version_review(&self) -> Option<&dyn VersionReview> {
        (self.0 == WORKFLOW_SCRIPTS).then_some(self)
    }
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        &full(self.0).0
    }
    fn describe_with_grants(
        &self,
        _: &[&Operation],
        held: &dyn Fn(&str) -> bool,
    ) -> Option<(String, Value)> {
        projected(self.0, held)
    }
    fn about_other_tools(&self) -> &[AboutOtherTools] {
        if self.0 == WORKFLOW_SCRIPTS {
            &[AboutOtherTools {
                tools: &["docs_read"],
                text: SCRIPTS_ABOUT_DOCS_READ,
            }]
        } else {
            &[]
        }
    }
    fn parameters(&self) -> Value {
        // Validation accepts the old call form too. Only projected()
        // supplies schemas to the model. The former tool checks its own
        // schema in validate_call, including the resource's route list.
        let mut schema = full(self.0).1.clone();
        if self.0 == WORKFLOW_INSPECT {
            schema["properties"]["view"]["enum"] = json!(["ending", "questions", "journal"]);
        }
        json!({"type":"object","anyOf":[schema,{
            "type":"object","properties":{"previous":{"type":"string"},"call":{"type":"object"}},
            "required":["previous","call"],"additionalProperties":false
        }]})
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    fn effect(&self, p: &Value) -> CallEffect {
        operation::select(self.0, p)
            .ok()
            .flatten()
            .map_or(CallEffect::Act, |op| op.effect)
    }
    fn validate_call(&self, p: &Value) -> Result<(), ToolError> {
        operation::select(self.0, p)?;
        if let Some(old) = p["previous"].as_str() {
            let tool =
                previous(old).ok_or_else(|| invalid(self.0, "Unknown workflow operation."))?;
            swage_tool::validation::validate_tool_schema(old, &tool.parameters(), &p["call"])?;
            return tool.validate_call(&p["call"]);
        }
        match self.0 {
            WORKFLOW_INSPECT => inspect::validate(p),
            WORKFLOW_CONTROL => control::validate(p),
            _ => Ok(()),
        }
    }
    async fn approval_note(&self, p: &Value, ctx: &dyn ToolContext) -> Option<String> {
        if self.0 != WORKFLOW_CONTROL {
            return None;
        }
        let state =
            super::require_gateway_state(ctx, self.0, "This tool needs a gateway session.").ok()?;
        let call = control::stand_in_call(state, p).await.ok()??;
        resource::workflow_route("workflow_question")?
            .approval_note(&call, ctx)
            .await
    }
    async fn execute(&self, p: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let op = operation::select(self.0, &p)?.expect("joined workflow tool");
        if let Some(old) = p["previous"].as_str() {
            let tool =
                previous(old).ok_or_else(|| invalid(self.0, "Unknown workflow operation."))?;
            return tool.execute(p["call"].clone(), ctx).await;
        }
        match self.0 {
            WORKFLOW_SCRIPTS => scripts(op, p, ctx).await,
            WORKFLOW_INSPECT => inspect::execute(op, p, ctx).await,
            WORKFLOW_CONTROL => control::execute(op, p, ctx).await,
            _ => unreachable!(),
        }
    }
}

pub(crate) use control::stand_in_call;
pub(super) use questions::parked;
