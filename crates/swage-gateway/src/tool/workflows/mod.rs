//! Workflow calls share one description per job. An old invocation keeps
//! its input and output contract, but reaches the same permission checks
//! and underlying services as a call made with the current vocabulary.

mod board;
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
    normalisation::retain_action_arguments,
    operation::{self, Operation},
    session_policy::CallEffect,
    tool::{AboutOtherTools, Tool},
};
use uuid::Uuid;

use super::workflow_definitions::{
    BoardUse, Grant, RUN_ID_IS_NOT_AN_ID, SCRIPTS_ABOUT_DOCS_READ, WORKFLOW_CONTROL,
    WORKFLOW_INSPECT, WORKFLOW_RUN, WORKFLOW_SCRIPTS, definition_on_board,
};
use super::{
    hold::WorkflowHoldTool, resource, run_event::RunEventPostTool, workflow_list::WorkflowListTool,
    workflow_run_account::WorkflowRunAccountTool, workflow_run_status::WorkflowRunStatusTool,
    workflow_save::WorkflowSaveTool,
};
use crate::{state::AppState, tool_executor::GatewayToolContext};

pub struct WorkflowTool {
    name: &'static str,
    board_member: bool,
}

impl WorkflowTool {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            board_member: false,
        }
    }

    pub(crate) fn for_board_member(self) -> Self {
        Self {
            board_member: true,
            ..self
        }
    }
}

pub const SCRIPTS: WorkflowTool = WorkflowTool::new(WORKFLOW_SCRIPTS);
pub const INSPECT: WorkflowTool = WorkflowTool::new(WORKFLOW_INSPECT);
pub const CONTROL: WorkflowTool = WorkflowTool::new(WORKFLOW_CONTROL);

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
                definition_on_board(name, &Grant::ALL, &BoardUse::ALL).expect("a workflow tool"),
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
    let board: Vec<_> = BoardUse::ALL
        .into_iter()
        .filter(|b| held(b.name()))
        .collect();
    definition_on_board(name, &grants, &board)
}

pub(super) fn has(ctx: &dyn ToolContext, grant: Grant) -> bool {
    offers(ctx, grant.name())
}

fn offers(ctx: &dyn ToolContext, key: &str) -> bool {
    ctx.as_any()
        .downcast_ref::<GatewayToolContext>()
        .and_then(GatewayToolContext::tool_grants)
        .is_some_and(|dispatcher| dispatcher.offers_key(key))
}

pub(super) async fn may_read(ctx: &dyn ToolContext, grant: Grant) -> bool {
    let Some(host) = ctx.as_any().downcast_ref::<GatewayToolContext>() else {
        return false;
    };
    if !host
        .tool_grants()
        .is_some_and(|d| d.may_include_reading(grant.name()))
    {
        return false;
    }
    // The dispatcher holds the rules at opening. The person can add a
    // question or withdraw an answer before this result is assembled.
    match host.turn_access() {
        Some(access) => !access.granted_tool_waits(grant.name()).await,
        None => true,
    }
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
        match save_parameters(self.name, params) {
            Some(save) => WorkflowSaveTool.inspect(save, ctx).await,
            None => Ok(None),
        }
    }
}

#[async_trait]
impl Tool for WorkflowTool {
    fn version_review(&self) -> Option<&dyn VersionReview> {
        (self.name == WORKFLOW_SCRIPTS).then_some(self)
    }
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        &full(self.name).0
    }
    fn offers_grant(&self, key: &str) -> bool {
        self.board_member || ![BoardUse::Read.name(), BoardUse::TakePart.name()].contains(&key)
    }
    fn describe_with_grants(
        &self,
        _: &[&Operation],
        held: &dyn Fn(&str) -> bool,
    ) -> Option<(String, Value)> {
        projected(self.name, held)
    }
    fn about_other_tools(&self) -> &[AboutOtherTools] {
        if self.name == WORKFLOW_SCRIPTS {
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
        json!({"type":"object","anyOf":[full(self.name).1,{
            "type":"object","properties":{"previous":{"type":"string"},"call":{"type":"object"}},
            "required":["previous","call"],"additionalProperties":false
        }]})
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    fn normalise_call(&self, mut params: Value) -> Value {
        if params.get("previous").is_some() {
            return params;
        }
        // Keep grant selectors, conflicting targets and acknowledgements
        // for the permission and validation checks, even when padded.
        let fields: &[&str] = match self.name {
            WORKFLOW_SCRIPTS => match params["action"].as_str() {
                Some("list") => &["topic_id"],
                Some("read") => &["topic_id", "name"],
                _ => return params,
            },
            WORKFLOW_CONTROL => match params["action"].as_str() {
                Some("answer") => &["question_id", "verdict", "fields", "note"],
                Some("post_event") => &["kind", "payload"],
                Some("stop" | "resume") => &[],
                Some("discussion_open") => {
                    &["title", "body", "send_id", "mention", "ask", "request_work"]
                }
                Some("discussion_reply") => &[
                    "discussion_id",
                    "body",
                    "send_id",
                    "reply_to",
                    "mention",
                    "ask",
                    "request_work",
                ],
                Some("message_member") => &["to", "body", "send_id", "needs_answer", "reply_to"],
                Some("answer_member") => &["reply_to", "body", "send_id"],
                Some("discussion_follow" | "discussion_leave") => &["discussion_id"],
                _ => return params,
            },
            WORKFLOW_INSPECT if params.get("view").is_none() => &[
                "task",
                "question_id",
                "worker_id",
                "event_seq",
                "before_worker_seq",
                "before_event_seq",
            ],
            WORKFLOW_INSPECT => match params["view"].as_str() {
                Some("questions" | "ending" | "journal") => &[],
                Some("discussions") => &["discussion_id", "post_id", "after_post_seq"],
                Some("messages") => &["post_id", "after_post_seq"],
                _ => return params,
            },
            _ => return params,
        };
        // Only a board read can act for the person. Elsewhere a false
        // flag is padding, but a request to act for them must be refused.
        let keep_for_person = self.name != WORKFLOW_INSPECT
            || matches!(params["view"].as_str(), Some("discussions" | "messages"))
            || params["for_person"] != false;
        retain_action_arguments(&mut params, &full(self.name).1, |key| {
            matches!(
                key,
                "action" | "view" | "run_id" | "topic_id" | "any_topic" | "acknowledge_run_ids"
            ) || (key == "page" && self.name == WORKFLOW_INSPECT)
                || (key == "for_person" && keep_for_person)
                || fields.contains(&key)
        });
        params
    }

    fn effect(&self, p: &Value) -> CallEffect {
        operation::select(self.name, p)
            .ok()
            .flatten()
            .map_or(CallEffect::Act, |op| op.effect)
    }
    fn validate_call(&self, p: &Value) -> Result<(), ToolError> {
        let grant = operation::permission_name(self.name, p)?;
        if let Some(usage) = board::usage(grant) {
            return board::Call::parse(usage, p).map(drop);
        }
        if let Some(old) = p["previous"].as_str() {
            let tool =
                previous(old).ok_or_else(|| invalid(self.name, "Unknown workflow operation."))?;
            swage_tool::validation::validate_tool_schema(old, &tool.parameters(), &p["call"])?;
            return tool.validate_call(&p["call"]);
        }
        match self.name {
            WORKFLOW_INSPECT => inspect::validate(p),
            WORKFLOW_CONTROL => control::validate(p),
            _ => Ok(()),
        }
    }
    async fn approval_note(&self, p: &Value, ctx: &dyn ToolContext) -> Option<String> {
        if self.name != WORKFLOW_CONTROL {
            return None;
        }
        let state =
            super::require_gateway_state(ctx, self.name, "This tool needs a gateway session.")
                .ok()?;
        if let Some(usage) = board::usage(operation::permission_name(self.name, p).ok()?) {
            return if usage == BoardUse::TakePartForPerson {
                board::approval_note(state, ctx, p).await
            } else {
                None
            };
        }
        let call = control::stand_in_call(state, p).await.ok()??;
        resource::workflow_route("workflow_question")?
            .approval_note(&call, ctx)
            .await
    }
    async fn execute(&self, p: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let op = operation::select(self.name, &p)?.expect("joined workflow tool");
        if self.name == WORKFLOW_INSPECT && p.get("previous").is_none() {
            return inspect::paged(op, p, ctx).await;
        }
        if let Some(usage) = board::usage(op.grant.name) {
            let state =
                super::require_gateway_state(ctx, self.name, "This tool needs a gateway session.")?;
            return board::Call::parse(usage, &p)?.execute(state, ctx).await;
        }
        if let Some(old) = p["previous"].as_str() {
            let tool =
                previous(old).ok_or_else(|| invalid(self.name, "Unknown workflow operation."))?;
            return tool.execute(p["call"].clone(), ctx).await;
        }
        match self.name {
            WORKFLOW_SCRIPTS => scripts(op, p, ctx).await,
            WORKFLOW_CONTROL => control::execute(op, p, ctx).await,
            _ => unreachable!(),
        }
    }
}

pub(crate) async fn check_before_review(
    state: &AppState,
    name: &str,
    params: &Value,
    ctx: &dyn ToolContext,
) -> Result<(), ToolError> {
    let grant = operation::permission_name(name, params)?;
    if let Some(usage) = board::usage(grant) {
        return board::preflight(state, usage, params, ctx).await;
    }
    if name == WORKFLOW_CONTROL
        && let Some(call) = control::stand_in_call(state, params).await?
    {
        resource::refuse_own_work(state, "workflow_question", &call, ctx).await?;
    }
    Ok(())
}
pub(super) use questions::parked;
