//! A shell for an agent that may look at files and not change them.
//!
//! It is held by the kernel and not by the sandbox the turn runs in, so it is
//! the same limit whatever the agent's other commands may do, and on a machine
//! that cannot sandbox.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_sandbox::{MAX_SHELL_TIMEOUT_SECS, shell_timeout};
use swage_tool::context::ToolContext;

use super::Tool;
use super::shell::{run_shell, shell_command};
use crate::programs::{self, ProgramLinks};

pub const NAME: &str = "shell_read_only";

/// Where a machine keeps the programs everyone on it has. The person's own
/// lie in their home folder, which the command does not see.
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:\
                    /run/current-system/sw/bin";

pub struct ReadOnlyShellTool {
    pub timeout: Duration,
    pub max_output_bytes: usize,
}

impl ReadOnlyShellTool {
    pub fn new(settings: &swage_config::ToolConfig) -> Self {
        Self {
            timeout: Duration::from_secs(settings.shell_timeout_secs),
            max_output_bytes: settings.max_output_bytes,
        }
    }
}

#[async_trait]
impl Tool for ReadOnlyShellTool {
    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        NAME
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("command"),
        }
    }

    fn works_here(&self) -> bool {
        swage_sandbox::KernelRefusals::holds_to_looking()
    }

    fn description(&self) -> &str {
        "Run a command with `sh -c` that reads files and changes nothing."
    }

    fn execution_outcome(
        &self,
        result: &Value,
    ) -> swage_protocol::client::conversation::ToolExecution {
        super::program_outcome(result)
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell source for sh."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_SHELL_TIMEOUT_SECS,
                    "description": format!("Time limit in whole seconds. Omit for {}.", self.timeout.as_secs())
                },
                (swage_tool::run_access::NEEDS): swage_tool::run_access::needs_schema()
            },
            "additionalProperties": false,
            "required": ["command"]
        })
    }

    /// It confines itself, and more narrowly than the turn's sandbox would.
    fn requires_device_execution(&self) -> bool {
        true
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        shell_command(params, self.name())?;
        shell_timeout(params, self.timeout).map(|_| ())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let command = shell_command(&params, self.name())?;
        let timeout = shell_timeout(&params, self.timeout)?;
        let failed = |message: String| {
            ToolError::ExecutionFailed {
                name: NAME.to_owned(),
                message,
            }
            .before_execution()
        };
        let look = crate::tool::workspace::places_to_look(ctx).map_err(failed)?;
        let links = if programs::has_own_search(Some(PATH)) {
            None
        } else {
            Some(ProgramLinks::search().map_err(|error| failed(error.to_string()))?)
        };
        let path = links
            .as_ref()
            .map_or_else(|| PATH.to_owned(), |links| links.ahead_of(Some(PATH)));
        let process = swage_sandbox::looking_shell(look, command, &path)
            .map_err(|error| failed(error.to_string()))?;
        Box::pin(run_shell(
            self.name(),
            process,
            timeout,
            self.max_output_bytes,
            ctx,
        ))
        .await
    }
}
