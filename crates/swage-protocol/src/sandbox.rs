//! Wire payload for identifying a rejected model request from a tool sandbox.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::ResolvedEffort;

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LlmRequest {
    pub request_id: String,
    /// Each element is the complete serde representation of a
    /// `swage_core::ChatMessage`, including multimodal content and tool replay.
    pub messages: Vec<Value>,
    /// The model named by the sender, if supplied.
    pub model: Option<String>,
    pub effort: Option<ResolvedEffort>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub stop_sequences: Option<Vec<String>>,
    pub metadata: Option<Value>,
    /// Provider tool definitions in order. An empty list exposes no tools.
    pub tool_definitions: Vec<Value>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct SandboxSurface {
    llm_request: LlmRequest,
}
