//! Tool doubles for tests in this crate and its dependants.

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;

use crate::{context::ToolContext, tool::Tool};

/// Echoes its input, with either a required or an optional `text` argument.
pub struct EchoTool {
    require_text: bool,
}

impl EchoTool {
    pub fn requiring_text() -> Self {
        Self { require_text: true }
    }

    pub fn with_optional_text() -> Self {
        Self {
            require_text: false,
        }
    }
}

#[async_trait]
impl Tool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }

    fn description(&self) -> &str {
        "Echoes input."
    }

    fn parameters(&self) -> Value {
        let mut schema = json!({
            "type": "object",
            "properties": { "text": { "type": "string" } }
        });
        if self.require_text {
            schema["required"] = json!(["text"]);
        }
        schema
    }

    async fn execute(&self, params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        Ok(params)
    }
}
