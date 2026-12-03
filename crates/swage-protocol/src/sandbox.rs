//! Local process contracts for tool placement and sandboxed completions.

pub mod placement;
pub mod worker;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::provider::{FinishReason, ResolvedEffort, TokenUsage, ToolCall};

/// The IPC frame supplies the kind tag. The host echoes the request ID in its reply.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LlmRequest {
    pub request_id: String,
    /// Each element is the complete serde representation of a
    /// `swage_core::ChatMessage`, including multimodal content and tool replay.
    pub messages: Vec<Value>,
    /// The requested model. Omission selects the host's default.
    pub model: Option<String>,
    pub effort: Option<ResolvedEffort>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub stop_sequences: Option<Vec<String>>,
    pub metadata: Option<Value>,
    /// Provider tool definitions in order. An empty list exposes no tools.
    pub tool_definitions: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct LlmResponse {
    pub request_id: String,
    /// The model that served the request, when known to the host.
    pub model: Option<String>,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub finish_reason: FinishReason,
    pub provider_stop_reason: Option<String>,
    /// Absent when the provider supplied no counts. Reported zeroes are retained.
    pub usage: Option<TokenUsage>,
    /// Estimated cost in USD when reported by the provider.
    pub cost: Option<f64>,
}

pub mod git;

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct SandboxSurface {
    placement_request: placement::PlacementRequest,
    placement_reply: placement::PlacementReply,
    process_exit: placement::ProcessExit,
    worker_startup: worker::WorkerStartup,
    llm_request: LlmRequest,
    llm_response: LlmResponse,
    git_request: git::GitRequest,
    git_reply: git::GitReply,
}
