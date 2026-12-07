//! Tools a test registers for a turn to offer and call: one that echoes its
//! argument, one that reports the working directory it was called in, and
//! one that may run only inside the sandbox.

use async_trait::async_trait;
use swage_core::ToolError;
use swage_tool::tool::Tool;

pub(crate) struct SandboxedFileTool {
    name: &'static str,
}

impl SandboxedFileTool {
    pub(crate) fn new(name: &'static str) -> Self {
        Self { name }
    }
}

#[async_trait]
impl Tool for SandboxedFileTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "Exercise a file operation inside the turn sandbox"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        panic!("sandboxed file tools execute in the sandbox child")
    }
}

pub(crate) struct EchoMockTool;

#[async_trait::async_trait]
impl crate::tool::Tool for EchoMockTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "Echo the input back"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        })
    }
    async fn execute(
        &self,
        arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        let text = arguments["text"].as_str().unwrap_or("").to_string();
        Ok(serde_json::json!({"output": text}))
    }
}

pub(crate) struct WorkingDirReadTool;

#[async_trait::async_trait]
impl crate::tool::Tool for WorkingDirReadTool {
    fn name(&self) -> &str {
        "working_dir_read"
    }
    fn description(&self) -> &str {
        "Returns the working_directory from the ToolContext"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }
    async fn execute(
        &self,
        _arguments: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        let path = ctx.working_directory().to_string_lossy().into_owned();
        Ok(serde_json::json!({"output": path}))
    }
}
