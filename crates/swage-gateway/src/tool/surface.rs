//! The visible tools have separate grants for this session. Each also
//! carries part of the former cross-session tool, including its old calls.

mod definition;
mod library;
mod write;

use std::sync::LazyLock;

use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

use swage_core::ToolError;
use swage_storage::Session;
use swage_tool::context::ToolContext;
use swage_tool::operation::{
    self, Operation,
    surfaces::{self, ANY, LIBRARY as LIBRARY_TOOL, READ as READ_TOOL, WRITE as WRITE_TOOL},
};
use swage_tool::session_policy::CallEffect;
use swage_tool::validation::validate_tool_schema;

use crate::config_change::{AgentCaller, RouteCaller};
use crate::state::AppState;
use crate::surface;
use crate::tool::Tool;
use definition::Offered;

pub enum SurfaceTool {
    Read,
    Write,
    Library,
}
pub use SurfaceTool::{
    Library as SurfaceLibraryTool, Read as SurfaceReadTool, Write as SurfaceWriteTool,
};

impl SurfaceTool {
    fn key(&self) -> &'static str {
        match self {
            Self::Read => READ_TOOL,
            Self::Write => WRITE_TOOL,
            Self::Library => LIBRARY_TOOL,
        }
    }

    fn schema(&self, offered: Offered) -> Value {
        match self {
            Self::Read => definition::read_parameters(offered),
            Self::Write => definition::write_parameters(offered),
            Self::Library => definition::library_parameters(offered),
        }
    }

    /// Both help and dispatch use the fields of the handler's tagged enum.
    fn variant(&self, action: &str) -> Option<&'static Value> {
        static WRITE: LazyLock<Value> =
            LazyLock::new(|| schemars::schema_for!(write::Change).to_value());
        static LIBRARY: LazyLock<Value> =
            LazyLock::new(|| schemars::schema_for!(library::Library).to_value());
        let schema = match self {
            Self::Read => return None,
            Self::Write => &WRITE,
            Self::Library => &LIBRARY,
        };
        schema["oneOf"]
            .as_array()?
            .iter()
            .find(|v| v["properties"]["action"]["const"] == action)
    }
}

#[async_trait]
impl Tool for SurfaceTool {
    fn name(&self) -> &str {
        self.key()
    }

    fn description(&self) -> &str {
        static READ: LazyLock<String> =
            LazyLock::new(|| definition::read_description(Offered::OwnGrant));
        static WRITE: LazyLock<String> =
            LazyLock::new(|| definition::write_description(Offered::OwnGrant));
        static LIBRARY: LazyLock<String> =
            LazyLock::new(|| definition::library_description(Offered::OwnGrant));
        match self {
            Self::Read => &READ,
            Self::Write => &WRITE,
            Self::Library => &LIBRARY,
        }
    }

    fn describe_operations(&self, ops: &[&Operation]) -> Option<(String, Value)> {
        let offered = if ops.iter().any(|op| op.grant.name == ANY) {
            Offered::SurfaceGrant
        } else {
            Offered::OwnGrant
        };
        let description = match self {
            Self::Read => definition::read_description(offered),
            Self::Write => definition::write_description(offered),
            Self::Library => definition::library_description(offered),
        };
        let mut schema = self.schema(offered);
        if let Some(first) = ops.first()
            && ops.iter().all(|op| op.id == first.id)
        {
            let action = first.id;
            let Some(variant) = self.variant(action) else {
                return Some((description, schema));
            };
            let target = matches!(self, Self::Write) && action != "create";
            schema["properties"].as_object_mut()?.retain(|key, _| {
                variant["properties"].get(key).is_some()
                    || (target && matches!(key.as_str(), "surface_id" | "surface_name"))
                    || (key == "session_id" && (matches!(self, Self::Write) || action == "add"))
            });
            schema["required"] = variant["required"].clone();
            if target {
                schema["oneOf"] =
                    json!([{"required":["surface_id"]},{"required":["surface_name"]}]);
            }
        }
        Some((description, schema))
    }

    fn parameters(&self) -> Value {
        // The dispatcher validates old route calls too. Only the projected
        // definition above is sent to a model.
        json!({"type":"object", "oneOf":[self.schema(Offered::SurfaceGrant),
            super::resource::legacy_surface().parameters()]})
    }

    fn normalise_call(&self, mut params: Value) -> Value {
        static WRITE: LazyLock<Value> =
            LazyLock::new(|| definition::write_parameters(Offered::SurfaceGrant));
        static LIBRARY: LazyLock<Value> =
            LazyLock::new(|| definition::library_parameters(Offered::SurfaceGrant));
        if params.get("operation").is_none()
            && let Some(action) = params["action"].as_str()
            && let Some(variant) = self.variant(action)
        {
            let target = matches!(self, Self::Write) && action != "create";
            let schema = if matches!(self, Self::Write) {
                &WRITE
            } else {
                &LIBRARY
            };
            swage_tool::normalisation::retain_action_arguments(&mut params, schema, |key| {
                // The session selects a grant before the handler runs.
                key == "session_id"
                    || (target && matches!(key, "surface_id" | "surface_name"))
                    || variant["properties"].get(key).is_some()
            });
        }
        params
    }

    fn effect(&self, params: &Value) -> CallEffect {
        operation::select(self.name(), params)
            .ok()
            .flatten()
            .map_or(CallEffect::Act, |op| op.effect)
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some(match self {
                Self::Read => "surface_name",
                Self::Write | Self::Library => "action",
            }),
        }
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let tool = self.key();
        let old_call = params.get("action").is_none();
        // Direct callers include existing automation using the original fields.
        let params = if old_call && params.get("operation").is_none() {
            match self {
                Self::Read => params,
                Self::Write => surfaces::old_write(&params).unwrap_or(params),
                Self::Library => surfaces::old_library(&params).unwrap_or(params),
            }
        } else {
            params
        };
        let op =
            operation::select(tool, &params)?.ok_or_else(|| invalid(tool, "Unknown action"))?;
        if params.get("operation").is_some() {
            return super::resource::legacy_surface().execute(params, ctx).await;
        }

        let gateway = super::require_gateway_context(ctx, tool, GATEWAY_ONLY)?;
        let state = gateway
            .app_state()
            .ok_or_else(|| failed(tool, GATEWAY_ONLY))?;
        // A call made without a conversation normally uses the local
        // grant, even when the turn also offers the wider one. Only the
        // recovery hint depends on that offer, never the target check.
        let offered = if op.grant.name == ANY
            || gateway
                .tool_grants()
                .is_some_and(|d| d.offers_grant(tool, ANY))
        {
            Offered::SurfaceGrant
        } else {
            Offered::OwnGrant
        };
        let caller = AgentCaller::from_tool(tool, ctx)?;
        let session_id = match params.get("session_id") {
            Some(id) if op.grant.name == ANY => serde_json::from_value(id.clone())
                .map_err(|_| invalid(tool, "session_id must be a conversation id"))?,
            Some(_) => return Err(invalid(tool, "This call only reaches this conversation.")),
            None => caller.session_id,
        };
        let session = state
            .storage
            .get_session(session_id)
            .await
            .map_err(|e| failed(tool, e))?
            .ok_or_else(|| invalid(tool, "No such conversation"))?;
        let caller = RouteCaller::from(caller);
        let full = old_call || gateway.called_by_program();
        let module = params.get("module_id").cloned();
        let receipt = |value| write::result(value, module, full, op.grant.name == ANY);
        let result = match self {
            Self::Read => read(state, &session, &params, offered).await,
            Self::Write => write::run(state, &session, params, &caller, offered)
                .await
                .map(receipt),
            Self::Library => {
                // Opening or copying an entry is how a caller gets its
                // contents. Relabelling one need not return them again.
                let entry = library::run(state, &session, params, &caller).await?;
                return Ok(if op.id == "update" {
                    receipt(entry)
                } else {
                    entry
                });
            }
        };
        session_surface_result(tool, state, &session, result).await
    }
}

const GATEWAY_ONLY: &str = "the surface tools run only inside a gateway host turn";

fn invalid(tool: &str, message: impl Into<String>) -> ToolError {
    ToolError::InvalidParameters {
        name: tool.to_owned(),
        message: message.into(),
    }
}

fn failed(tool: &str, message: impl std::fmt::Display) -> ToolError {
    ToolError::ExecutionFailed {
        name: tool.to_owned(),
        message: message.to_string(),
    }
}

/// Add the address of a surface's page in the app to a result that created
/// or changed the surface, so whoever reads the result can open what it made.
fn naming_surface_page(mut result: Value, session: Uuid, surface_id: Uuid) -> Value {
    if let Some(fields) = result.as_object_mut() {
        fields.insert(
            "view_url".to_owned(),
            json!(format!("/conversations/{session}/surfaces/{surface_id}")),
        );
    }
    result
}

/// A page id never substitutes for permission to reach its conversation.
/// Resolve titles and check page ownership within the selected session.
async fn surface_in_session(
    tool: &str,
    state: &AppState,
    session: &Session,
    params: &Value,
    offered: Offered,
) -> Result<Uuid, ToolError> {
    let surface_id = match (params.get("surface_id"), params.get("surface_name")) {
        (Some(_), None) => parse_surface_id(tool, params)?,
        (None, Some(name)) => {
            let name = name
                .as_str()
                .ok_or_else(|| invalid(tool, "surface_name must be a title"))?;
            let matches = state
                .storage
                .list_surfaces_by_session(session.id)
                .await
                .map_err(|e| failed(tool, e))?
                .into_iter()
                .filter(|s| s.title == name)
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                return Err(invalid(
                    tool,
                    "the title does not identify exactly one surface; use its id",
                ));
            }
            matches[0].id
        }
        _ => {
            return Err(invalid(
                tool,
                "pass exactly one of surface_id or surface_name",
            ));
        }
    };
    let surface = state
        .storage
        .get_page(surface_id)
        .await
        .map_err(|error| failed(tool, error))?
        .ok_or_else(|| invalid(tool, format!("no surface with id {surface_id}")))?;
    if surface.session_id != session.id {
        if offered == Offered::OwnGrant {
            return Err(
                failed(tool, "That surface belongs to another conversation.").before_execution(),
            );
        }
        return Err(invalid(
            tool,
            "That surface belongs to another conversation. A call for another conversation needs its session_id.",
        ));
    }
    Ok(surface_id)
}

async fn session_surface_result(
    tool: &str,
    state: &AppState,
    session: &Session,
    result: Result<Value, ToolError>,
) -> Result<Value, ToolError> {
    match result {
        Ok(value) => Ok(value),
        Err(error @ ToolError::InvalidParameters { .. }) => {
            let surfaces = state
                .storage
                .list_surfaces_by_session(session.id)
                .await
                .map_err(|e| failed(tool, e))?;
            let list = surfaces
                .iter()
                .map(|s| format!("{}: {}", s.id, s.title))
                .collect::<Vec<_>>()
                .join("; ");
            Err(invalid(
                tool,
                format!("{error}. Surfaces in this conversation: {list}"),
            ))
        }
        Err(error) => Err(error),
    }
}

fn parse_surface_id(tool: &str, params: &Value) -> Result<Uuid, ToolError> {
    params
        .get("surface_id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(tool, "surface_id is required"))?
        .parse::<Uuid>()
        .map_err(|_| invalid(tool, "surface_id must be a surface id"))
}

async fn read(
    state: &AppState,
    session: &Session,
    params: &Value,
    offered: Offered,
) -> Result<Value, ToolError> {
    validate_tool_schema(
        READ_TOOL,
        &definition::read_parameters(Offered::SurfaceGrant),
        params,
    )?;
    if params.get("surface_id").is_some() || params.get("surface_name").is_some() {
        let surface_id = surface_in_session(READ_TOOL, state, session, params, offered).await?;
        let mut response = surface::surface_response(state, surface_id)
            .await
            .map_err(|error| failed(READ_TOOL, error))?;
        if params["resolved_notes"] != true {
            for module in &mut response.modules {
                module.annotations.retain(|note| note.resolved_at.is_none());
            }
        }
        return Ok(naming_surface_page(json!(response), session.id, surface_id));
    }

    let surfaces = state
        .storage
        .list_surfaces_by_session(session.id)
        .await
        .map_err(|error| failed(READ_TOOL, error))?;
    Ok(json!({
        "surfaces": surfaces
            .iter()
            .map(|surface| json!({
                "id": surface.id,
                "title": surface.title,
                "updated_at": surface.updated_at,
            }))
            .collect::<Vec<_>>()
    }))
}
#[cfg(test)]
mod tests;
