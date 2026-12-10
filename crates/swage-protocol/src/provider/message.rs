//! Lossless conversation messages used in completion requests.

use std::str::FromStr;

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use ts_rs::TS;
use uuid::Uuid;

use super::ToolCall;

/// Role of a participant in a conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    /// Tool result messages — produced by the execution layer after a tool invocation.
    Tool,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("unknown chat role: {value}")]
pub struct RoleParseError {
    value: String,
}

impl RoleParseError {
    fn new(value: impl Into<String>) -> Self {
        Self {
            value: value.into(),
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        write!(f, "{s}")
    }
}

impl FromStr for Role {
    type Err = RoleParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "system" => Ok(Role::System),
            "user" => Ok(Role::User),
            "assistant" => Ok(Role::Assistant),
            "tool" => Ok(Role::Tool),
            other => Err(RoleParseError::new(other)),
        }
    }
}

/// A single piece of content within a message — text or image reference.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    /// Plain text content.
    Text { text: String },

    /// Reference to an image by URL.
    ///
    /// An empty URL is representable but semantically invalid — providers
    /// will reject it. Callers should validate before sending.
    ImageUrl { url: String },
}

/// A single message in a conversation, potentially containing multimodal content.
///
/// The `content` field holds structured `ContentPart`s for text and image input.
/// Tool replay is carried in a provider-neutral shape so adapters do not need
/// to reverse-engineer another provider's wire blocks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ProviderMessage {
    /// Provider-independent message identifier.
    pub id: Uuid,
    /// Who sent the message.
    pub role: Role,
    /// Content parts — may be empty for messages that only carry tool calls.
    pub content: Vec<ContentPart>,
    /// When the message was created (UTC).
    pub created_at: DateTime<Utc>,
    /// Optional display name for the participant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Identifies which tool call this message responds to (Role::Tool messages).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Tool calls requested by the assistant.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    /// Provider-neutral replay of a tool-use round.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub tool_replay: Option<Vec<ToolReplayPart>>,
    /// The reasoning that led to this assistant message, as its provider
    /// returned it, to be sent back to the model that produced it.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    #[ts(optional, as = "Option<_>")]
    pub reasoning: Vec<NativeReasoning>,
    /// Reasoning a step before the model call supplied for this assistant
    /// message: text a plugin wrote, or that another model call produced.
    /// An adapter sends it in its provider's own form where the model
    /// accepts supplied reasoning, and leaves it out otherwise.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub supplied_reasoning: Option<String>,
    /// Whether this user message is material delivered to the agent — a
    /// delegated agent's result, a notice from the platform — and not
    /// someone's message to it. `role` cannot say so: a provider accepts
    /// such material on no other role. The mark is read on the user role
    /// alone, where an unmarked message is one addressed to the agent. A
    /// plugin's step receives the mark and may set it on a message of its
    /// own; no provider is sent it, and no adapter is handed it.
    #[serde(default, skip_serializing_if = "is_false")]
    #[ts(optional, as = "Option<_>")]
    pub delivered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolReplayPart {
    Text {
        text: String,
    },
    ToolCall {
        call_id: String,
        name: String,
        #[ts(type = "unknown")]
        arguments: serde_json::Value,
    },
    ToolResult {
        call_id: String,
        content: String,
        #[serde(default, skip_serializing_if = "is_false")]
        #[ts(optional, as = "Option<_>")]
        is_error: bool,
        /// Images the tool returned with its result. `content` names where
        /// each is saved, so a model that is not sent an image still reads
        /// that reference.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        #[ts(optional, as = "Option<_>")]
        images: Vec<ToolResultImage>,
    },
}

/// An image a tool returned with its result, saved as a file.
///
/// The image travels to the model only while `data` holds its bytes: a model
/// that reads images is sent the most recent ones in its provider's own form,
/// and every other image is read as the text in the result naming `path`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[ts(optional_fields = nullable)]
pub struct ToolResultImage {
    /// Where the image is saved, as the tool's result names it.
    pub path: String,
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`, read from the
    /// file's own bytes.
    pub media_type: String,
    /// The image's size in pixels, where its header gives it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// The image's bytes, base64-encoded, while it is carried to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

impl ToolResultImage {
    /// The image as an inline `data:` URL, where its bytes are carried.
    pub fn data_url(&self) -> Option<String> {
        self.data
            .as_ref()
            .map(|data| format!("data:{};base64,{data}", self.media_type))
    }
}

/// A model's reasoning as its provider returned it, kept whole so that a
/// later request can send it back to the same model in the provider's own
/// form: a signed thinking block, or a reasoning item with its encrypted
/// content. An adapter sends it only where the format is its own and the
/// request goes to the model that produced it, and leaves it out otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
pub struct NativeReasoning {
    pub format: NativeReasoningFormat,
    /// The configured provider whose model produced it.
    pub provider: String,
    /// The model id the request that produced it named.
    pub model: String,
    /// The provider's own block or item, unchanged.
    #[ts(type = "unknown")]
    pub item: serde_json::Value,
}

/// The provider form a [`NativeReasoning`] item is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
pub enum NativeReasoningFormat {
    /// A `thinking` or `redacted_thinking` content block of the Anthropic
    /// Messages API.
    AnthropicMessages,
    /// A `reasoning` output item of the OpenAI Responses API.
    OpenaiResponses,
    /// The reasoning fields of a Chat Completions assistant message —
    /// `reasoning_content`, `reasoning` and `reasoning_details` — under the
    /// names the provider returned them in.
    ChatCompletions,
    /// A `thoughtSignature` of the Gemini API, with the function call it
    /// came on (`call_id`), or, where it came on a text part, that part's
    /// `text` and `text_from_end`, how many bytes from the part's start to
    /// the end of the response's text.
    GoogleGenerateContent,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "Serde passes the field by reference"
)]
pub(crate) fn is_false(value: &bool) -> bool {
    !*value
}
