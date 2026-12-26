//! A complete listing is replaced as a unit. A selected tool retains the
//! version it came from, so a queued call cannot silently change its target.

use std::sync::Arc;

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rmcp::model::{CallToolRequestParams, Tool as McpTool};
use serde_json::Value;
use sha2::{Digest, Sha384};
use swage_core::ToolError;
use swage_protocol::client::{
    conversation::ToolExecution,
    mcp::McpServer,
    resource::{Resource, ResourceItem, Standing},
};
use swage_tool::{context::ToolContext, run_access::RunAccess, tool::Tool};
use tokio::{sync::watch, time::timeout};
use uuid::Uuid;

use crate::{Host, Usage};

/// The discovery worker publishes only complete, validated pages together.
/// Invalidate on toolsListChanged (subscriptions/listen or legacy notification),
/// expiry, or a change of authority. Discard a refresh overtaken by another
/// invalidation. Closing the channel withdraws the server.
pub enum Listing {
    Loading,
    Ready(Vec<Arc<McpTool>>),
    Changed,
    NeedsSignIn,
    Unavailable,
}

/// One name for the registry, grants, provider and record. Keep a readable
/// stem within 64 characters even after an installed program adds
/// `mcp__session__` (14 prefix + 4 + 23 stem + 1 separator + 22 suffix).
/// Hash the full, unmodified name with the fixed-width server id so
/// even names with identical stems have independent grants.
/// ToolRegistry::register still rejects a collision.
pub fn tool_name(server: Uuid, original: &str) -> String {
    let stem: String = original
        .chars()
        .take(23)
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let digest = Sha384::new()
        .chain_update(server.as_bytes())
        .chain_update(original)
        .finalize();
    format!("mcp_{stem}_{}", URL_SAFE_NO_PAD.encode(&digest[..16]))
}

pub struct Candidate {
    pub standing: Standing,
    pub tool: Arc<dyn Tool>,
}

/// Read a snapshot without I/O. Register the chosen tools in a fresh
/// ToolRegistry before the ordinary offer and dispatch checks. Standing
/// describes the choice to search, never permission to execute.
pub fn candidates(
    server: &Arc<McpServer>,
    mut listing: watch::Receiver<Listing>,
    access: &RunAccess,
    host: &Arc<dyn Host>,
) -> Vec<Candidate> {
    let definitions = match &*listing.borrow_and_update() {
        Listing::Ready(tools) => tools.clone(),
        _ => return Vec::new(),
    };
    if !matches!(listing.has_changed(), Ok(false)) {
        return Vec::new();
    }
    definitions
        .into_iter()
        .filter_map(|definition| {
            let name = tool_name(server.id, &definition.name);
            let standing =
                access.standing(&Resource::here(ResourceItem::Tool { name: name.clone() }));
            (standing != Standing::CannotHave).then(|| Candidate {
                standing,
                tool: Arc::new(ServerTool {
                    name,
                    definition,
                    server: Arc::clone(server),
                    listing: listing.clone(),
                    host: Arc::clone(host),
                }),
            })
        })
        .collect()
}

struct ServerTool {
    name: String,
    definition: Arc<McpTool>,
    server: Arc<McpServer>,
    listing: watch::Receiver<Listing>,
    host: Arc<dyn Host>,
}

impl ServerTool {
    fn current(&self) -> Result<(), ToolError> {
        if !matches!(self.listing.has_changed(), Ok(false)) {
            return Err(ToolError::Refused {
                name: self.name.clone(),
                reason: Some(
                    "The server’s tool list changed or is unavailable. Nothing ran.".into(),
                ),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl Tool for ServerTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        self.definition.description.as_deref().unwrap_or_default()
    }

    fn parameters(&self) -> Value {
        Value::Object((*self.definition.input_schema).clone())
    }

    // Only the gateway holds the connection. The default effect is Act,
    // regardless of an untrusted server's readOnlyHint.
    fn requires_device_execution(&self) -> bool {
        true
    }

    fn execution_outcome(&self, result: &Value) -> ToolExecution {
        if result["isError"] == true {
            ToolExecution::failed()
        } else {
            ToolExecution::succeeded()
        }
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        self.current()?;
        let Value::Object(arguments) = &params else {
            return Err(ToolError::InvalidParameters {
                name: self.name.clone(),
                message: "Tool arguments must be an object.".into(),
            });
        };
        let usage = Usage::Call {
            record_id: ctx
                .tool_call_record_id()
                .ok_or_else(|| ToolError::Refused {
                    name: self.name.clone(),
                    reason: Some("The call could not be recorded.".into()),
                })?,
            original: &self.definition.name,
            tool: self,
            arguments: &params,
            context: ctx,
        };
        let timed_out = |duration| ToolError::Timeout {
            name: self.name.clone(),
            duration,
        };
        let startup = self.host.startup_timeout();
        let lease = timeout(startup, self.host.acquire(&self.server, usage))
            .await
            .map_err(|_| timed_out(startup).before_execution())??;
        self.current()?;
        let request = CallToolRequestParams::new(self.definition.name.clone())
            .with_arguments(arguments.clone());
        let limit = self.host.reply_timeout();
        let mut result = timeout(limit, lease.service().call_tool(request))
            .await
            .map_err(|_| timed_out(limit).execution_uncertain())?
            .map_err(|error| {
                // SDK errors may contain raw HTTP headers or server data.
                let message = if error.is_authorization_required() {
                    "The server requires sign-in.".into()
                } else if let rmcp::ServiceError::McpError(reply) = error {
                    format!("The server reported error {}.", reply.code.0)
                } else {
                    "The server did not confirm what happened.".into()
                };
                ToolError::ExecutionFailed {
                    name: self.name.clone(),
                    message,
                }
                .execution_uncertain()
            })?;
        // Protocol metadata stays with the client. The dispatcher masks the
        // returned content and settles this same call, including isError.
        result.meta = None;
        serde_json::to_value(result).map_err(|_| {
            ToolError::ExecutionFailed {
                name: self.name.clone(),
                message: "The server replied but its result could not be shown.".into(),
            }
            .after_execution()
        })
    }
}
