//! Provider-neutral vocabulary shared by the turn and provider adapters.

pub mod message;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

use crate::client::settings::Effort;

/// Token usage statistics.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

/// Reason the model stopped generating tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Natural end of response.
    Stop,
    /// Hit the max_tokens limit.
    Length,
    /// Model chose to invoke a tool.
    ToolUse,
    /// The provider explicitly refused the request.
    Refusal,
    /// Content was filtered by safety systems.
    ContentFilter,
    /// Reason not recognised or not provided.
    Unknown,
}

/// A specific invocation of a tool by the model.
///
/// `call_id` is assigned by the provider and used to correlate this call
/// with its `ToolResult` across async execution boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ToolCall {
    /// Provider-assigned identifier; links this call to its result.
    pub call_id: String,
    pub name: String,
    /// Arguments the model supplied, matching the tool's `input_schema`.
    #[ts(type = "unknown")]
    pub arguments: serde_json::Value,
}

/// The outcome of executing a tool call.
///
/// `is_error` distinguishes a tool that ran but produced an error message
/// (e.g. command not found, permission denied) from one that succeeded.
/// Both cases carry a `content` string the model can read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ToolResult {
    /// Matches the `call_id` on the originating `ToolCall`.
    pub call_id: String,
    pub content: String,
    /// True when the tool execution failed; false on success.
    pub is_error: bool,
}

/// The control a provider adapter puts on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EffortControl {
    /// A named level the model accepts natively.
    Level { level: Effort },
    /// A numeric thinking budget, for a model whose control is a budget.
    Budget { tokens: u32 },
    /// Reasoning switched off through the model's own disable.
    Disabled,
    /// Reasoning switched on, for a model whose control is only a switch:
    /// it reasons at its own depth, since it takes no level.
    Enabled,
    /// No control sent: the model declares none.
    Omitted,
}

/// The outcome of resolving an intent against a capability — what was
/// asked, what is sent, and whether the two differ.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ResolvedEffort {
    /// The intent as chosen.
    pub requested: Effort,
    /// The control the adapter sends.
    pub control: EffortControl,
    /// When the control expresses a different level from the request —
    /// a clamp, or `off` on a model that cannot disable — the level the
    /// control stands for; `None` when the request was honoured as is.
    pub clamped_to: Option<Effort>,
    /// A one-line account of any substitution, for the record.
    pub note: Option<String>,
    /// The fields the model names for its effort, where it names any; the
    /// control decides which of them the request writes. Absent, the
    /// adapter's own field carried the control.
    // Boxed: seldom set, and this record rides inside every turn's futures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, as = "Option<_>")]
    pub parameters: Option<Box<crate::client::settings::EffortParameters>>,
}

impl ResolvedEffort {
    /// The named level the request serves the model at: the level the
    /// control stands for, `off` where it switches reasoning off, and
    /// `None` where no level reaches the model — no control is sent, or a
    /// switch turns reasoning on at the model's own depth.
    pub fn served_level(&self) -> Option<Effort> {
        match self.control {
            EffortControl::Omitted | EffortControl::Enabled => None,
            EffortControl::Level { .. }
            | EffortControl::Budget { .. }
            | EffortControl::Disabled => Some(self.clamped_to.unwrap_or(self.requested)),
        }
    }
}

/// Where a resolved output limit came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum OutputLimitSource {
    /// The request's own value: a generation preset, or a bounded job's cap.
    Caller,
    /// The catalogue entry's `capabilities.output_limit`.
    Catalogue,
    /// What the provider's model listing declares for the model.
    Listing,
    /// The provider adapter's account of the model's documented limit.
    Adapter,
}

/// The output limit a request carries, and where it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ResolvedOutputLimit {
    pub tokens: u32,
    pub source: OutputLimitSource,
}

/// Content-free evidence describing one provider streaming response.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderResponseWitness {
    pub http_status: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    #[ts(optional, as = "Option<_>")]
    pub content_blocks: Vec<ProviderContentBlockWitness>,
}

/// Shape and size of provider content blocks without retaining their content.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
pub struct ProviderContentBlockWitness {
    pub block_type: String,
    pub count: u32,
    #[ts(type = "number")]
    pub bytes: u64,
}
