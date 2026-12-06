//! Inputs, context and host calls for an isolate plugin.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;
use uuid::Uuid;

use super::PluginCallContext;
use crate::client::plugin::{PluginSettingValue, ReplyControlResult};
use crate::provider::{FinishReason, ToolCall, ToolResult};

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

/// The model's reply for one round of a turn, whole: what a step after the
/// model call receives, and what it returns for the turn to go on with.
///
/// The person is shown `text` as the step returns it, and it is what the
/// record keeps and what later rounds and turns read back as the model's
/// words. Nothing of the round reaches the person before the step has
/// returned. A step that fails leaves the reply as it received it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct ModelReply {
    pub text: String,
    /// The calls the reply asks for, none of them run yet. The host runs the
    /// calls returned, each checked under the session's grants and approvals
    /// as if the model had raised it, so a step may drop a call, rewrite one
    /// or add one. Each `call_id` is unique in the reply; a call kept from
    /// the model keeps its id. Where the list arrives empty because nothing
    /// would run a call after this step, it returns empty.
    pub tool_calls: Vec<crate::provider::ToolCall>,
    /// Why the model stopped, as the provider reported it. Returned
    /// unchanged: a reply cut short at `length` or `content_filter` ends
    /// its turn incomplete whatever the step returns.
    pub finish_reason: FinishReason,
}

/// Notes returned by a succession filler or passed between its after steps.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, TS)]
pub struct SuccessionSummary {
    pub summary: String,
}

/// The host composes the brief from an attended conversation or an operator
/// instruction. The serving curator definition supplies its prompt and tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct CuratorInput {
    pub brief: String,
}

/// The reply to a curation pass. After steps may edit the reply. The session,
/// turn and ordered page references must match the host's record of the pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct CuratorOutput {
    pub curator_session_id: Uuid,
    pub turn_id: Uuid,
    pub reply: String,
    /// Successful memory_write references in call order.
    pub entries_written: Vec<String>,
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
    /// Passed to and returned by each step after the model call.
    model_call_output: ModelReply,
    succession_summary: SuccessionSummary,
    /// A rewrite keeps the provider's call_id. The host checks the final
    /// name and arguments under the serving session's grants and approvals.
    tool_dispatch_input: ToolCall,
    /// The result returned to the model. The host retains the call identity,
    /// execution status and audit record when an after step edits the text.
    tool_dispatch_output: ToolResult,
    curator_input: CuratorInput,
    curator_output: CuratorOutput,
}
