//! Inputs, context and host calls for an isolate plugin.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::PluginCallContext;
use crate::client::plugin::{PluginSettingValue, ReplyControlResult};
use crate::provider::FinishReason;

pub type PluginSettings = BTreeMap<String, BTreeMap<String, PluginSettingValue>>;

/// Second argument to each handler. Provider translations get the settings
/// snapshot without the fields of a session call.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[serde(untagged)]
pub enum PluginHandlerContext {
    Session {
        #[serde(flatten)]
        call: PluginCallContext,
        settings: PluginSettings,
    },
    Provider {
        settings: PluginSettings,
    },
}

/// The stored assistant reply and the optional text submitted with its control.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ReplyControlInput {
    pub message_id: Uuid,
    pub content: String,
    pub text: Option<String>,
}

/// The text messages accepted by `swage.complete`.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum CompletionRole {
    System,
    User,
    Assistant,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct PluginCompletionMessage {
    pub role: CompletionRole,
    pub content: String,
}

/// Request for a plain model completion. Omitted or null generation
/// options use the session provider's defaults.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct PluginCompletionRequest {
    pub messages: Vec<PluginCompletionMessage>,
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
}

/// A reply to `swage.complete`. Null token counts denote unreported usage.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct PluginCompletionReply {
    pub content: String,
    pub model: String,
    pub input_tokens: Option<u32>,
    pub output_tokens: Option<u32>,
    pub cost: Option<f64>,
    pub finish_reason: FinishReason,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_stop_reason: Option<String>,
}

/// Notes returned by a succession filler or passed between its after steps.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct SuccessionSummary {
    pub summary: String,
}

#[derive(JsonSchema)]
#[allow(dead_code)]
pub struct PluginIsolateSurface {
    handler_context: PluginHandlerContext,
    reply_control_input: ReplyControlInput,
    reply_control_result: ReplyControlResult,
    /// Argument to swage.readSecret(name), the name declared in plugin.toml.
    read_secret_request: String,
    /// Successful result of swage.readSecret, delivered as text to this isolate.
    read_secret_reply: String,
    completion_request: PluginCompletionRequest,
    completion_reply: PluginCompletionReply,
    succession_summary: SuccessionSummary,
}
