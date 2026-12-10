//! Tool doubles for tests in this crate and its dependants.

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;

use crate::{context::ToolContext, tool::Tool};

/// Echoes an argument object or returns its text under a named result field.
pub struct EchoTool {
    text: TextArgument,
    result_field: Option<&'static str>,
}

enum TextArgument {
    Required,
    Optional,
    Unspecified,
}

impl EchoTool {
    pub fn requiring_text() -> Self {
        Self {
            text: TextArgument::Required,
            result_field: None,
        }
    }

    pub fn with_optional_text() -> Self {
        Self {
            text: TextArgument::Optional,
            result_field: None,
        }
    }

    pub fn accepting_any_object() -> Self {
        Self {
            text: TextArgument::Unspecified,
            result_field: None,
        }
    }

    pub fn returning_text_under(mut self, field: &'static str) -> Self {
        self.result_field = Some(field);
        self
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
        match self.text {
            TextArgument::Required => json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"]
            }),
            TextArgument::Optional => json!({
                "type": "object",
                "properties": { "text": { "type": "string" } }
            }),
            TextArgument::Unspecified => json!({ "type": "object" }),
        }
    }

    async fn execute(&self, params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        Ok(match self.result_field {
            Some(field) => json!({ field: params["text"] }),
            None => params,
        })
    }
}
