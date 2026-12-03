//! The three translations an isolate supplies for a JSON model endpoint.
//!
//! Rust reads the catalogue with GET and posts the body returned by
//! `request` to the completion route. Both routes are relative to the
//! configured endpoint. Transport, credentials, cancellation and the record
//! of the body actually sent belong to the host. Each successful HTTP
//! response is one JSON document.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use crate::client::settings::DiscoveredModel;
use crate::provider::{
    EffortControl, FinishReason, TokenUsage, ToolCall, message::ProviderMessage,
};

/// The input to `request`. Messages retain their content parts, reasoning,
/// tool calls and correlated results in Swage's lossless conversation shape.
#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderInput {
    /// The selected, provider-local model id.
    pub model: String,
    pub messages: Vec<ProviderMessage>,
    #[ts(type = "unknown[]")]
    pub tool_definitions: Vec<Value>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub stop_sequences: Option<Vec<String>>,
    pub effort: Option<EffortControl>,
    /// The generation preset's free-form `metadata`, for the adapter to put
    /// where its endpoint takes it; absent when the preset sets none.
    #[ts(optional, type = "unknown")]
    pub metadata: Option<Value>,
}

/// Ordered model output. Tool calls pass to the turn's normal dispatcher.
#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderOutput {
    Text {
        content: String,
    },
    Reasoning {
        content: String,
        #[ts(optional, type = "unknown")]
        details: Option<Value>,
    },
    ToolCall(ToolCall),
}

/// What `reply` reads from one successful completion. Usage is absent
/// when the endpoint gave no counts. The host supplies attempt evidence.
#[derive(Debug, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderReply {
    pub output: Vec<ProviderOutput>,
    pub finish_reason: FinishReason,
    pub provider_stop_reason: Option<String>,
    pub usage: Option<TokenUsage>,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PluginProviderSurface {
    models: Vec<DiscoveredModel>,
    request_input: ProviderInput,
    reply: ProviderReply,
}
