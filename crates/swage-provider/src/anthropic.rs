use std::collections::BTreeMap;
use std::pin::Pin;
use swage_protocol::plugin::provider_call::ProviderCallPurpose;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use reqwest::header::{HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
#[cfg(test)]
use swage_core::ToolResult;
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, ContentPart, EffortCapability,
    EffortControl, FinishReason, NativeReasoning, NativeReasoningFormat,
    ProviderAttemptDestination, ProviderContentBlockWitness, ProviderError,
    ProviderResponseWitness, Role, StreamChunk, TokenUsage, ToolCall, ToolCompletionRequest,
    ToolCompletionResponse, ToolReplayPart,
};

use crate::http::{HttpClient, SseEvent, StreamResponseMetadata, request_destination};
use crate::provider::{
    ArgumentReader, CallObservation, CallReport, LlmProvider, ProviderConfig, ReasoningOrigin,
    settled_arguments, spawn_stream_forwarder, stream_ended_early,
};
use swage_config::effort_control::{
    anthropic_effort_capability as model_effort_capability, matches_anthropic_model_id,
};

/// The name this adapter's reasoning is kept under when its configuration
/// names no provider.
const ADAPTER: &str = "anthropic";

const ANTHROPIC_API_VERSION: &str = "2023-06-01";
const ANTHROPIC_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_MESSAGES_PATH: &str = "/v1/messages?beta=true";
const ANTHROPIC_COUNT_TOKENS_PATH: &str = "/v1/messages/count_tokens";

/// Native-harness request material that Swage cannot reproduce honestly.
///
/// This is provider audit data, not model-facing context. An OPEN entry is an
/// unpermitted mismatch, not an admitted harness-parity divergence.
const ANTHROPIC_REQUEST_DIVERGENCES: &[(&str, &str)] = &[
    (
        "swage_supplied",
        "thinking and output_config express the Swage-resolved effort control",
    ),
    (
        "dynamic_vendor_context",
        "context_management is injected by the vendor harness at request time",
    ),
    (
        "dynamic_vendor_context",
        "native metadata identifiers are generated from vendor session and account state",
    ),
    (
        "swage_supplied",
        "max_tokens is the caller's value when present, else the model's documented or API-stated output limit, else the largest documented limit, lowered to the limit the API states if it refuses that",
    ),
    (
        "swage_supplied",
        "cache_control marks the system prompt, the message before the latest reply and the last message as prompt-cache breakpoints, each kept for an hour",
    ),
];

/// The cache lifetimes the Messages API sells, in seconds: its five
/// minutes and the hour a breakpoint can ask for.
const WRITE_LIFETIMES: (u32, u32) = (300, 3600);

/// `usage` with the Messages API's cache terms: the lifetime its writes
/// got, and a read restarting the lifetime of what it read, as Anthropic
/// documents its cache refreshed each time cached content is used.
fn with_cache_terms(usage: TokenUsage) -> TokenUsage {
    let reported =
        usage.cache_read_input_tokens.is_some() || usage.cache_write_input_tokens.is_some();
    usage
        .with_lifetimes(WRITE_LIFETIMES.0, WRITE_LIFETIMES.1)
        .with_lifetime_renewed_by_reads(reported.then_some(true))
}

/// The breakpoint each marked block carries. The Messages API reads from
/// its prompt cache only what a request marks, and keeps a marked prefix
/// for the lifetime the marker names: five minutes unless an hour is
/// asked for. An hour costs twice the input price for what is written,
/// where five minutes costs 1.25 times, and reading costs a tenth either
/// way; reading restarts the lifetime. A person's conversation often rests
/// longer than five minutes between turns, and whatever is forked from it
/// once it has fallen quiet reads it from the cache only while the cache
/// lasts, so a request asks for the hour: a pause of up to an hour then
/// costs the extra 0.75 of each newly written token, where five minutes
/// would write the whole conversation again at 1.25.
pub(crate) fn cache_breakpoint() -> serde_json::Value {
    serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
}

/// The lifetime, in seconds, each breakpoint asks for.
pub(crate) const BREAKPOINT_LIFETIME_SECONDS: u32 = WRITE_LIFETIMES.1;

/// Mark where a request's prompt cache is read and written, returning the
/// system prompt as the block that carries its breakpoint. Three
/// breakpoints are set, within the API's four: the system prompt, which
/// with the tools before it opens every request of a conversation; the
/// message before the latest reply, which the request before this one
/// ended on and wrote, so that it is read back; and the last message, which
/// writes this request's whole prompt for the next. A thinking block takes
/// no breakpoint, so a message's last other block carries it.
fn mark_cache_breakpoints(
    system: Option<String>,
    messages: &mut [AnthropicMessage],
) -> Option<Vec<serde_json::Value>> {
    let latest_reply = messages
        .iter()
        .rposition(|message| message.role == "assistant");
    let before_reply = latest_reply.and_then(|reply| reply.checked_sub(1));
    for position in [before_reply, messages.len().checked_sub(1)]
        .into_iter()
        .flatten()
    {
        let mut blocks = messages[position].content.take_blocks();
        if let Some(block) = blocks.iter_mut().rev().find(|block| {
            !matches!(
                block.get("type").and_then(serde_json::Value::as_str),
                Some("thinking" | "redacted_thinking")
            )
        }) {
            block["cache_control"] = cache_breakpoint();
        }
        messages[position].content = MessageContent::Blocks(blocks);
    }
    system.map(|text| {
        vec![serde_json::json!({
            "type": "text",
            "text": text,
            "cache_control": cache_breakpoint(),
        })]
    })
}

// ---------------------------------------------------------------------------
// Anthropic wire types
// ---------------------------------------------------------------------------

/// Request body for POST /v1/messages.
#[derive(Serialize)]
struct MessagesRequest {
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<AnthropicOutputConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<AnthropicThinkingConfig>,
    messages: Vec<AnthropicMessage>,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_sequences: Option<Vec<String>>,
    /// The system prompt as one text block, carrying a cache breakpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stream: Option<bool>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool>,
}

#[derive(Serialize)]
struct AnthropicOutputConfig {
    effort: &'static str,
}

/// The `thinking` control. Adaptive thinking pairs with a named
/// `output_config.effort`; `disabled` is the model's true off switch.
#[derive(Serialize)]
struct AnthropicThinkingConfig {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    display: Option<&'static str>,
}

/// The Messages API's largest `max_tokens` for the model ids and aliases
/// Anthropic documents at platform.claude.com/docs/en/models/overview and its
/// linked model pages (read 2026-10-19): 128K on the listed 5-generation ids,
/// Opus 4.6–4.8 and Sonnet 4.6; 64K on Opus 4.5 and Haiku 4.5. An id matches
/// exactly or with a dated snapshot suffix (`-` and eight ASCII digits).
/// `None` for a model the table does not name. A limit the API states for a
/// model stands over this figure (`AnthropicProvider::max_tokens_for`).
pub(crate) fn anthropic_output_limit(model: &str) -> Option<u32> {
    const DOCUMENTED: &[(&str, u32)] = &[
        ("claude-fable-5-1", 128_000),
        ("claude-fable-5", 128_000),
        ("claude-mythos-5-1", 128_000),
        ("claude-mythos-5", 128_000),
        ("claude-opus-5-5", 128_000),
        ("claude-opus-5", 128_000),
        ("claude-sonnet-5-5", 128_000),
        ("claude-sonnet-5", 128_000),
        ("claude-haiku-5-5", 128_000),
        ("claude-opus-4-8", 128_000),
        ("claude-opus-4-7", 128_000),
        ("claude-opus-4-6", 128_000),
        ("claude-sonnet-4-6", 128_000),
        ("claude-opus-4-5", 64_000),
        ("claude-opus-4-5@20251101", 64_000),
        ("claude-haiku-4-5", 64_000),
        ("claude-haiku-4-5@20251001", 64_000),
    ];
    let model = model.trim().to_ascii_lowercase();
    DOCUMENTED
        .iter()
        .find(|(id, _)| matches_anthropic_model_id(&model, id))
        .map(|(_, limit)| *limit)
}

// Sampling controls are accepted by older Claude models. Opus 4.7 and
// later models can reject non-default settings with HTTP 400.
fn anthropic_temperature(
    model: &str,
    requested: Option<f64>,
    thinking: Option<&AnthropicThinkingConfig>,
) -> Option<f64> {
    const SUPPORTS_TEMPERATURE: &[&str] = &[
        "claude-opus-4-6",
        "claude-sonnet-4-6",
        "claude-opus-4-5",
        "claude-sonnet-4-5",
        "claude-haiku-4-5",
        "claude-opus-4-1",
        "claude-opus-4",
        "claude-sonnet-4",
    ];
    let model = model.trim().to_ascii_lowercase();
    requested.filter(|_| {
        thinking.is_none_or(|config| config.kind == "disabled")
            && SUPPORTS_TEMPERATURE
                .iter()
                .any(|id| matches_anthropic_model_id(&model, id))
    })
}

/// The `max_tokens` sent for a model whose limit is not yet known, when the
/// caller set none of its own: the largest limit Anthropic documents for any
/// model. A model that allows less refuses it with a statement of its own
/// limit (`api_stated_output_limit`), which the adapter keeps as the model's
/// limit (`output_limit`); the retry layer sends the request again as an
/// attempt of its own, so each attempt's record carries what it sent.
const ANTHROPIC_UNKNOWN_MODEL_OUTPUT_REQUEST: u32 = 128_000;

/// The output limit the Messages API states for the model when it refuses a
/// `max_tokens` above it: a 400 whose message reads `max_tokens: <asked> >
/// <limit>, which is the maximum allowed number of output tokens for
/// <model>`. `None` for any other error.
fn api_stated_output_limit(error: &ProviderError) -> Option<u32> {
    const STATEMENT: &str = ", which is the maximum allowed number of output tokens";
    let ProviderError::HttpError { status: 400, body } = error else {
        return None;
    };
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| value["error"]["message"].as_str().map(str::to_owned))
        .unwrap_or_else(|| body.clone());
    let stated = &message[..message.find(STATEMENT)?];
    let digits_start = stated
        .rfind(|c: char| !c.is_ascii_digit())
        .map_or(0, |index| index + 1);
    stated[digits_start..]
        .parse()
        .ok()
        .filter(|&limit| limit > 0)
}

/// The output limits the Messages API has stated for models, keyed by
/// normalised model id, so that only the first request for such a model is
/// refused. A stated limit is the endpoint's own word, so it stands over the
/// documented table's figure for a model that table names.
#[derive(Default)]
pub struct StatedOutputLimits(std::sync::Mutex<std::collections::HashMap<String, u32>>);

impl StatedOutputLimits {
    fn key(model: &str) -> String {
        model.trim().to_ascii_lowercase()
    }

    pub fn get(&self, model: &str) -> Option<u32> {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&Self::key(model))
            .copied()
    }

    /// Keep the limit a refusal states as the model's, when the refused
    /// `max_tokens` was the adapter's own choice (the caller set none) and
    /// the statement asks for less. A caller's own limit is never replaced.
    fn learn_from_refusal(
        &self,
        caller: Option<u32>,
        body: &MessagesRequest,
        error: &ProviderError,
    ) {
        if caller.is_some() {
            return;
        }
        if let Some(stated) =
            api_stated_output_limit(error).filter(|&stated| stated < body.max_tokens)
        {
            self.0
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .entry(Self::key(&body.model))
                .and_modify(|limit| *limit = (*limit).min(stated))
                .or_insert(stated);
        }
    }
}

/// The two Anthropic request fields a resolved effort becomes. Adapters
/// express the resolved `control` only — the intent has already been
/// reconciled with the declared capability, so a level here is one the
/// wire accepts. A level travels with adaptive thinking except on a model
/// that refuses `"adaptive"` (Opus 4.5, per the thinking page's per-model
/// table), where the level is sent alone.
fn anthropic_effort_controls(
    control: EffortControl,
    model: &str,
) -> (
    Option<AnthropicOutputConfig>,
    Option<AnthropicThinkingConfig>,
) {
    match control {
        EffortControl::Level { level } => (
            Some(AnthropicOutputConfig {
                effort: level.as_str(),
            }),
            accepts_adaptive_thinking(model).then_some(AnthropicThinkingConfig {
                kind: "adaptive",
                display: Some("omitted"),
            }),
        ),
        EffortControl::Disabled => (
            None,
            Some(AnthropicThinkingConfig {
                kind: "disabled",
                display: None,
            }),
        ),
        // A switch-only control is never served to this adapter
        // (`Protocol::carries_effort`).
        EffortControl::Budget { .. } | EffortControl::Enabled | EffortControl::Omitted => {
            (None, None)
        }
    }
}

fn accepts_adaptive_thinking(model: &str) -> bool {
    const REFUSES_ADAPTIVE: &[&str] = &["claude-opus-4-5", "claude-opus-4-5@20251101"];
    let model = model.trim().to_ascii_lowercase();
    !REFUSES_ADAPTIVE
        .iter()
        .any(|id| matches_anthropic_model_id(&model, id))
}

/// Request body for POST /v1/messages/count_tokens — the messages-request
/// material with no generation parameters: the endpoint counts what the
/// model would read, so max_tokens, streaming, and effort have no meaning
/// here and must not be sent.
#[derive(Serialize)]
struct CountTokensRequest {
    model: String,
    messages: Vec<AnthropicMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<AnthropicTool>,
}

/// Successful response body from POST /v1/messages/count_tokens.
#[derive(Deserialize)]
struct CountTokensResponse {
    input_tokens: u64,
}

/// Wire representation of a tool definition for the Anthropic API.
#[derive(Serialize)]
struct AnthropicTool {
    name: String,
    description: String,
    input_schema: serde_json::Value,
}

/// Message content — either plain text or a sequence of typed content blocks.
///
/// Simple messages use `Text`; tool result messages require `Blocks` because
/// Anthropic expects `content: [{ type: "tool_result", ... }]`.
#[derive(Serialize)]
#[serde(untagged)]
enum MessageContent {
    /// Plain text content — serialises as a JSON string.
    Text(String),
    /// Multi-block content — serialises as a JSON array.
    Blocks(Vec<serde_json::Value>),
}

impl MessageContent {
    /// The content as blocks, a plain text becoming one text block.
    fn into_blocks(self) -> Vec<serde_json::Value> {
        match self {
            Self::Text(text) => vec![serde_json::json!({ "type": "text", "text": text })],
            Self::Blocks(blocks) => blocks,
        }
    }

    fn take_blocks(&mut self) -> Vec<serde_json::Value> {
        std::mem::replace(self, Self::Blocks(Vec::new())).into_blocks()
    }
}

#[derive(Serialize)]
pub(crate) struct AnthropicMessage {
    role: String,
    content: MessageContent,
}

/// Successful response body from POST /v1/messages.
#[derive(Deserialize)]
struct MessagesResponse {
    model: Option<String>,
    content: Vec<ContentBlock>,
    usage: Option<ApiUsage>,
    /// Reason the model stopped — "end_turn", "tool_use", "max_tokens", or similar.
    stop_reason: Option<String>,
}

/// A content block within an Anthropic messages response.
///
/// Responses may mix text and tool_use blocks — for example, the model may
/// emit a short explanation before issuing a tool call. The `#[serde(tag)]`
/// discriminant matches Anthropic's `type` field.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ContentBlock {
    /// Plain text generated by the model.
    Text { text: String },
    /// A tool call issued by the model.
    ToolUse {
        /// Provider-assigned call ID used to correlate with tool results.
        id: String,
        name: String,
        /// Parsed argument object for the tool.
        input: serde_json::Value,
    },
    /// Reasoning blocks carry no completion text or tool invocation.
    #[serde(alias = "redacted_thinking")]
    Thinking {},
}

#[derive(Deserialize, Default)]
struct ApiUsage {
    input_tokens: Option<u32>,
    output_tokens: Option<u32>,
    #[serde(default)]
    cache_creation_input_tokens: Option<u32>,
    #[serde(default)]
    cache_read_input_tokens: Option<u32>,
    #[serde(default)]
    cache_creation: Option<CacheCreation>,
}

/// The writes a reply's usage splits by the lifetime each got.
#[derive(Deserialize, Clone, Copy)]
struct CacheCreation {
    #[serde(default)]
    ephemeral_1h_input_tokens: Option<u32>,
}

impl ApiUsage {
    /// Everything the model read: `input_tokens` counts only what came after
    /// the last cache breakpoint, beside the prompt written to and read from
    /// the cache.
    fn read_tokens(&self) -> Option<u32> {
        match (
            self.cache_creation_input_tokens,
            self.cache_read_input_tokens,
        ) {
            // Servers without cache reporting give the whole input here.
            (None, None) => self.input_tokens,
            (Some(written), Some(read)) => {
                self.input_tokens?.checked_add(written)?.checked_add(read)
            }
            _ => None,
        }
    }

    fn token_usage(&self) -> TokenUsage {
        with_cache_terms(
            TokenUsage::reported(self.read_tokens(), self.output_tokens).with_cache(
                self.cache_read_input_tokens,
                self.cache_creation_input_tokens,
                self.cache_creation
                    .and_then(|creation| creation.ephemeral_1h_input_tokens),
            ),
        )
    }
}

// ---------------------------------------------------------------------------
// SSE event payload shapes (streaming)
// ---------------------------------------------------------------------------

/// `content_block_start` event — announces a new content block (text or tool_use).
#[derive(Deserialize)]
struct ContentBlockStartPayload {
    index: Option<u32>,
    content_block: ContentBlockInfo,
}

/// Block metadata within `content_block_start`.
#[derive(Deserialize)]
struct ContentBlockInfo {
    #[serde(rename = "type")]
    block_type: String,
    /// Present when block_type is "tool_use" — the provider-assigned call ID.
    id: Option<String>,
    /// Present when block_type is "tool_use" — the tool name.
    name: Option<String>,
    input: Option<serde_json::Value>,
    /// Present when block_type is "redacted_thinking" — the encrypted thinking.
    data: Option<String>,
}

/// `content_block_delta` event — carries a text delta or partial tool input.
#[derive(Deserialize)]
struct ContentBlockDeltaPayload {
    index: Option<u32>,
    delta: DeltaBlock,
}

#[derive(Deserialize)]
struct DeltaBlock {
    #[serde(rename = "type")]
    block_type: String,
    text: Option<String>,
    thinking: Option<String>,
    /// Present for `signature_delta` — the signature that closes a thinking block.
    signature: Option<String>,
    /// Present for `input_json_delta` — a fragment of the tool's JSON arguments.
    partial_json: Option<String>,
}

/// `message_delta` event — carries output token count.
#[derive(Deserialize)]
struct MessageDeltaPayload {
    delta: Option<MessageDeltaInfo>,
    usage: Option<ApiUsage>,
}

#[derive(Deserialize)]
struct MessageDeltaInfo {
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
struct MessageStartPayload {
    message: MessageStartInfo,
}

#[derive(Deserialize)]
struct MessageStartInfo {
    #[serde(default)]
    model: Option<String>,
    usage: Option<ApiUsage>,
}

/// `error` event payload.
#[derive(Deserialize)]
struct ErrorPayload {
    error: serde_json::Value,
}

struct AnthropicStreamWitness {
    witness: ProviderResponseWitness,
    block_totals: BTreeMap<String, (u32, u64)>,
    visible_text_bytes: u64,
    tool_outputs: u32,
    open_blocks: BTreeMap<u32, String>,
    next_block_index: u32,
    /// The latest reported value of each count, including the uncached
    /// input needed to reconstruct the complete prompt size.
    usage: ApiUsage,
}

impl AnthropicStreamWitness {
    fn new(http_status: u16, request_id: Option<String>) -> Self {
        Self {
            witness: ProviderResponseWitness {
                http_status,
                request_id,
                ..ProviderResponseWitness::default()
            },
            block_totals: BTreeMap::new(),
            visible_text_bytes: 0,
            tool_outputs: 0,
            open_blocks: BTreeMap::new(),
            next_block_index: 0,
            usage: ApiUsage::default(),
        }
    }

    fn report_usage(&mut self, usage: ApiUsage) {
        self.usage.input_tokens = usage.input_tokens.or(self.usage.input_tokens);
        self.usage.output_tokens = usage.output_tokens.or(self.usage.output_tokens);
        self.usage.cache_creation_input_tokens = usage
            .cache_creation_input_tokens
            .or(self.usage.cache_creation_input_tokens);
        self.usage.cache_read_input_tokens = usage
            .cache_read_input_tokens
            .or(self.usage.cache_read_input_tokens);
        self.usage.cache_creation = usage.cache_creation.or(self.usage.cache_creation);
        let mut totals = self.usage.token_usage();
        // Once a cache count arrives, the input reported at message_start
        // is only the uncached part. Withdraw it until we have both parts
        // of the cache breakdown, even if the stream stops here.
        if self.usage.input_tokens.is_some() && totals.input_tokens.is_none() {
            totals.retract(swage_core::TokenCount::Input);
        }
        self.witness.usage = Some(totals);
    }

    fn observe(&mut self, event: &SseEvent) -> Result<(), serde_json::Error> {
        let event_type = event.event_type.as_deref();
        match event_type {
            Some("message_start") => {
                if let Ok(payload) = serde_json::from_str::<MessageStartPayload>(&event.data) {
                    if let Some(model) = payload
                        .message
                        .model
                        .filter(|model| !model.trim().is_empty())
                    {
                        self.witness.model = Some(model);
                    }
                    if let Some(usage) = payload.message.usage {
                        self.report_usage(usage);
                    }
                }
            }
            Some("content_block_start") => {
                if let Ok(payload) = serde_json::from_str::<ContentBlockStartPayload>(&event.data) {
                    let index = payload.index.unwrap_or(self.next_block_index);
                    self.next_block_index = self.next_block_index.max(index.saturating_add(1));
                    self.open_blocks
                        .insert(index, payload.content_block.block_type.clone());
                    let totals = self
                        .block_totals
                        .entry(payload.content_block.block_type)
                        .or_default();
                    totals.0 += 1;
                }
            }
            Some("content_block_delta") => {
                if let Ok(payload) = serde_json::from_str::<ContentBlockDeltaPayload>(&event.data) {
                    let bytes = match payload.delta.block_type.as_str() {
                        "text_delta" => {
                            let bytes = payload.delta.text.as_deref().unwrap_or("").len() as u64;
                            self.visible_text_bytes += bytes;
                            bytes
                        }
                        "input_json_delta" => {
                            payload.delta.partial_json.as_deref().unwrap_or("").len() as u64
                        }
                        _ => payload.delta.thinking.as_deref().unwrap_or("").len() as u64,
                    };
                    let block_type = payload
                        .index
                        .and_then(|index| self.open_blocks.get(&index))
                        .or_else(|| {
                            (self.open_blocks.len() == 1)
                                .then(|| self.open_blocks.values().next())
                                .flatten()
                        });
                    if let Some(block_type) = block_type {
                        self.block_totals.entry(block_type.clone()).or_default().1 += bytes;
                    }
                }
            }
            Some("content_block_stop") => {
                #[derive(Deserialize)]
                struct Stop {
                    index: Option<u32>,
                }
                let index = serde_json::from_str::<Stop>(&event.data)
                    .ok()
                    .and_then(|stop| stop.index)
                    .or_else(|| {
                        (self.open_blocks.len() == 1)
                            .then(|| self.open_blocks.keys().next().copied())
                            .flatten()
                    });
                if let Some(index) = index {
                    self.open_blocks.remove(&index);
                }
            }
            Some("message_delta") => {
                let payload: MessageDeltaPayload = serde_json::from_str(&event.data)?;
                if let Some(usage) = payload.usage {
                    self.report_usage(usage);
                }
                if let Some(stop_reason) = payload.delta.and_then(|delta| delta.stop_reason) {
                    self.witness.stop_reason = Some(stop_reason);
                }
            }
            Some(_) => {}
            None => {}
        }
        if let Some(event_type) = event_type {
            self.witness.terminal_event = Some(event_type.to_owned());
        }
        Ok(())
    }

    fn record_tool_output(&mut self) {
        self.tool_outputs += 1;
    }

    fn finish(mut self) -> (ProviderResponseWitness, bool) {
        self.witness.content_blocks = self
            .block_totals
            .into_iter()
            .map(|(block_type, (count, bytes))| ProviderContentBlockWitness {
                block_type,
                count,
                bytes,
            })
            .collect();
        let empty = self.visible_text_bytes == 0 && self.tool_outputs == 0;
        (self.witness, empty)
    }

    fn terminal_chunks(self) -> [StreamChunk; 2] {
        let (witness, empty) = self.finish();
        let terminal = match map_stop_reason(witness.stop_reason.as_deref()) {
            Err(error) => crate::http::failure_chunk(error),
            Ok(reason) if empty && !reason.cuts_off_tool_calls() => StreamChunk::ProviderAnomaly {
                message: "Anthropic stream completed with an empty provider response (no visible text or tool output)"
                    .to_owned(),
            },
            Ok(reason) => StreamChunk::Done { finish_reason: Some(reason) },
        };
        [StreamChunk::ProviderResponseWitness(witness), terminal]
    }

    fn witness_chunk(self) -> StreamChunk {
        StreamChunk::ProviderResponseWitness(self.finish().0)
    }
}

/// `origin` is the provider and model the request went to, for which the
/// stream's thinking is kept.
async fn forward_anthropic_stream(
    metadata: StreamResponseMetadata,
    origin: ReasoningOrigin,
    sse_stream: impl Stream<Item = Result<SseEvent, ProviderError>>,
    tx: tokio::sync::mpsc::UnboundedSender<StreamChunk>,
) {
    tokio::pin!(sse_stream);
    let mut tool_acc = ToolUseAccumulator::new();
    let mut thinking_acc = ThinkingAccumulator::new(origin);
    let mut witness = AnthropicStreamWitness::new(metadata.status, metadata.request_id);
    let mut usage = crate::usage::ReportedUsage::default();
    let mut stopped = false;
    // The stop reason says the reply was refused or cut short, so a call
    // left open or unparsed is no fault of its own.
    let mut cut_off = false;

    while let Some(result) = sse_stream.next().await {
        let sent_tool_calls = witness.tool_outputs > 0;
        let event = match result {
            Err(error) => {
                return crate::http::end_reply(
                    &tx,
                    sse_stream.as_mut(),
                    Some(witness.witness_chunk()),
                    crate::http::failure_chunk(error),
                    metadata.wrapped.as_ref(),
                    sent_tool_calls,
                )
                .await;
            }
            Ok(event) => event.with_payload_type(),
        };

        if let Err(error) = witness.observe(&event) {
            let error = StreamChunk::Error {
                message: format!("failed to parse Anthropic SSE payload: {error}"),
            };
            return crate::http::end_reply(
                &tx,
                sse_stream.as_mut(),
                Some(witness.witness_chunk()),
                error,
                metadata.wrapped.as_ref(),
                sent_tool_calls,
            )
            .await;
        }
        // The stop reason arrives on message_delta, before message_stop.
        if !cut_off
            && event.event_type.as_deref() == Some("message_delta")
            && map_stop_reason(witness.witness.stop_reason.as_deref())
                .map_or(true, |reason| reason.cuts_off_tool_calls())
        {
            cut_off = true;
            if tx.send(StreamChunk::ToolCallsClosed).is_err() {
                return;
            }
        }
        // The caller can stop as soon as it sees usage or output. Give
        // both the recorder and the retry attempt the serving model first.
        if event.event_type.as_deref() == Some("message_start")
            && witness.witness.model.is_some()
            && tx
                .send(StreamChunk::ProviderResponseWitness(
                    witness.witness.clone(),
                ))
                .is_err()
        {
            return;
        }
        if let Some(growth) = witness.witness.usage.clone().and_then(|u| usage.growth(u))
            && tx.send(StreamChunk::Usage(growth)).is_err()
        {
            return;
        }

        if let Some(chunk) = thinking_acc.process_event(&event)
            && tx.send(chunk).is_err()
        {
            return;
        }

        // Once a call's arguments cannot be read, the reply fails or was cut
        // short, so nothing after them is offered as a call.
        let calls_open = !cut_off && tool_acc.unparsed.is_none();
        let progress = calls_open.then(|| tool_acc.process_event(&event)).flatten();
        if calls_open
            && tool_acc.unparsed.is_some()
            && sent_tool_calls
            && tx.send(StreamChunk::ToolCallsClosed).is_err()
        {
            return;
        }
        if let Some(chunk) = progress {
            if matches!(chunk, StreamChunk::Error { .. }) {
                return crate::http::end_reply(
                    &tx,
                    sse_stream.as_mut(),
                    Some(witness.witness_chunk()),
                    chunk,
                    metadata.wrapped.as_ref(),
                    sent_tool_calls,
                )
                .await;
            }
            let ready = match &chunk {
                StreamChunk::ToolPreparing { index, .. } => tool_acc.tools.ready((*index).into()),
                _ => None,
            };
            for part in std::iter::once(chunk).chain(ready) {
                if matches!(
                    part,
                    StreamChunk::ToolUse { .. } | StreamChunk::ToolUseAt { .. }
                ) {
                    witness.record_tool_output();
                }
                if tx.send(part).is_err() {
                    return;
                }
            }
            continue;
        }

        if event.event_type.as_deref() == Some("message_stop") {
            stopped = true;
            break;
        }
        if event.data == crate::http::END_OF_EVENTS {
            break;
        }

        if let Some(chunk) =
            AnthropicProvider::parse_sse_event(thinking_acc.origin.provider_id(), &event)
        {
            if matches!(
                chunk,
                StreamChunk::Error { .. } | StreamChunk::ProviderFailure(_)
            ) {
                return crate::http::end_reply(
                    &tx,
                    sse_stream.as_mut(),
                    Some(witness.witness_chunk()),
                    chunk,
                    metadata.wrapped.as_ref(),
                    sent_tool_calls,
                )
                .await;
            }
            if tx.send(chunk).is_err() {
                return;
            }
        }
    }

    // What the reply comes to is known here; a wrapped reply's rest is read
    // in settling it, within the bound for what it came to.
    // A refusal or limit can leave a block open or its arguments incomplete.
    let unfinished = tool_acc.unparsed.take().or_else(|| {
        (!tool_acc.inputs.is_empty())
            .then(|| "Anthropic stream ended before its tool call finished".to_owned())
    });
    let sent_tool_calls = witness.tool_outputs > 0;
    let [account, terminal] = if let Some(message) = unfinished
        && !cut_off
    {
        [witness.witness_chunk(), StreamChunk::Error { message }]
    } else if !stopped {
        let saw_output = witness.visible_text_bytes > 0 || witness.tool_outputs > 0;
        [
            witness.witness_chunk(),
            stream_ended_early("Anthropic", saw_output),
        ]
    } else {
        witness.terminal_chunks()
    };
    crate::http::end_reply(
        &tx,
        sse_stream.as_mut(),
        Some(account),
        terminal,
        metadata.wrapped.as_ref(),
        sent_tool_calls,
    )
    .await;
}

// ---------------------------------------------------------------------------
// Thinking accumulator
// ---------------------------------------------------------------------------

/// Gathers each `thinking` and `redacted_thinking` block whole, so that it
/// can be sent back to the model as the API returned it.
///
/// A thinking block streams as a start, `thinking_delta` fragments (empty
/// when the request asked for thinking to be omitted) and a closing
/// `signature_delta`; a redacted block arrives whole in its start. Each is
/// emitted as `StreamChunk::NativeReasoning` when its block stops.
struct ThinkingAccumulator {
    origin: ReasoningOrigin,
    pending: Option<PendingThinking>,
}

enum PendingThinking {
    Thinking { thinking: String, signature: String },
    Redacted { data: String },
}

impl ThinkingAccumulator {
    fn new(origin: ReasoningOrigin) -> Self {
        Self {
            origin,
            pending: None,
        }
    }

    /// Unparseable frames are left to the stream's other readers, which
    /// report them.
    fn process_event(&mut self, event: &SseEvent) -> Option<StreamChunk> {
        match event.event_type.as_deref() {
            Some("content_block_start") => {
                let block = serde_json::from_str::<ContentBlockStartPayload>(&event.data)
                    .ok()?
                    .content_block;
                self.pending = match block.block_type.as_str() {
                    "thinking" => Some(PendingThinking::Thinking {
                        thinking: String::new(),
                        signature: String::new(),
                    }),
                    "redacted_thinking" => Some(PendingThinking::Redacted {
                        data: block.data.unwrap_or_default(),
                    }),
                    _ => None,
                };
                None
            }
            Some("content_block_delta") => {
                let Some(PendingThinking::Thinking {
                    thinking,
                    signature,
                }) = &mut self.pending
                else {
                    return None;
                };
                let delta = serde_json::from_str::<ContentBlockDeltaPayload>(&event.data)
                    .ok()?
                    .delta;
                match delta.block_type.as_str() {
                    "thinking_delta" => thinking.push_str(delta.thinking.as_deref().unwrap_or("")),
                    "signature_delta" => {
                        signature.push_str(delta.signature.as_deref().unwrap_or(""));
                    }
                    _ => {}
                }
                None
            }
            Some("content_block_stop") => {
                let item = match self.pending.take()? {
                    PendingThinking::Thinking {
                        thinking,
                        signature,
                    } => serde_json::json!({
                        "type": "thinking",
                        "thinking": thinking,
                        "signature": signature,
                    }),
                    PendingThinking::Redacted { data } => serde_json::json!({
                        "type": "redacted_thinking",
                        "data": data,
                    }),
                };
                Some(StreamChunk::NativeReasoning(
                    self.origin
                        .keep(NativeReasoningFormat::AnthropicMessages, item),
                ))
            }
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Tool-use accumulator
// ---------------------------------------------------------------------------

/// Accumulates tool_use content blocks across multiple SSE events.
///
/// Anthropic streams tool calls as a three-event sequence:
///   1. `content_block_start` with `type: "tool_use"` — carries call_id and name
///   2. `content_block_delta` with `type: "input_json_delta"` — partial JSON fragments
///   3. `content_block_stop` — signals the block is complete
///
/// Gather the JSON fragments by block and emit each complete call once.
struct ToolUseAccumulator {
    /// Some compatible servers omit indexes for sequential blocks.
    next_index: u32,
    /// An empty opening input can be a placeholder. Use it only at
    /// block stop if the provider never streamed arguments.
    inputs: std::collections::BTreeMap<u32, Option<serde_json::Value>>,
    /// Tool block indexes already closed by `content_block_stop`.
    closed: std::collections::BTreeSet<u32>,
    tools: crate::provider::ToolBlocks,
    /// How far each block's streamed arguments have been read.
    readers: std::collections::BTreeMap<u32, ArgumentReader>,
    /// Why a tool_use block's arguments cannot be read, known when they go
    /// wrong or when the block closes on them unfinished. It is reported once
    /// the stream ends, unless the stop reason shows the output limit cut the
    /// arguments off.
    unparsed: Option<String>,
}

fn unreadable_arguments(error: &serde_json::Error) -> String {
    format!("invalid Anthropic tool arguments: {error}")
}

impl ToolUseAccumulator {
    fn new() -> Self {
        Self {
            next_index: 0,
            inputs: Default::default(),
            closed: Default::default(),
            tools: Default::default(),
            readers: Default::default(),
            unparsed: None,
        }
    }

    /// Some endpoints omit the index when only one block is open.
    fn block_index(&self, index: Option<u32>) -> Option<u32> {
        match index {
            None if self.inputs.len() == 1 => self.inputs.keys().next().copied(),
            _ => index,
        }
    }

    /// Send progress as fragments arrive. A block stop supplies the call
    /// only if its arguments did not already complete it.
    fn process_event(&mut self, event: &SseEvent) -> Option<StreamChunk> {
        match event.event_type.as_deref() {
            Some("content_block_start") => {
                let payload: ContentBlockStartPayload = match serde_json::from_str(&event.data) {
                    Ok(payload) => payload,
                    Err(error) => {
                        return Some(StreamChunk::Error {
                            message: format!("failed to parse Anthropic tool-use frame: {error}"),
                        });
                    }
                };
                if payload.content_block.block_type == "tool_use" {
                    let call_id = payload.content_block.id.unwrap_or_default();
                    let Some(name) = payload
                        .content_block
                        .name
                        .filter(|name| !name.trim().is_empty())
                    else {
                        return Some(StreamChunk::Error {
                            message: "Anthropic tool_use block is missing a name".into(),
                        });
                    };
                    let index = payload.index.unwrap_or(self.next_index);
                    self.next_index = self.next_index.max(index.saturating_add(1));
                    if self.tools.get(index.into()).is_some() {
                        return Some(StreamChunk::Error {
                            message: format!(
                                "Anthropic stream reused tool_use block index {index}"
                            ),
                        });
                    }
                    let pending = self.tools.pending(index.into())?;
                    // A non-empty opening input supplies a whole call.
                    // An empty object can still be a placeholder.
                    let input = match payload.content_block.input {
                        Some(serde_json::Value::Object(fields))
                            if !fields.is_empty() && !call_id.trim().is_empty() =>
                        {
                            self.inputs.insert(index, None);
                            let call = ToolCall {
                                call_id,
                                name,
                                arguments: serde_json::Value::Object(fields),
                            };
                            return Some(self.tools.finished(index.into(), call));
                        }
                        Some(serde_json::Value::Object(fields)) => {
                            Some(serde_json::Value::Object(fields))
                        }
                        Some(serde_json::Value::Null) | None => None,
                        Some(_) => {
                            return Some(StreamChunk::Error {
                                message: format!(
                                    "Anthropic tool_use block {index} carried non-object input"
                                ),
                            });
                        }
                    };
                    pending.call_id = call_id;
                    pending.name.clone_from(&name);
                    self.inputs.insert(index, input);
                    return Some(StreamChunk::ToolPreparing {
                        index,
                        name: Some(name),
                        arguments: String::new(),
                    });
                }
                if let Some(index) = payload.index {
                    self.next_index = self.next_index.max(index.saturating_add(1));
                    if self.tools.get(index.into()).is_some() {
                        return Some(StreamChunk::Error {
                            message: format!(
                                "Anthropic stream reused tool_use block index {index} as '{}'",
                                payload.content_block.block_type
                            ),
                        });
                    }
                }
                None
            }
            Some("content_block_delta") => {
                if !self.inputs.is_empty() || !self.tools.is_empty() {
                    let payload: ContentBlockDeltaPayload = match serde_json::from_str(&event.data)
                    {
                        Ok(payload) => payload,
                        Err(error) => {
                            return Some(StreamChunk::Error {
                                message: format!(
                                    "failed to parse Anthropic tool-use frame: {error}"
                                ),
                            });
                        }
                    };
                    if payload.delta.block_type == "input_json_delta" {
                        let Some(fragment) = payload.delta.partial_json else {
                            return Some(StreamChunk::Error {
                                message: "Anthropic input_json_delta is missing partial_json"
                                    .into(),
                            });
                        };
                        let Some(index) = self.block_index(payload.index) else {
                            if fragment.trim().is_empty() {
                                return None;
                            }
                            return Some(StreamChunk::Error {
                                message: "Anthropic stream sent tool arguments without an open tool_use block"
                                    .into(),
                            });
                        };
                        if self.tools.emitted(index.into()).is_some()
                            || self.closed.contains(&index)
                        {
                            if fragment.trim().is_empty() {
                                return None;
                            }
                            return Some(StreamChunk::Error {
                                message: format!(
                                    "Anthropic stream sent extra tool arguments after block {index} completed"
                                ),
                            });
                        }
                        if !self.inputs.contains_key(&index) {
                            if fragment.trim().is_empty() {
                                return None;
                            }
                            return Some(StreamChunk::Error {
                                message: format!(
                                    "Anthropic stream sent tool arguments for unknown block {index}"
                                ),
                            });
                        }
                        let pending = self.tools.pending(index.into())?;
                        pending.arguments.push_str(&fragment);
                        let wrong = self
                            .readers
                            .entry(index)
                            .or_default()
                            .read(&fragment, &pending.arguments)
                            .or_else(|| settled_arguments(&pending.arguments)?.err());
                        if let Some(error) = wrong {
                            self.unparsed = Some(unreadable_arguments(&error));
                        }
                        return Some(StreamChunk::ToolPreparing {
                            index,
                            name: None,
                            arguments: fragment,
                        });
                    }
                }
                None
            }
            Some("content_block_stop") => {
                #[derive(Deserialize)]
                struct Stop {
                    index: Option<u32>,
                }
                let stop = serde_json::from_str::<Stop>(&event.data).ok()?;
                let index = self.block_index(stop.index)?;
                let input = self.inputs.remove(&index)?;
                self.readers.remove(&index);
                self.closed.insert(index);
                let pending = self.tools.pending(index.into())?;
                let arguments = if pending.arguments.is_empty() {
                    input.unwrap_or_else(|| serde_json::json!({}))
                } else {
                    match serde_json::from_str(&pending.arguments) {
                        Ok(arguments) => arguments,
                        Err(error) => {
                            self.unparsed = Some(unreadable_arguments(&error));
                            return None;
                        }
                    }
                };
                let call = ToolCall {
                    call_id: std::mem::take(&mut pending.call_id),
                    name: std::mem::take(&mut pending.name),
                    arguments,
                };
                Some(self.tools.finished(index.into(), call))
            }
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// AnthropicProvider
// ---------------------------------------------------------------------------

/// LlmProvider implementation for the Anthropic Messages API.
pub struct AnthropicProvider {
    config: ProviderConfig,
    stated_output_limits: std::sync::Arc<StatedOutputLimits>,
}

impl AnthropicProvider {
    /// Construct a provider with an explicit API key and model.
    pub fn new(api_key: impl Into<String>, model: impl Into<String>) -> Self {
        Self::from_config(ProviderConfig::new(api_key, model, ANTHROPIC_BASE_URL))
    }

    /// Construct a provider from an already-resolved `ProviderConfig`.
    pub fn from_config(config: ProviderConfig) -> Self {
        Self {
            config,
            stated_output_limits: Default::default(),
        }
    }

    /// Share learned limits between adapters connecting to the same endpoint.
    pub fn with_stated_output_limits(mut self, limits: std::sync::Arc<StatedOutputLimits>) -> Self {
        self.stated_output_limits = limits;
        self
    }

    /// Build the default headers required by every Anthropic API request.
    fn build_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        // API key authentication.
        headers.insert(
            "x-api-key",
            HeaderValue::from_str(self.config.api_key.as_deref().unwrap_or(""))
                .expect("api key must be valid header value"),
        );
        // Protocol version required by Anthropic.
        headers.insert(
            "anthropic-version",
            HeaderValue::from_static(ANTHROPIC_API_VERSION),
        );
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        headers
    }

    fn make_http_client(&self, stream: bool) -> Result<HttpClient, ProviderError> {
        HttpClient::new(
            self.config.provider_id_or(ADAPTER),
            self.config.base_url.clone(),
            self.build_headers(),
            stream,
            self.config.call_wrapper().cloned(),
        )
    }

    /// Build the two-message follow-up sequence required after tool execution.
    ///
    /// Anthropic's protocol requires the conversation history to include:
    ///   1. An assistant message reconstructing what the model produced — text
    ///      (if any preceded the tool calls) and the `tool_use` content blocks.
    ///   2. A user message containing `tool_result` blocks, one per call,
    ///      matched by `tool_use_id`.
    ///
    /// These two messages are appended to the conversation history before the
    /// next streaming request so the model can see its own tool invocations and
    /// their results.
    #[cfg(test)]
    pub(crate) fn build_tool_result_messages(
        tool_calls: &[ToolCall],
        tool_results: &[ToolResult],
        assistant_text: &str,
    ) -> Vec<AnthropicMessage> {
        // Build assistant content blocks.
        let mut assistant_blocks: Vec<serde_json::Value> = Vec::new();

        // Prepend any text the model produced before the tool calls.
        if !assistant_text.is_empty() {
            assistant_blocks.push(serde_json::json!({
                "type": "text",
                "text": assistant_text,
            }));
        }

        // One tool_use block per tool call.
        for call in tool_calls {
            assistant_blocks.push(serde_json::json!({
                "type": "tool_use",
                "id": call.call_id,
                "name": call.name,
                "input": call.arguments,
            }));
        }

        let assistant_message = AnthropicMessage {
            role: "assistant".into(),
            content: MessageContent::Blocks(assistant_blocks),
        };

        // Build user content blocks — one tool_result per result.
        let user_blocks: Vec<serde_json::Value> = tool_results
            .iter()
            .map(|result| {
                let mut block = serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": result.call_id,
                    "content": result.content,
                });
                // Only include is_error when true — omitting it keeps the wire
                // format clean for the common success case.
                if result.is_error {
                    block["is_error"] = serde_json::Value::Bool(true);
                }
                block
            })
            .collect();

        let user_message = AnthropicMessage {
            role: "user".into(),
            content: MessageContent::Blocks(user_blocks),
        };

        vec![assistant_message, user_message]
    }

    /// Parse an Anthropic SSE event into a `StreamChunk`.
    ///
    /// Returns `None` for event types that don't map to visible stream output
    /// (e.g. `message_start`, `content_block_start`). This keeps the stream
    /// forward-compatible with new event types Anthropic may add.
    pub(crate) fn parse_sse_event(provider: &str, event: &SseEvent) -> Option<StreamChunk> {
        match event.event_type.as_deref() {
            Some("content_block_delta") => {
                let payload: ContentBlockDeltaPayload = match serde_json::from_str(&event.data) {
                    Ok(payload) => payload,
                    Err(error) => {
                        return Some(StreamChunk::Error {
                            message: format!("failed to parse Anthropic SSE payload: {error}"),
                        });
                    }
                };
                match payload.delta.block_type.as_str() {
                    "text_delta" => Some(StreamChunk::Delta {
                        content: payload.delta.text.unwrap_or_default(),
                    }),
                    "thinking_delta" => Some(StreamChunk::Reasoning {
                        content: payload.delta.thinking.filter(|text| !text.is_empty())?,
                        details: None,
                    }),
                    _ => None,
                }
            }
            Some("error") => {
                let payload: ErrorPayload = match serde_json::from_str(&event.data) {
                    Ok(payload) => payload,
                    Err(error) => {
                        return Some(StreamChunk::Error {
                            message: format!("failed to parse Anthropic SSE payload: {error}"),
                        });
                    }
                };
                Some(crate::http::stream_failure(
                    provider,
                    &payload.error,
                    || {
                        payload.error["message"]
                            .as_str()
                            .unwrap_or("Anthropic stream error")
                            .to_owned()
                    },
                ))
            }
            // Unrecognised or informational events (message_start, content_block_start…).
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Map Anthropic's `stop_reason` string to a `FinishReason` variant.
///
/// Anthropic returns `"end_turn"` for natural completion and `"tool_use"` when
/// the model issued tool calls. Any unrecognised value maps to `Unknown`.
fn map_stop_reason(stop_reason: Option<&str>) -> Result<FinishReason, ProviderError> {
    match stop_reason {
        Some("end_turn" | "stop_sequence") => Ok(FinishReason::Stop),
        Some("tool_use") => Ok(FinishReason::ToolUse),
        Some("max_tokens" | "model_context_window_exceeded") => Ok(FinishReason::Length),
        Some("refusal") => Ok(FinishReason::Refusal),
        Some("schema_enforcement_failed") => Err(ProviderError::InvalidResponse(
            "Anthropic could not produce a reply matching the requested schema".into(),
        )),
        Some("server_timeout") => Err(ProviderError::InvalidResponse(
            "Anthropic timed out before completing the reply".into(),
        )),
        // A server tool pause requires resuming the provider's loop. It
        // does not request execution of any client tools in this reply.
        Some("pause_turn") => Err(ProviderError::InvalidResponse(
            "Anthropic paused its server tools before completing the reply".into(),
        )),
        _ => Ok(FinishReason::Unknown),
    }
}

impl AnthropicProvider {
    /// Convert a slice of `ChatMessage` values to Anthropic wire messages.
    ///
    /// System-role messages are extracted and concatenated into a single
    /// system string (returned as `Option<String>`). Remaining messages
    /// become `AnthropicMessage` entries in order, each opened by the kept
    /// thinking that `sends_back` accepts.
    fn to_anthropic_messages(
        messages: &[ChatMessage],
        sends_back: &dyn Fn(&NativeReasoning) -> bool,
    ) -> (Option<String>, Vec<AnthropicMessage>) {
        let system_parts: Vec<String> = messages
            .iter()
            .filter(|m| m.role() == Role::System)
            .flat_map(|m| {
                m.content().iter().filter_map(|p| {
                    if let ContentPart::Text { text } = p {
                        Some(text.clone())
                    } else {
                        None
                    }
                })
            })
            .collect();
        let system = if system_parts.is_empty() {
            None
        } else {
            Some(system_parts.join("\n"))
        };

        let wire_messages = messages
            .iter()
            .filter(|m| m.role() != Role::System)
            .map(|m| {
                let content = Self::message_content_for_anthropic(m, sends_back);
                AnthropicMessage {
                    role: m.role().to_string(),
                    content,
                }
            })
            .collect();

        (system, Self::one_message_per_turn(wire_messages))
    }

    /// `messages` as the Messages API takes them: no message or text block
    /// without words in it, which it refuses and which a message holding
    /// only another provider's reasoning leaves once that is taken out; and
    /// one message for each run of messages of one role, which interrupted
    /// tool rounds, notices and deliveries put side by side. A joined user
    /// message opens with its tool results and a joined assistant message
    /// with its thinking, where the API reads them.
    fn one_message_per_turn(messages: Vec<AnthropicMessage>) -> Vec<AnthropicMessage> {
        let has_words = |block: &serde_json::Value| {
            block.get("type").and_then(serde_json::Value::as_str) != Some("text")
                || block
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
        };
        let mut joined: Vec<AnthropicMessage> = Vec::with_capacity(messages.len());
        for message in messages {
            let content = match message.content {
                MessageContent::Text(text) if text.trim().is_empty() => continue,
                MessageContent::Text(text) => MessageContent::Text(text),
                MessageContent::Blocks(blocks) => {
                    let blocks: Vec<_> = blocks.into_iter().filter(has_words).collect();
                    if blocks.is_empty() {
                        continue;
                    }
                    MessageContent::Blocks(blocks)
                }
            };
            match joined.last_mut() {
                Some(previous) if previous.role == message.role => {
                    let mut blocks = previous.content.take_blocks();
                    blocks.extend(content.into_blocks());
                    let leads = |block: &serde_json::Value| {
                        let kind = block.get("type").and_then(serde_json::Value::as_str);
                        matches!(kind, Some("tool_result" | "thinking" | "redacted_thinking"))
                    };
                    let (leading, rest): (Vec<_>, Vec<_>) = blocks.into_iter().partition(leads);
                    previous.content =
                        MessageContent::Blocks(leading.into_iter().chain(rest).collect());
                }
                _ => joined.push(AnthropicMessage {
                    role: message.role,
                    content,
                }),
            }
        }
        joined
    }

    /// A message's content, opened by the thinking that led to it where
    /// `sends_back` accepts it: it goes back as the API returned it,
    /// signature and all. Reasoning a step supplied goes as a thinking block
    /// with no signature, which only an endpoint that accepts supplied
    /// reasoning is sent.
    fn message_content_for_anthropic(
        message: &ChatMessage,
        sends_back: &dyn Fn(&NativeReasoning) -> bool,
    ) -> MessageContent {
        let mut blocks: Vec<serde_json::Value> = message
            .reasoning()
            .iter()
            .filter(|kept| sends_back(kept))
            .map(|kept| kept.item.clone())
            .chain(
                message
                    .supplied_reasoning()
                    .map(|text| serde_json::json!({ "type": "thinking", "thinking": text })),
            )
            .collect();
        let content = Self::message_body_for_anthropic(message);
        if blocks.is_empty() {
            return content;
        }
        match content {
            MessageContent::Text(text) if text.is_empty() => {}
            MessageContent::Text(text) => {
                blocks.push(serde_json::json!({ "type": "text", "text": text }));
            }
            MessageContent::Blocks(body) => blocks.extend(body),
        }
        MessageContent::Blocks(blocks)
    }

    fn message_body_for_anthropic(message: &ChatMessage) -> MessageContent {
        if let Some(replay) = message.tool_replay() {
            return MessageContent::Blocks(Self::tool_replay_to_anthropic_blocks(replay));
        }

        if !message
            .content()
            .iter()
            .any(|part| matches!(part, ContentPart::ImageUrl { .. }))
        {
            return MessageContent::Text(message.text_content());
        }

        MessageContent::Blocks(
            message
                .content()
                .iter()
                .filter_map(|part| match part {
                    ContentPart::Text { text } if !text.is_empty() => Some(serde_json::json!({
                        "type": "text",
                        "text": text,
                    })),
                    ContentPart::ImageUrl { url } => Some(Self::image_block(url)),
                    ContentPart::Text { .. } => None,
                })
                .collect(),
        )
    }

    /// Map the two image references the client contract accepts onto the
    /// Messages API's image source union. A `data:` URL already contains the
    /// base64 payload Anthropic expects; other URLs use the native URL source.
    fn image_block(url: &str) -> serde_json::Value {
        if let Some((media_type, data)) = url.strip_prefix("data:").and_then(|data_url| {
            let (metadata, data) = data_url.split_once(',')?;
            let media_type = metadata.strip_suffix(";base64")?;
            (!media_type.is_empty()).then_some((media_type, data))
        }) {
            serde_json::json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": media_type,
                    "data": data,
                },
            })
        } else {
            serde_json::json!({
                "type": "image",
                "source": { "type": "url", "url": url },
            })
        }
    }

    fn tool_replay_to_anthropic_blocks(replay: &[ToolReplayPart]) -> Vec<serde_json::Value> {
        replay
            .iter()
            .map(|part| match part {
                ToolReplayPart::Text { text } => serde_json::json!({
                    "type": "text",
                    "text": text,
                }),
                ToolReplayPart::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => serde_json::json!({
                    "type": "tool_use",
                    "id": call_id,
                    "name": name,
                    "input": arguments,
                }),
                ToolReplayPart::ToolResult {
                    call_id,
                    content,
                    is_error,
                    images,
                } => {
                    // Images the result carries go inside its content,
                    // after the text that names where each is saved.
                    let carried: Vec<serde_json::Value> = images
                        .iter()
                        .filter_map(|image| image.data_url())
                        .map(|url| Self::image_block(&url))
                        .collect();
                    let content = if carried.is_empty() {
                        serde_json::json!(content)
                    } else {
                        let mut blocks =
                            vec![serde_json::json!({ "type": "text", "text": content })];
                        blocks.extend(carried);
                        serde_json::Value::Array(blocks)
                    };
                    let mut block = serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": content,
                    });
                    if *is_error {
                        block["is_error"] = serde_json::Value::Bool(true);
                    }
                    block
                }
            })
            .collect()
    }

    /// Build a `MessagesRequest` from a `CompletionRequest`.
    ///
    /// System messages are extracted to the top-level `system` field.
    /// The model from the request overrides the provider's configured model
    /// when present.
    /// `messages` as the request to `model` sends them, carrying the thinking
    /// this provider's `model` produced, unless the model is set to have none
    /// sent back, and the reasoning a step supplied where the model accepts
    /// it.
    fn wire_messages(
        &self,
        messages: &[ChatMessage],
        model: &str,
    ) -> (Option<String>, Vec<AnthropicMessage>) {
        let messages = self.config.messages_for_model(messages);
        let messages = crate::transcript::portable_call_ids(&messages);
        Self::to_anthropic_messages(&messages, &|kept| {
            self.config.sends_back(
                kept,
                NativeReasoningFormat::AnthropicMessages,
                ADAPTER,
                model,
            )
        })
    }

    fn build_request_for_completion(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> MessagesRequest {
        let model = request
            .model
            .clone()
            .unwrap_or_else(|| self.config.model.clone());
        let (system, mut messages) = self.wire_messages(&request.messages, &model);
        let system = mark_cache_breakpoints(system, &mut messages);
        let (output_config, thinking) = request
            .effort
            .as_ref()
            .map(|effort| anthropic_effort_controls(effort.control, &model))
            .unwrap_or((None, None));
        let max_tokens = self.max_tokens_for(request.max_tokens, &model);
        MessagesRequest {
            temperature: anthropic_temperature(&model, request.temperature, thinking.as_ref()),
            stop_sequences: request.stop_sequences.clone(),
            model,
            output_config,
            thinking,
            messages,
            max_tokens,
            system,
            stream: if stream { Some(true) } else { None },
            tools: request
                .tool_definitions
                .iter()
                .filter_map(|def| {
                    let name = def["name"].as_str()?.to_owned();
                    let description = def["description"].as_str().unwrap_or("").to_owned();
                    let input_schema = def
                        .get("input_schema")
                        .or_else(|| def.get("parameters"))
                        .map(crate::tool_schema::provider_tool_schema)
                        .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}));
                    Some(AnthropicTool {
                        name,
                        description,
                        input_schema,
                    })
                })
                .collect(),
            // Completion metadata is Swage/provider-specific free-form data,
            // not Anthropic's narrowly defined user_id metadata object.
        }
    }

    /// Build a `MessagesRequest` from a `ToolCompletionRequest`.
    ///
    /// Tool definitions are converted from the generic JSON schema format to
    /// Anthropic wire format. Both `input_schema` (Anthropic-native) and
    /// `parameters` (OpenAI-style) are accepted as the schema source.
    fn build_request_for_tool_completion(
        &self,
        request: &ToolCompletionRequest,
        stream: bool,
    ) -> MessagesRequest {
        let model = request
            .model
            .clone()
            .unwrap_or_else(|| self.config.model.clone());
        let (system, mut messages) = self.wire_messages(&request.messages, &model);
        let system = mark_cache_breakpoints(system, &mut messages);

        let tools = request
            .tool_definitions
            .iter()
            .filter_map(|def| {
                let name = def["name"].as_str()?.to_owned();
                let description = def["description"].as_str().unwrap_or("").to_owned();
                // Anthropic requires `input_schema`; accept `parameters` as a fallback
                // to support OpenAI-style tool definitions without conversion.
                let input_schema = def
                    .get("input_schema")
                    .or_else(|| def.get("parameters"))
                    .map(crate::tool_schema::provider_tool_schema)
                    .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}));
                Some(AnthropicTool {
                    name,
                    description,
                    input_schema,
                })
            })
            .collect();

        let max_tokens = self.max_tokens_for(request.max_tokens, &model);
        MessagesRequest {
            temperature: anthropic_temperature(&model, request.temperature, None),
            stop_sequences: request.stop_sequences.clone(),
            model,
            // ToolCompletionRequest has no per-call effort surface.
            output_config: None,
            thinking: None,
            messages,
            max_tokens,
            system,
            stream: if stream { Some(true) } else { None },
            tools,
            // Completion metadata is Swage/provider-specific free-form data,
            // not Anthropic's narrowly defined user_id metadata object.
        }
    }

    /// The `max_tokens` a request sends: the caller's own value, else the
    /// limit the API has stated for the model the request names, else its
    /// documented limit, else the largest documented limit. A caller
    /// that set a limit — compaction, a gate, a bounded summary — is
    /// honoured as is; an interactive turn with none gets the whole of what
    /// the model can produce, which is also what leaves adaptive thinking
    /// its room.
    fn max_tokens_for(&self, caller: Option<u32>, model: &str) -> u32 {
        caller
            .or_else(|| self.output_limit(model))
            .unwrap_or(ANTHROPIC_UNKNOWN_MODEL_OUTPUT_REQUEST)
    }

    /// POST a messages request, keeping any output limit its refusal states.
    async fn post_messages(
        &self,
        caller: Option<u32>,
        temperature: Option<f64>,
        body: &MessagesRequest,
        report: &CallReport<'_>,
    ) -> Result<MessagesResponse, ProviderError> {
        let client = self.make_http_client(false)?;
        let result: Result<MessagesResponse, _> = client
            .post_json(
                ProviderCallPurpose::Round,
                ANTHROPIC_MESSAGES_PATH,
                body,
                |rewritten: Option<bytes::Bytes>| {
                    report(CallObservation::RequestSent {
                        model: body.model.clone(),
                        request: crate::call_wrapper::as_sent(
                            Self::request_document(body, temperature, false),
                            rewritten.as_ref(),
                        ),
                    });
                },
            )
            .await;
        match &result {
            Ok(response) => {
                if let Some(model) = &response.model {
                    report(CallObservation::ResponseModel(model.clone()));
                }
                if let Some(usage) = &response.usage {
                    report(CallObservation::Usage(usage.token_usage()));
                }
            }
            Err(error) => self
                .stated_output_limits
                .learn_from_refusal(caller, body, error),
        }
        result
    }

    /// Build a `CountTokensRequest` from a `CompletionRequest` — the same
    /// message and tool conversion as a completion, with the generation
    /// parameters dropped rather than defaulted.
    fn build_count_request(&self, request: &CompletionRequest) -> CountTokensRequest {
        let body = self.build_request_for_completion(request, false);
        CountTokensRequest {
            model: body.model,
            messages: body.messages,
            system: body.system,
            tools: body.tools,
        }
    }
    fn request_document(
        body: &MessagesRequest,
        temperature: Option<f64>,
        stream: bool,
    ) -> serde_json::Value {
        let mut divergences: Vec<(&str, String)> = ANTHROPIC_REQUEST_DIVERGENCES
            .iter()
            .map(|&(category, account)| (category, account.to_owned()))
            .collect();
        if let (Some(requested), None) = (temperature, body.temperature) {
            let reason = if body
                .thinking
                .as_ref()
                .is_some_and(|thinking| thinking.kind != "disabled")
            {
                "the API refuses a sampling temperature while thinking is on"
            } else {
                "the model is not one the API takes a sampling temperature for"
            };
            divergences.push((
                "swage_supplied",
                format!("temperature {requested} was asked for and is not sent: {reason}"),
            ));
        }
        serde_json::json!({
            "provider": "anthropic",
            "protocol": "messages",
            "divergences": divergences,
            "stream": stream,
            "body": body,
        })
    }
}

// ---------------------------------------------------------------------------
// New LlmProvider trait impl (stubs for task to flesh out)
// ---------------------------------------------------------------------------

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn model_id(&self) -> &str {
        &self.config.model
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        model_effort_capability(model)
    }

    fn output_limit(&self, model: &str) -> Option<u32> {
        self.stated_output_limits
            .get(model)
            .or_else(|| anthropic_output_limit(model))
    }

    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        Self::request_document(
            &self.build_request_for_completion(request, stream),
            request.temperature,
            stream,
        )
    }

    fn provider_request_destination(
        &self,
        _: &CompletionRequest,
        _: bool,
    ) -> Option<ProviderAttemptDestination> {
        request_destination(&self.config.base_url, ANTHROPIC_MESSAGES_PATH)
    }

    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        let body = self.build_count_request(request);
        let client = self.make_http_client(false)?;
        // Counts have no completion report. Keep the departure's rewrite
        // until we know whether preparation must name the refused model.
        let mut rewritten = None;
        let mut response: Result<CountTokensResponse, _> = client
            .post_json(
                ProviderCallPurpose::CountTokens,
                ANTHROPIC_COUNT_TOKENS_PATH,
                &body,
                |sent| rewritten = sent,
            )
            .await;
        if let Err(ProviderError::Auth { model, .. }) = &mut response {
            #[derive(Deserialize)]
            struct Sent {
                model: String,
            }
            model.get_or_insert_with(|| {
                rewritten
                    .and_then(|bytes| serde_json::from_slice::<Sent>(&bytes).ok())
                    .map(|sent| sent.model)
                    .filter(|id| !id.is_empty())
                    .unwrap_or(body.model)
            });
        }
        response.map(|count| Some(count.input_tokens))
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete_reporting(request, &|_| {}).await
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let body = self.build_request_for_completion(&request, false);
        let response = self
            .post_messages(request.max_tokens, request.temperature, &body, report)
            .await?;

        // Collect all text blocks; ignore tool_use blocks (none expected here).
        let content = response
            .content
            .into_iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");

        Ok(CompletionResponse {
            content,
            usage: response.usage.as_ref().map(ApiUsage::token_usage),
            finish_reason: map_stop_reason(response.stop_reason.as_deref())?,
            provider_stop_reason: None,
            cost: None,
            model: response.model,
            upstream: None,
        })
    }

    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.complete_with_tools_reporting(request, &|_| {}).await
    }

    async fn complete_with_tools_reporting(
        &self,
        request: ToolCompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        let body = self.build_request_for_tool_completion(&request, false);
        let response = self
            .post_messages(request.max_tokens, request.temperature, &body, report)
            .await?;

        let mut content = String::new();
        let mut tool_calls = Vec::new();

        let finish_reason = map_stop_reason(response.stop_reason.as_deref())?;
        // Responses may interleave text and tool_use blocks — collect both.
        for block in response.content {
            match block {
                ContentBlock::Text { text } => content.push_str(&text),
                ContentBlock::ToolUse { .. } if finish_reason == FinishReason::Refusal => {}
                ContentBlock::ToolUse { id, name, input } => {
                    tool_calls.push(ToolCall {
                        call_id: id,
                        name,
                        arguments: input,
                    });
                }
                ContentBlock::Thinking {} => {}
            }
        }

        Ok(ToolCompletionResponse {
            content,
            usage: response.usage.as_ref().map(ApiUsage::token_usage),
            finish_reason,
            cost: None,
            tool_calls,
            model: response.model,
            upstream: None,
        })
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        // stream() is synchronous, so we spawn a task that drives the async
        // SSE stream and forwards chunks to the caller via a channel.
        let body = self.build_request_for_completion(&request, true);
        let client = self.make_http_client(true);
        let caller = request.max_tokens;
        let stated_output_limits = self.stated_output_limits.clone();
        let origin = self.config.reasoning_origin(ADAPTER, &body.model);

        let document = Self::request_document(&body, request.temperature, true);

        spawn_stream_forwarder(move |tx| async move {
            let client = match client {
                Ok(client) => client,
                Err(error) => {
                    let _ = tx.send(crate::http::failure_chunk(error));
                    return;
                }
            };
            let departure = crate::call_wrapper::StreamDeparture::default();
            let (metadata, sse_stream) = match client
                .post_stream(
                    ProviderCallPurpose::Round,
                    ANTHROPIC_MESSAGES_PATH,
                    &body,
                    HeaderMap::new(),
                    departure.reporter(&tx, document),
                )
                .await
            {
                Ok(s) => s,
                Err(error) => {
                    stated_output_limits.learn_from_refusal(caller, &body, &error);
                    return departure.fail(&tx, crate::http::failure_chunk(error));
                }
            };

            forward_anthropic_stream(metadata, origin, sse_stream, tx).await;
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use swage_core::{Effort, ReasoningReplay};

    #[tokio::test]
    async fn continuity_recorded_proxy_summary_decodes_through_complete() {
        use std::io::{BufRead, BufReader, Read, Write};
        let fixture = include_str!("../tests/fixtures/claude-succession-response.json");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut length = 0;
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_ne!(body["stream"], true);
            drop(reader);
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", fixture.len(), fixture).unwrap();
        });
        let provider = AnthropicProvider::from_config(ProviderConfig::new(
            "test-key",
            "claude-sonnet-5-5",
            format!("http://{address}"),
        ));
        let result = provider
            .complete(crate::test_support::empty_completion_request())
            .await;
        server.join().unwrap();
        assert!(
            result.is_ok(),
            "recorded thinking/text response must decode: {result:?}"
        );
        let response = result.unwrap();
        let recorded: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let text = recorded["content"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|block| block["type"] == "text")
            .map(|block| block["text"].as_str().unwrap())
            .collect::<String>();
        assert_eq!(response.content, text);
        assert_eq!(
            response.usage.as_ref().unwrap().input_tokens.unwrap(),
            recorded["usage"]["input_tokens"].as_u64().unwrap() as u32
        );
        assert_eq!(
            response.usage.as_ref().unwrap().output_tokens.unwrap(),
            recorded["usage"]["output_tokens"].as_u64().unwrap() as u32
        );
        assert_eq!(response.finish_reason, FinishReason::Stop);
    }

    /// A local server that answers successive requests with the given
    /// status, content type and body, one connection each, and hands back
    /// the JSON bodies it was sent.
    fn scripted_messages_server(
        responses: Vec<(u16, &'static str, String)>,
    ) -> (
        std::net::SocketAddr,
        std::thread::JoinHandle<Vec<serde_json::Value>>,
    ) {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            for (status, content_type, response) in responses {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut socket);
                let mut length = 0;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse::<usize>().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                bodies.push(serde_json::from_slice(&body).unwrap());
                drop(reader);
                write!(
                    socket,
                    "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
            bodies
        });
        (address, server)
    }

    fn output_limit_refusal(asked: u32, limit: u32) -> (u16, &'static str, String) {
        let message = format!(
            "max_tokens: {asked} > {limit}, which is the maximum allowed number of output tokens for claude-opus-9"
        );
        (
            400,
            "application/json",
            serde_json::json!({
                "type": "error",
                "error": {"type": "invalid_request_error", "message": message},
            })
            .to_string(),
        )
    }

    fn provider_at(address: std::net::SocketAddr, model: &str) -> AnthropicProvider {
        AnthropicProvider::from_config(ProviderConfig::new(
            "test-key",
            model,
            format!("http://{address}"),
        ))
    }

    #[test]
    fn the_api_stated_output_limit_is_read_from_its_refusal_only() {
        let refusal = |status, body: &str| ProviderError::HttpError {
            status,
            body: body.to_owned(),
        };
        let (_, _, body) = output_limit_refusal(128_000, 32_000);
        assert_eq!(api_stated_output_limit(&refusal(400, &body)), Some(32_000));
        assert_eq!(
            api_stated_output_limit(&refusal(
                400,
                "max_tokens: 9 > 8, which is the maximum allowed number of output tokens for m"
            )),
            Some(8),
            "a body that is not JSON is read as the message itself"
        );
        assert_eq!(api_stated_output_limit(&refusal(429, &body)), None);
        for other in [
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"messages: field required"}}"#,
            "max_tokens: 9 > , which is the maximum allowed number of output tokens",
            "max_tokens: 9 > 0, which is the maximum allowed number of output tokens",
        ] {
            assert_eq!(
                api_stated_output_limit(&refusal(400, other)),
                None,
                "{other}"
            );
        }
        assert_eq!(
            api_stated_output_limit(&ProviderError::StreamError("lost".into())),
            None
        );
    }

    #[test]
    fn a_late_refusal_cannot_raise_a_learned_limit() {
        let provider = provider_at("127.0.0.1:1".parse().unwrap(), "claude-haiku-4-5");
        let request = provider
            .build_request_for_completion(&crate::test_support::empty_completion_request(), false);
        assert_eq!(request.max_tokens, 64_000);
        for limit in [16_000, 32_000] {
            let (_, _, body) = output_limit_refusal(request.max_tokens, limit);
            provider.stated_output_limits.learn_from_refusal(
                None,
                &request,
                &ProviderError::HttpError { status: 400, body },
            );
        }
        assert_eq!(provider.output_limit(&request.model), Some(16_000));
    }

    /// The retry layer over this adapter, with no transient retries: a
    /// resend at a learned output limit must not depend on that budget.
    fn retrying(provider: AnthropicProvider) -> crate::retry::RetryProvider {
        crate::retry::RetryProvider::new(
            provider,
            crate::retry::RetryConfig {
                max_retries: 0,
                ..Default::default()
            },
        )
    }

    fn sent_output_limits(server: std::thread::JoinHandle<Vec<serde_json::Value>>) -> Vec<u64> {
        server
            .join()
            .unwrap()
            .iter()
            .map(|body| body["max_tokens"].as_u64().unwrap())
            .collect()
    }

    /// A model the documented table does not name is asked for the largest
    /// documented limit. Its refusal teaches the adapter the limit the API
    /// states, the retry layer sends the request again as a new attempt, and
    /// that limit is the model's from then on.
    #[tokio::test]
    async fn an_undocumented_model_takes_the_output_limit_the_api_states() {
        let fixture = include_str!("../tests/fixtures/claude-succession-response.json");
        let (address, server) = scripted_messages_server(vec![
            output_limit_refusal(ANTHROPIC_UNKNOWN_MODEL_OUTPUT_REQUEST, 64_000),
            (200, "application/json", fixture.to_owned()),
            output_limit_refusal(64_000, 32_000),
            (200, "application/json", fixture.to_owned()),
        ]);
        let provider = retrying(provider_at(address, "claude-opus-9"));
        assert_eq!(provider.output_limit("claude-opus-9"), None);

        let first = provider
            .complete(crate::test_support::empty_completion_request())
            .await;
        assert!(first.is_ok(), "{first:?}");
        assert_eq!(provider.output_limit(" Claude-Opus-9 "), Some(64_000));
        let second = provider
            .complete_with_tools(ToolCompletionRequest {
                messages: vec![],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await;
        assert!(second.is_ok(), "{second:?}");

        assert_eq!(
            sent_output_limits(server),
            [
                u64::from(ANTHROPIC_UNKNOWN_MODEL_OUTPUT_REQUEST),
                64_000,
                64_000,
                32_000
            ]
        );
    }

    /// The endpoint's word stands over the documented table: a documented
    /// model refused at its documented limit, by an endpoint that serves it
    /// with less, is sent again at the stated limit, and later requests start
    /// there.
    #[tokio::test]
    async fn a_documented_model_takes_a_lower_output_limit_the_api_states() {
        let fixture = include_str!("../tests/fixtures/claude-succession-response.json");
        let (address, server) = scripted_messages_server(vec![
            output_limit_refusal(64_000, 16_000),
            (200, "application/json", fixture.to_owned()),
            (200, "application/json", fixture.to_owned()),
        ]);
        let limits = std::sync::Arc::new(StatedOutputLimits::default());
        for expected in [64_000, 16_000] {
            let provider = retrying(
                provider_at(address, "claude-haiku-4-5").with_stated_output_limits(limits.clone()),
            );
            assert_eq!(provider.output_limit("claude-haiku-4-5"), Some(expected));
            let reply = provider
                .complete(crate::test_support::empty_completion_request())
                .await;
            assert!(reply.is_ok(), "{reply:?}");
            assert_eq!(provider.output_limit("claude-haiku-4-5"), Some(16_000));
        }
        assert_eq!(sent_output_limits(server), [64_000, 16_000, 16_000]);
    }

    /// A limit the caller set is the caller's: a refusal of it is returned,
    /// not quietly lowered, and teaches the adapter nothing.
    #[tokio::test]
    async fn a_callers_refused_output_limit_is_returned_as_the_error() {
        let (address, server) =
            scripted_messages_server(vec![output_limit_refusal(90_000, 64_000)]);
        let provider = retrying(provider_at(address, "claude-opus-9"));
        let result = provider
            .complete(CompletionRequest {
                max_tokens: Some(90_000),
                ..crate::test_support::empty_completion_request()
            })
            .await;
        assert!(
            matches!(result, Err(ProviderError::HttpError { status: 400, .. })),
            "{result:?}"
        );
        assert_eq!(server.join().unwrap().len(), 1);
        assert_eq!(provider.output_limit("claude-opus-9"), None);
    }

    /// Each attempt of a stream is recorded with the request it sent: the
    /// refused one at the largest documented limit, the next at the limit
    /// the refusal stated.
    #[tokio::test]
    async fn each_streamed_attempt_records_the_output_limit_it_sent() {
        let stream_body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
        );
        let (address, server) = scripted_messages_server(vec![
            output_limit_refusal(ANTHROPIC_UNKNOWN_MODEL_OUTPUT_REQUEST, 32_000),
            (200, "text/event-stream", stream_body.to_owned()),
        ]);
        let provider = retrying(provider_at(address, "claude-opus-9"));
        let chunks: Vec<_> = provider
            .stream(crate::test_support::empty_completion_request())
            .collect()
            .await;
        assert!(
            !chunks
                .iter()
                .any(|chunk| matches!(chunk, StreamChunk::Error { .. })),
            "{chunks:?}"
        );
        let settled: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::ProviderAttempt(record) if record.ended_at_ms.is_some() => Some((
                    record.attempt,
                    record.request.as_ref().unwrap()["body"]["max_tokens"]
                        .as_u64()
                        .unwrap(),
                    record.outcome,
                    record.error.is_some(),
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            settled,
            [
                (
                    1,
                    u64::from(ANTHROPIC_UNKNOWN_MODEL_OUTPUT_REQUEST),
                    swage_core::ProviderAttemptOutcome::Failed,
                    true
                ),
                (
                    2,
                    32_000,
                    swage_core::ProviderAttemptOutcome::Succeeded,
                    false
                ),
            ]
        );
        assert_eq!(
            sent_output_limits(server),
            [u64::from(ANTHROPIC_UNKNOWN_MODEL_OUTPUT_REQUEST), 32_000]
        );
        assert_eq!(provider.output_limit("claude-opus-9"), Some(32_000));
    }

    fn event(event_type: &str, data: &str) -> SseEvent {
        SseEvent {
            event_type: Some(event_type.to_owned()),
            data: data.to_owned(),
        }
    }

    async fn fixture_stream_chunks(
        events: Vec<Result<SseEvent, ProviderError>>,
    ) -> Vec<StreamChunk> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        forward_anthropic_stream(
            StreamResponseMetadata {
                wrapped: None,
                status: 200,
                request_id: Some("req_fixture".to_owned()),
            },
            ProviderConfig::new("key", "claude-test", "http://localhost")
                .reasoning_origin(ADAPTER, "claude-test"),
            futures::stream::iter(events),
            tx,
        )
        .await;
        let mut chunks = Vec::new();
        while let Some(chunk) = rx.recv().await {
            chunks.push(chunk);
        }
        chunks
    }

    async fn fixture_chunks(events: Vec<SseEvent>) -> Vec<StreamChunk> {
        fixture_stream_chunks(events.into_iter().map(Ok).collect()).await
    }

    // --- parse_sse_event ---

    #[test]
    fn parse_content_block_delta_text() {
        let ev = event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}"#,
        );
        let chunk = AnthropicProvider::parse_sse_event(ADAPTER, &ev).unwrap();
        assert!(matches!(chunk, StreamChunk::Delta { ref content } if content == "hello"));
    }

    #[test]
    fn parse_content_block_delta_non_text_returns_none() {
        // Non-text deltas (e.g. input_json_delta for tool use) should be ignored.
        let ev = event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
        );
        assert!(AnthropicProvider::parse_sse_event(ADAPTER, &ev).is_none());
    }

    #[tokio::test]
    async fn completed_empty_fixture_is_an_anomaly_with_terminal_witness() {
        let chunks = fixture_chunks(vec![
            event(
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":17,"output_tokens":0}}}"#,
            ),
            event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}"#,
            ),
            event("message_stop", r#"{"type":"message_stop"}"#),
        ])
        .await;

        let witness = chunks
            .iter()
            .find_map(|chunk| match chunk {
                StreamChunk::ProviderResponseWitness(witness) => Some(witness),
                _ => None,
            })
            .expect("stream should retain the response witness");
        assert_eq!(witness.http_status, 200);
        assert_eq!(witness.request_id.as_deref(), Some("req_fixture"));
        assert_eq!(witness.terminal_event.as_deref(), Some("message_stop"));
        assert_eq!(witness.stop_reason.as_deref(), Some("end_turn"));
        assert_eq!(witness.usage.as_ref().unwrap().input_tokens, Some(17));
        assert!(witness.content_blocks.is_empty());
        assert!(matches!(
            chunks.last(),
            Some(StreamChunk::ProviderAnomaly { .. })
        ));
    }

    #[tokio::test]
    async fn completed_non_text_fixture_is_an_anomaly_without_retaining_content() {
        let secret_thinking = "private chain of thought";
        let chunks = fixture_chunks(vec![
            event(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            ),
            event(
                "content_block_delta",
                &serde_json::json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "thinking_delta", "thinking": secret_thinking}
                })
                .to_string(),
            ),
            event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}"#,
            ),
            event("message_stop", r#"{"type":"message_stop"}"#),
        ])
        .await;

        let witness = chunks
            .iter()
            .find_map(|chunk| match chunk {
                StreamChunk::ProviderResponseWitness(witness) => Some(witness),
                _ => None,
            })
            .expect("stream should retain the response witness");
        assert_eq!(
            witness.content_blocks,
            vec![ProviderContentBlockWitness {
                block_type: "thinking".to_owned(),
                count: 1,
                bytes: secret_thinking.len() as u64,
            }]
        );
        let serialised = serde_json::to_string(witness).unwrap();
        assert!(!serialised.contains(secret_thinking));
        assert!(matches!(
            chunks.last(),
            Some(StreamChunk::ProviderAnomaly { .. })
        ));
    }

    #[tokio::test]
    async fn reasoning_only_response_can_end_at_the_output_limit() {
        let chunks = fixture_chunks(vec![
            event(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            ),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"partial reasoning"}}"#,
            ),
            event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"},"usage":{"output_tokens":24}}"#,
            ),
            event("message_stop", r#"{"type":"message_stop"}"#),
        ])
        .await;

        assert!(matches!(
            chunks.last(),
            Some(StreamChunk::Done {
                finish_reason: Some(FinishReason::Length)
            })
        ));
    }

    #[tokio::test]
    async fn completed_tool_only_fixture_is_not_an_anomaly() {
        let chunks = fixture_chunks(vec![
            event(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tool_1","name":"lookup","input":{}}}"#,
            ),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"status\"}"}}"#,
            ),
            event("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
            event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":12}}"#,
            ),
            event("message_stop", r#"{"type":"message_stop"}"#),
        ])
        .await;

        assert!(chunks.iter().any(|chunk| matches!(
            chunk,
            StreamChunk::ToolUse { .. } | StreamChunk::ToolUseAt { .. }
        )));
        assert!(
            chunks
                .iter()
                .all(|chunk| !matches!(chunk, StreamChunk::ProviderAnomaly { .. }))
        );
        assert!(matches!(
            chunks.last(),
            Some(StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse)
            })
        ));
    }

    #[tokio::test]
    async fn eof_without_message_stop_is_an_anomaly_with_terminal_witness() {
        let chunks = fixture_chunks(vec![event(
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":17,"output_tokens":0}}}"#,
        )])
        .await;

        // The usage the stream reported goes out as it arrives.
        assert!(matches!(chunks[0], StreamChunk::Usage(_)), "{chunks:?}");
        let StreamChunk::ProviderResponseWitness(witness) = &chunks[1] else {
            panic!("the response witness precedes the failure: {chunks:?}");
        };
        assert_eq!(witness.terminal_event.as_deref(), Some("message_start"));
        assert!(matches!(chunks[2], StreamChunk::ProviderAnomaly { .. }));
    }

    #[tokio::test]
    async fn transport_error_retains_accumulated_witness_before_failing() {
        let chunks = fixture_stream_chunks(vec![
            Ok(event(
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":17,"output_tokens":0}}}"#,
            )),
            Ok(event(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            )),
            Ok(event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"partial"}}"#,
            )),
            Err(ProviderError::StreamError("connection lost".to_owned())),
        ])
        .await;

        assert_eq!(
            chunks[0],
            StreamChunk::Usage(TokenUsage::new(17, 0)),
            "the usage the stream reported goes out as it arrives"
        );
        assert!(matches!(
            &chunks[1],
            StreamChunk::Reasoning { content, details: None } if content == "partial"
        ));
        let StreamChunk::ProviderResponseWitness(witness) = &chunks[2] else {
            panic!("the response witness precedes the failure: {chunks:?}");
        };
        assert_eq!(witness.http_status, 200);
        assert_eq!(witness.request_id.as_deref(), Some("req_fixture"));
        assert_eq!(
            witness.terminal_event.as_deref(),
            Some("content_block_delta")
        );
        assert_eq!(witness.usage.as_ref().unwrap().input_tokens, Some(17));
        assert_eq!(
            witness.content_blocks,
            vec![ProviderContentBlockWitness {
                block_type: "thinking".to_owned(),
                count: 1,
                bytes: 7,
            }]
        );
        assert!(matches!(
            &chunks[3],
            StreamChunk::Error { message } if message.contains("connection lost")
        ));
        assert_eq!(chunks.len(), 4);
    }

    #[tokio::test]
    async fn error_event_forwards_witness_then_error_and_stops() {
        let chunks = fixture_chunks(vec![
            event(
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":3,"output_tokens":0}}}"#,
            ),
            event(
                "error",
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Server overloaded"}}"#,
            ),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"must not escape"}}"#,
            ),
        ])
        .await;

        assert!(matches!(chunks[0], StreamChunk::Usage(_)));
        assert!(matches!(chunks[1], StreamChunk::ProviderResponseWitness(_)));
        assert!(matches!(chunks[2], StreamChunk::Error { .. }));
        assert_eq!(
            chunks.len(),
            3,
            "forwarding must terminate at the error frame"
        );
    }

    #[tokio::test]
    async fn nameless_tool_use_forwards_an_error_without_a_tool_call() {
        let chunks = fixture_chunks(vec![
            event(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_missing_name"}}"#,
            ),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"must not escape"}}"#,
            ),
        ])
        .await;

        assert!(matches!(chunks[0], StreamChunk::ProviderResponseWitness(_)));
        assert!(matches!(
            &chunks[1],
            StreamChunk::Error { message } if message.contains("tool_use block is missing a name")
        ));
        assert!(
            chunks.iter().all(|chunk| !matches!(
                chunk,
                StreamChunk::ToolUse { .. } | StreamChunk::ToolUseAt { .. }
            )),
            "a malformed provider block must not enter the tool replay path"
        );
        assert_eq!(
            chunks.len(),
            2,
            "forwarding must stop at the malformed tool block"
        );
    }

    #[tokio::test]
    async fn malformed_tool_use_frame_settles_the_attempt_with_an_error() {
        let chunks = fixture_chunks(vec![
            event("content_block_start", "{not-json"),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"still forwarded"}}"#,
            ),
        ])
        .await;

        assert!(matches!(
            &chunks[..],
            [StreamChunk::ProviderResponseWitness(_), StreamChunk::Error { message }]
                if message.contains("failed to parse Anthropic tool-use frame")
        ));
    }

    #[test]
    fn parse_error_event() {
        let ev = event(
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Server overloaded"}}"#,
        );
        let chunk = AnthropicProvider::parse_sse_event(ADAPTER, &ev).unwrap();
        assert!(
            matches!(chunk, StreamChunk::Error { ref message } if message.contains("overloaded"))
        );
    }

    #[test]
    fn parse_unknown_event_type_returns_none() {
        // message_start, content_block_start are informational and not surfaced.
        let ev = event("message_start", r#"{"type":"message_start"}"#);
        assert!(AnthropicProvider::parse_sse_event(ADAPTER, &ev).is_none());
    }

    #[tokio::test]
    async fn stream_reports_malformed_message_delta() {
        let chunks = fixture_chunks(vec![event("message_delta", "{not-json")]).await;
        assert!(matches!(
            chunks.last(),
            Some(StreamChunk::Error { message }) if message.contains("failed to parse Anthropic SSE payload")
        ));
    }

    #[test]
    fn parse_event_without_event_type_returns_none() {
        let ev = SseEvent {
            event_type: None,
            data: "data".to_owned(),
        };
        assert!(AnthropicProvider::parse_sse_event(ADAPTER, &ev).is_none());
    }

    // --- request building ---

    /// Each of the two request builders sends the caller's own limit as
    /// it is, fills an absent one with the documented limit of the model the
    /// request names, and asks for the largest documented limit for a model
    /// the table does not name.
    #[test]
    fn request_paths_preserve_explicit_and_default_token_limits() {
        let provider = AnthropicProvider::new("key", "claude-opus-5-5");
        let completion = |max_tokens| CompletionRequest {
            effort: None,
            messages: vec![],
            model: None,
            max_tokens,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        assert_eq!(
            provider
                .build_request_for_completion(&completion(None), false)
                .max_tokens,
            128_000
        );
        assert_eq!(
            provider
                .build_request_for_completion(&completion(Some(91)), false)
                .max_tokens,
            91
        );
        let overriding_model = CompletionRequest {
            model: Some("claude-haiku-4-5-20251001".into()),
            ..completion(None)
        };
        assert_eq!(
            provider
                .build_request_for_completion(&overriding_model, false)
                .max_tokens,
            64_000,
            "the request's own model, not the configured one, names the limit"
        );
        let unvouched_model = CompletionRequest {
            model: Some("some-other-model".into()),
            ..completion(None)
        };
        assert_eq!(
            provider
                .build_request_for_completion(&unvouched_model, false)
                .max_tokens,
            ANTHROPIC_UNKNOWN_MODEL_OUTPUT_REQUEST
        );

        let tool_completion = |max_tokens| ToolCompletionRequest {
            messages: vec![],
            model: None,
            max_tokens,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        assert_eq!(
            provider
                .build_request_for_tool_completion(&tool_completion(None), false)
                .max_tokens,
            128_000
        );
        assert_eq!(
            provider
                .build_request_for_tool_completion(&tool_completion(Some(117)), false)
                .max_tokens,
            117
        );
    }

    #[test]
    fn count_request_carries_the_prompt_and_no_generation_parameters() {
        let provider = AnthropicProvider::new("key", "configured-model");
        let request = CompletionRequest {
            effort: Some(resolved(Effort::High)),
            messages: vec![
                ChatMessage::new(Role::System, "You are terse."),
                ChatMessage::new(Role::User, "How long is this?"),
            ],
            model: Some("override-model".into()),
            max_tokens: Some(64),
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };

        let body = serde_json::to_value(provider.build_count_request(&request)).unwrap();

        assert_eq!(body["model"], "override-model");
        assert_eq!(body["system"][0]["text"], "You are terse.");
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["role"], "user");
        // Counting reads the prompt; generation parameters have no meaning
        // at this endpoint and must not appear.
        for absent in ["max_tokens", "stream", "output_config", "thinking"] {
            assert!(
                body.get(absent).is_none(),
                "{absent} must not reach count_tokens"
            );
        }
    }

    #[test]
    fn count_tokens_response_parses_the_input_token_figure() {
        let response: CountTokensResponse =
            serde_json::from_str(r#"{"input_tokens": 2095}"#).unwrap();
        assert_eq!(response.input_tokens, 2095);
    }

    #[test]
    fn completion_request_hoists_output_requirements_to_system_field() {
        let provider = AnthropicProvider::new("key", "model");
        let declaration = "## Output Requirements\n\nReturn ONLY schema-compliant JSON.";
        let request = CompletionRequest {
            effort: None,
            messages: vec![
                ChatMessage::new(Role::User, "Return JSON"),
                ChatMessage::new(Role::System, declaration),
            ],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };

        let body =
            serde_json::to_value(provider.build_request_for_completion(&request, false)).unwrap();

        assert_eq!(body["system"][0]["text"], declaration);
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["role"], "user");
    }

    fn resolved(level: Effort) -> swage_core::ResolvedEffort {
        resolved_for("claude-opus-4-6", level)
    }

    fn resolved_for(model: &str, level: Effort) -> swage_core::ResolvedEffort {
        swage_core::resolve_effort(level, &model_effort_capability(model).unwrap())
    }

    fn effort_request(effort: Option<swage_core::ResolvedEffort>) -> CompletionRequest {
        CompletionRequest {
            effort,
            messages: vec![ChatMessage::new(Role::User, "Think carefully")],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    #[test]
    fn every_native_level_maps_to_both_anthropic_controls() {
        let provider = AnthropicProvider::new("key", "model");
        for (level, expected) in [
            (Effort::Low, "low"),
            (Effort::Medium, "medium"),
            (Effort::High, "high"),
            (Effort::Max, "max"),
        ] {
            let body = serde_json::to_value(
                provider
                    .build_request_for_completion(&effort_request(Some(resolved(level))), false),
            )
            .unwrap();
            assert_eq!(body["output_config"]["effort"], expected);
            assert_eq!(body["thinking"]["type"], "adaptive");
            assert_eq!(body["thinking"]["display"], "omitted");
        }
    }

    /// The adapter expresses the resolved control, never the intent: a level
    /// Anthropic lacks arrives already clamped, and `off` arrives as the
    /// model's own disable.
    #[test]
    fn a_resolved_clamp_and_a_disable_reach_the_wire_as_resolved() {
        let provider = AnthropicProvider::new("key", "model");

        let clamped = resolved(Effort::Xhigh);
        assert_eq!(clamped.clamped_to, Some(Effort::High));
        let body = serde_json::to_value(
            provider.build_request_for_completion(&effort_request(Some(clamped)), false),
        )
        .unwrap();
        assert_eq!(body["output_config"]["effort"], "high");

        let off = resolved(Effort::Off);
        assert_eq!(off.control, EffortControl::Disabled);
        let body = serde_json::to_value(
            provider.build_request_for_completion(&effort_request(Some(off)), false),
        )
        .unwrap();
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body["thinking"].get("display").is_none());
        assert!(!body.as_object().unwrap().contains_key("output_config"));
    }

    #[test]
    fn off_only_effort_never_turns_a_named_level_into_disabled_thinking() {
        let provider = AnthropicProvider::new("key", "claude-opus-5");
        for level in Effort::ALL {
            let resolved = swage_core::resolve_effort(level, &EffortCapability::OffOnly);
            let body = serde_json::to_value(
                provider.build_request_for_completion(&effort_request(Some(resolved)), false),
            )
            .unwrap();
            if level == Effort::Off {
                assert_eq!(body["thinking"]["type"], "disabled");
            } else {
                assert!(body.get("thinking").is_none(), "{level}: {body}");
            }
            assert!(body.get("output_config").is_none());
        }
    }

    #[test]
    fn effort_capability_is_declared_for_claude_models_only() {
        let provider = AnthropicProvider::new("key", "claude-opus-5");
        assert!(provider.effort_capability("claude-opus-5").is_some());
        assert!(provider.effort_capability("some-other-model").is_none());
    }

    /// Documented ids and their dated snapshots resolve to their published
    /// limits; longer versions and arbitrary suffixes stay undeclared.
    #[test]
    fn output_limit_is_declared_for_documented_models_only() {
        for (model, limit) in [
            ("claude-fable-5-1", 128_000),
            ("claude-fable-5", 128_000),
            ("claude-mythos-5-1", 128_000),
            ("claude-mythos-5", 128_000),
            ("claude-opus-5-5", 128_000),
            ("claude-opus-5", 128_000),
            ("claude-sonnet-5-5", 128_000),
            ("claude-sonnet-5", 128_000),
            ("claude-haiku-5-5", 128_000),
            ("claude-opus-4-8", 128_000),
            ("claude-opus-4-7", 128_000),
            ("claude-opus-4-6", 128_000),
            ("claude-sonnet-4-6", 128_000),
            ("claude-opus-4-5", 64_000),
            ("claude-haiku-4-5", 64_000),
        ] {
            for id in [
                model.to_owned(),
                format!("{model}-20261019"),
                format!(" \t{} \n", model.to_ascii_uppercase()),
            ] {
                assert_eq!(anthropic_output_limit(&id), Some(limit), "{id:?}");
            }
        }
        for model in ["claude-opus-4-5-20251101", "claude-haiku-4-5-20251001"] {
            assert_eq!(anthropic_output_limit(model), Some(64_000), "{model}");
        }
        for model in [
            "claude-opus-50",
            "claude-sonnet-5-undocumented",
            "claude-opus-4-60",
            "claude-opus-4-5@20251102",
            "claude-haiku-4-5@20251002",
            "claude-haiku-5",
            "claude-opus-5-5-1",
            "claude-fable-5-2",
            "claude-mythos-5-2",
            "claude-sonnet-5-6",
            "claude-haiku-5-6",
            "claude-opus-5-",
            "claude-opus-5-2026101",
            "claude-opus-5-202610190",
            "claude-opus-5-2026101x",
            "claude-opus-5-２０２６１０１９",
            "claude-opus-5-20261019-extra",
            "claude-opus-5-5-20261019-20261019",
            "claude-3-5-sonnet-20241022",
            "some-other-model",
            "",
        ] {
            assert_eq!(anthropic_output_limit(model), None, "{model}");
        }
    }

    /// The declaration is bound to the documented control: each model is
    /// offered the levels Anthropic's effort page gives it, and the wire
    /// sends every declared level as itself.
    #[test]
    fn each_documented_model_is_offered_its_documented_levels() {
        let to_high = vec![Effort::Low, Effort::Medium, Effort::High];
        let to_max = vec![Effort::Low, Effort::Medium, Effort::High, Effort::Max];
        let to_xhigh_and_max = vec![
            Effort::Low,
            Effort::Medium,
            Effort::High,
            Effort::Xhigh,
            Effort::Max,
        ];
        for (model, expected, expected_disable) in [
            ("claude-fable-5-2", &to_xhigh_and_max, false),
            ("claude-fable-5-1", &to_xhigh_and_max, false),
            ("claude-fable-5", &to_xhigh_and_max, false),
            ("claude-mythos-5-2", &to_xhigh_and_max, false),
            ("claude-mythos-5-1", &to_xhigh_and_max, false),
            ("claude-mythos-5", &to_xhigh_and_max, false),
            ("claude-opus-5-5", &to_xhigh_and_max, false),
            ("claude-opus-5", &to_xhigh_and_max, true),
            ("claude-opus-5-20261001", &to_xhigh_and_max, true),
            ("claude-sonnet-5-5", &to_xhigh_and_max, false),
            ("claude-sonnet-5", &to_xhigh_and_max, true),
            ("claude-haiku-5-5", &to_xhigh_and_max, true),
            ("claude-opus-4-7", &to_xhigh_and_max, true),
            ("claude-opus-4-6", &to_max, true),
            ("claude-sonnet-4-6", &to_max, true),
            ("claude-mythos-preview", &to_max, false),
            ("claude-opus-4-5-20251101", &to_high, true),
        ] {
            let capability = model_effort_capability(model).unwrap();
            capability.validate().unwrap();
            let EffortCapability::Levels {
                mut levels,
                can_disable,
            } = capability
            else {
                panic!("Anthropic declares named levels");
            };
            assert_eq!(can_disable, expected_disable, "{model}");
            levels.sort();
            assert_eq!(&levels, expected, "{model}");
            for level in levels {
                let (output_config, _) =
                    anthropic_effort_controls(EffortControl::Level { level }, model);
                assert_eq!(
                    output_config.map(|config| config.effort),
                    Some(level.as_str()),
                    "{level} is sent as itself"
                );
            }
        }
        for model in ["claude-haiku-4-5", "claude-sonnet-4-5", "claude-3-7-sonnet"] {
            assert!(model_effort_capability(model).is_none(), "{model}");
        }
    }

    /// Opus 4.5 refuses `thinking: {type: "adaptive"}`, so its level is
    /// sent without it; a model that takes adaptive thinking gets both.
    #[test]
    fn a_level_goes_without_adaptive_thinking_where_the_model_refuses_it() {
        for (model, adaptive) in [
            ("claude-opus-4-5-20251101", false),
            ("claude-opus-4-6", true),
        ] {
            let provider = AnthropicProvider::new("key", model);
            let body = serde_json::to_value(provider.build_request_for_completion(
                &effort_request(Some(resolved_for(model, Effort::Medium))),
                false,
            ))
            .unwrap();
            assert_eq!(body["output_config"]["effort"], "medium", "{model}");
            assert_eq!(body.get("thinking").is_some(), adaptive, "{model}");
        }
    }

    #[test]
    fn xhigh_reaches_the_wire_as_itself_where_the_model_takes_it() {
        let provider = AnthropicProvider::new("key", "claude-opus-5-5");
        let level = resolved_for("claude-opus-5-5", Effort::Xhigh);
        assert_eq!(level.clamped_to, None);
        let body = serde_json::to_value(
            provider.build_request_for_completion(&effort_request(Some(level)), false),
        )
        .unwrap();
        assert_eq!(body["output_config"]["effort"], "xhigh");
    }

    #[test]
    fn completion_without_effort_omits_anthropic_output_config() {
        let provider = AnthropicProvider::new("key", "model");
        let body = serde_json::to_value(
            provider.build_request_for_completion(&effort_request(None), false),
        )
        .unwrap();
        assert!(!body.as_object().unwrap().contains_key("output_config"));
        assert!(!body.as_object().unwrap().contains_key("thinking"));
    }

    // --- tool definitions in wire request ---

    #[test]
    fn anthropic_tool_serialises_with_correct_field_names() {
        let tool = AnthropicTool {
            name: "read_file".into(),
            description: "Read file contents".into(),
            input_schema: serde_json::json!({"type": "object"}),
        };
        let json = serde_json::to_value(&tool).unwrap();
        assert_eq!(json["name"], "read_file");
        assert_eq!(json["description"], "Read file contents");
        assert_eq!(json["input_schema"]["type"], "object");
    }

    // --- build_tool_result_messages ---

    #[test]
    fn build_tool_result_messages_produces_two_messages() {
        let tool_calls = vec![ToolCall {
            call_id: "toolu_01".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "ls" }),
        }];
        let tool_results = vec![ToolResult {
            call_id: "toolu_01".into(),
            content: "file1.txt\nfile2.txt".into(),
            is_error: false,
        }];

        let messages =
            AnthropicProvider::build_tool_result_messages(&tool_calls, &tool_results, "");

        // Must produce exactly two messages: assistant (with tool_use) + user (with tool_result).
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, "assistant");
        assert_eq!(messages[1].role, "user");
    }

    #[test]
    fn build_tool_result_messages_assistant_contains_tool_use_blocks() {
        let tool_calls = vec![ToolCall {
            call_id: "toolu_01".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "ls" }),
        }];
        let tool_results = vec![ToolResult {
            call_id: "toolu_01".into(),
            content: "output".into(),
            is_error: false,
        }];

        let messages =
            AnthropicProvider::build_tool_result_messages(&tool_calls, &tool_results, "");
        let json = serde_json::to_value(&messages[0]).unwrap();

        let blocks = json["content"]
            .as_array()
            .expect("assistant content should be array");
        // Tool_use block must appear with Anthropic's required fields.
        let tool_use = blocks
            .iter()
            .find(|b| b["type"] == "tool_use")
            .expect("must have a tool_use block");
        assert_eq!(tool_use["id"], "toolu_01");
        assert_eq!(tool_use["name"], "bash");
        assert_eq!(tool_use["input"]["command"], "ls");
    }

    #[test]
    fn build_tool_result_messages_user_contains_tool_result_blocks() {
        let tool_calls = vec![ToolCall {
            call_id: "toolu_01".into(),
            name: "bash".into(),
            arguments: serde_json::json!({}),
        }];
        let tool_results = vec![ToolResult {
            call_id: "toolu_01".into(),
            content: "file1.txt".into(),
            is_error: false,
        }];

        let messages =
            AnthropicProvider::build_tool_result_messages(&tool_calls, &tool_results, "");
        let json = serde_json::to_value(&messages[1]).unwrap();

        let blocks = json["content"]
            .as_array()
            .expect("user content should be array");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "tool_result");
        // Anthropic uses tool_use_id to match result to call.
        assert_eq!(blocks[0]["tool_use_id"], "toolu_01");
        assert_eq!(blocks[0]["content"], "file1.txt");
        // is_error should not be set (false is the default)
        assert!(blocks[0].get("is_error").is_none() || blocks[0]["is_error"] == false);
    }

    #[test]
    fn build_tool_result_messages_error_result_sets_is_error() {
        let tool_calls = vec![ToolCall {
            call_id: "toolu_02".into(),
            name: "bash".into(),
            arguments: serde_json::json!({}),
        }];
        let tool_results = vec![ToolResult {
            call_id: "toolu_02".into(),
            content: "command not found".into(),
            is_error: true,
        }];

        let messages =
            AnthropicProvider::build_tool_result_messages(&tool_calls, &tool_results, "");
        let json = serde_json::to_value(&messages[1]).unwrap();
        let blocks = json["content"].as_array().unwrap();
        assert_eq!(blocks[0]["is_error"], true);
    }

    #[test]
    fn image_parts_use_anthropics_url_and_base64_sources() {
        let message = ChatMessage::new_parts(
            Role::User,
            vec![
                ContentPart::Text {
                    text: "Describe these images".into(),
                },
                ContentPart::ImageUrl {
                    url: "https://example.test/cat.png".into(),
                },
                ContentPart::ImageUrl {
                    url: "data:image/png;base64,cG5nLWJ5dGVz".into(),
                },
            ],
        );

        let (_system, messages) = AnthropicProvider::to_anthropic_messages(&[message], &|_| true);
        let body = serde_json::to_value(&messages[0]).unwrap();
        assert_eq!(
            body["content"],
            serde_json::json!([
                {"type": "text", "text": "Describe these images"},
                {"type": "image", "source": {"type": "url", "url": "https://example.test/cat.png"}},
                {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "cG5nLWJ5dGVz"}}
            ])
        );
    }

    #[test]
    fn image_only_user_keeps_the_image_block() {
        let message = ChatMessage::new_parts(
            Role::User,
            vec![ContentPart::ImageUrl {
                url: "https://example.test/cat.png".into(),
            }],
        );

        let (_system, messages) = AnthropicProvider::to_anthropic_messages(&[message], &|_| true);
        let body = serde_json::to_value(&messages[0]).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                "role": "user",
                "content": [{"type": "image", "source": {"type": "url", "url": "https://example.test/cat.png"}}]
            })
        );
    }

    #[test]
    fn provider_request_snapshot_uses_messages_wire_body() {
        let provider = AnthropicProvider::from_config(ProviderConfig::new(
            "key",
            "claude-3-5-sonnet",
            "https://api.anthropic.com",
        ));
        let request = CompletionRequest {
            effort: None,
            messages: vec![
                ChatMessage::new(Role::System, "Be careful"),
                ChatMessage::new(Role::User, "Use a tool"),
            ],
            model: None,
            max_tokens: Some(100),
            temperature: None,
            stop_sequences: None,
            metadata: Some(serde_json::json!({"trace_id": "caller-owned"})),
            tool_definitions: vec![serde_json::json!({
                "name": "ping",
                "description": "Echoes the input value",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "value": { "type": "string" }
                    }
                }
            })],
        };

        let snapshot = provider.provider_request_snapshot(&request, true);

        assert_eq!(snapshot["provider"], "anthropic");
        assert_eq!(snapshot["protocol"], "messages");
        assert!(snapshot.get("endpoint").is_none());
        let destination = provider.provider_request_destination(&request, true);
        assert_eq!(
            destination.map(|d| d.url).as_deref(),
            Some("https://api.anthropic.com/v1/messages?beta=true")
        );
        assert_eq!(snapshot["stream"], true);
        assert!(snapshot["body"].get("metadata").is_none());
        assert_eq!(snapshot["body"]["system"][0]["text"], "Be careful");
        assert_eq!(snapshot["body"]["messages"][0]["role"], "user");
        assert_eq!(snapshot["body"]["tools"][0]["name"], "ping");
        assert_eq!(
            snapshot["divergences"],
            serde_json::json!([
                [
                    "swage_supplied",
                    "thinking and output_config express the Swage-resolved effort control"
                ],
                [
                    "dynamic_vendor_context",
                    "context_management is injected by the vendor harness at request time"
                ],
                [
                    "dynamic_vendor_context",
                    "native metadata identifiers are generated from vendor session and account state"
                ],
                [
                    "swage_supplied",
                    "max_tokens is the caller's value when present, else the model's documented or API-stated output limit, else the largest documented limit, lowered to the limit the API states if it refuses that"
                ],
                [
                    "swage_supplied",
                    "cache_control marks the system prompt, the message before the latest reply and the last message as prompt-cache breakpoints, each kept for an hour"
                ]
            ])
        );
    }

    #[test]
    fn tool_completion_does_not_guess_anthropic_metadata_mapping() {
        let provider = AnthropicProvider::new("key", "model");
        let request = ToolCompletionRequest {
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: Some(serde_json::json!({"session": "swage-owned"})),
            tool_definitions: vec![],
        };

        let body =
            serde_json::to_value(provider.build_request_for_tool_completion(&request, false))
                .unwrap();

        assert!(body.get("metadata").is_none());
    }

    #[test]
    fn build_tool_result_messages_includes_text_in_assistant_message() {
        // When the model produced text before the tool calls, that text must
        // appear as a text content block in the assistant message alongside the
        // tool_use blocks. Anthropic requires this for context continuity.
        let tool_calls = vec![ToolCall {
            call_id: "toolu_01".into(),
            name: "bash".into(),
            arguments: serde_json::json!({}),
        }];
        let tool_results = vec![ToolResult {
            call_id: "toolu_01".into(),
            content: "output".into(),
            is_error: false,
        }];

        let messages = AnthropicProvider::build_tool_result_messages(
            &tool_calls,
            &tool_results,
            "Let me run that for you.",
        );
        let json = serde_json::to_value(&messages[0]).unwrap();
        let blocks = json["content"].as_array().unwrap();

        // Must contain both a text block and a tool_use block.
        let text_block = blocks
            .iter()
            .find(|b| b["type"] == "text")
            .expect("must include text block when assistant_text is non-empty");
        assert_eq!(text_block["text"], "Let me run that for you.");
        assert!(blocks.iter().any(|b| b["type"] == "tool_use"));
    }

    #[test]
    fn build_tool_result_messages_multiple_tool_calls() {
        // Multiple tool calls in one turn must each get their own tool_use and
        // tool_result block, matched by call_id.
        let tool_calls = vec![
            ToolCall {
                call_id: "toolu_01".into(),
                name: "bash".into(),
                arguments: serde_json::json!({}),
            },
            ToolCall {
                call_id: "toolu_02".into(),
                name: "read_file".into(),
                arguments: serde_json::json!({}),
            },
        ];
        let tool_results = vec![
            ToolResult {
                call_id: "toolu_01".into(),
                content: "result1".into(),
                is_error: false,
            },
            ToolResult {
                call_id: "toolu_02".into(),
                content: "result2".into(),
                is_error: false,
            },
        ];

        let messages =
            AnthropicProvider::build_tool_result_messages(&tool_calls, &tool_results, "");
        let json_asst = serde_json::to_value(&messages[0]).unwrap();
        let json_user = serde_json::to_value(&messages[1]).unwrap();

        let asst_blocks = json_asst["content"].as_array().unwrap();
        let user_blocks = json_user["content"].as_array().unwrap();
        assert_eq!(
            asst_blocks
                .iter()
                .filter(|b| b["type"] == "tool_use")
                .count(),
            2
        );
        assert_eq!(
            user_blocks
                .iter()
                .filter(|b| b["type"] == "tool_result")
                .count(),
            2
        );
    }

    #[test]
    fn to_anthropic_messages_renders_canonical_tool_replay_blocks() {
        let messages = swage_core::build_tool_round_messages(
            &[ToolCall {
                call_id: "toolu_01".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "pwd"}),
            }],
            &[ToolResult {
                call_id: "toolu_01".into(),
                content: "/workspace".into(),
                is_error: false,
            }],
            "Checking.",
        );
        assert!(
            messages[0].tool_replay().is_some(),
            "fixture should exercise canonical replay"
        );

        let (_system, wire_messages) =
            AnthropicProvider::to_anthropic_messages(&messages, &|_| true);
        let assistant = serde_json::to_value(&wire_messages[0]).unwrap();
        let user = serde_json::to_value(&wire_messages[1]).unwrap();
        let assistant_blocks = assistant["content"].as_array().unwrap();
        let user_blocks = user["content"].as_array().unwrap();

        assert_eq!(assistant_blocks[0]["type"], "text");
        assert_eq!(assistant_blocks[0]["text"], "Checking.");
        assert_eq!(assistant_blocks[1]["type"], "tool_use");
        assert_eq!(assistant_blocks[1]["id"], "toolu_01");
        assert_eq!(assistant_blocks[1]["input"]["command"], "pwd");
        assert_eq!(user_blocks[0]["type"], "tool_result");
        assert_eq!(user_blocks[0]["tool_use_id"], "toolu_01");
        assert_eq!(user_blocks[0]["content"], "/workspace");
    }

    /// Another provider's conversation reaches the Messages API as it takes
    /// one: the reply that held only that provider's reasoning left out,
    /// each run of one role one message, the older tool shapes as
    /// `tool_use` and `tool_result` blocks, and the call's id in a form the
    /// API accepts, the same on call and result.
    #[test]
    fn another_providers_conversation_is_sent_as_the_messages_api_takes_it() {
        let provider = AnthropicProvider::from_config(crate::test_support::local_provider_config());
        let body = provider.provider_request_snapshot(
            &crate::test_support::another_providers_conversation(),
            false,
        )["body"]
            .clone();
        let messages = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "assistant", "user"], "{body:#}");
        let opening = messages[0]["content"].as_array().unwrap();
        let texts: Vec<&str> = opening
            .iter()
            .map(|b| b["text"].as_str().unwrap())
            .collect();
        assert_eq!(texts, ["Start.", "Read a.", "Then say what it holds."]);
        let call = &messages[1]["content"][0];
        assert_eq!(call["type"], "tool_use");
        let id = call["id"].as_str().unwrap();
        assert_ne!(id, crate::test_support::FOREIGN_CALL_ID);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );
        let answer = messages[2]["content"].as_array().unwrap();
        assert_eq!(answer[0]["type"], "tool_result");
        assert_eq!(answer[0]["tool_use_id"], id);
        assert_eq!(answer[1]["text"], "A notice.");
    }

    fn kept_thinking(provider: &str, model: &str, signature: &str) -> NativeReasoning {
        NativeReasoning {
            format: NativeReasoningFormat::AnthropicMessages,
            provider: provider.to_owned(),
            model: model.to_owned(),
            item: serde_json::json!({
                "type": "thinking",
                "thinking": "",
                "signature": signature,
            }),
        }
    }

    /// The image a tool result carries goes inside its `tool_result` block,
    /// after the result's text, for a model that reads images; an image read
    /// as its reference alone, and every image for a model that reads none,
    /// leaves the content as text.
    #[test]
    fn a_tool_result_image_goes_inside_the_tool_result_block() {
        use crate::test_support::{RESULT_IMAGE, tool_result_image_body};
        let read = tool_result_image_body(AnthropicProvider::from_config, true);
        let result = &read["messages"][2]["content"][0];
        assert_eq!(result["type"], "tool_result");
        let content = result["content"].as_array().expect("text and image blocks");
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "text");
        assert_eq!(
            content[1],
            serde_json::json!({
                "type": "image",
                "source": { "type": "base64", "media_type": "image/png", "data": RESULT_IMAGE },
            })
        );
        let unread = tool_result_image_body(AnthropicProvider::from_config, false);
        assert!(unread["messages"][2]["content"][0]["content"].is_string());
        assert!(!unread.to_string().contains(RESULT_IMAGE));
    }

    /// Reasoning a step supplied opens its assistant message as a thinking
    /// block without a signature where the model accepts supplied
    /// reasoning, in the request the inspector shows; otherwise the message
    /// goes as it would with none.
    #[test]
    fn supplied_reasoning_goes_as_an_unsigned_thinking_block_where_accepted() {
        use crate::test_support::{SUPPLIED, supplied_reasoning_body};
        let accepted = supplied_reasoning_body(AnthropicProvider::from_config, true);
        assert_eq!(
            accepted["messages"][1]["content"],
            serde_json::json!([
                { "type": "thinking", "thinking": SUPPLIED },
                { "type": "text", "text": "Yes." },
            ])
        );
        let refused = supplied_reasoning_body(AnthropicProvider::from_config, false);
        assert_eq!(refused["messages"][1]["content"], "Yes.");
        assert!(!refused.to_string().contains(SUPPLIED));
    }

    fn provider_for(provider: &str, replay: Option<ReasoningReplay>) -> AnthropicProvider {
        AnthropicProvider::from_config(
            ProviderConfig::new("key", "claude-test", "http://localhost")
                .with_provider_id(provider)
                .with_reasoning_replay(replay),
        )
    }

    /// A tool round's thinking goes back ahead of its call, as returned, to
    /// the model on the provider that produced it; another model's thinking,
    /// another provider's with the same model name, or reasoning in another
    /// provider's form, is left out; and a model set to have none sent back
    /// is sent none.
    #[test]
    fn own_thinking_opens_the_message_it_led_to_and_no_other_is_sent() {
        let mut messages = swage_core::build_tool_round_messages_with_reasoning(
            &[ToolCall {
                call_id: "toolu_01".into(),
                name: "bash".into(),
                arguments: serde_json::json!({"command": "pwd"}),
            }],
            &[ToolResult {
                call_id: "toolu_01".into(),
                content: "/workspace".into(),
                is_error: false,
            }],
            "",
            &[
                kept_thinking("house", "claude-test", "sig-own"),
                kept_thinking("house", "claude-other", "sig-other"),
                kept_thinking("mirror", "claude-test", "sig-mirror"),
                NativeReasoning {
                    format: NativeReasoningFormat::OpenaiResponses,
                    provider: "house".into(),
                    model: "claude-test".into(),
                    item: serde_json::json!({"type": "reasoning", "summary": []}),
                },
            ],
        );
        messages.push(
            ChatMessage::new(Role::Assistant, "Done.").with_reasoning(vec![kept_thinking(
                "house",
                "claude-test",
                "sig-reply",
            )]),
        );

        let (_system, wire_messages) =
            provider_for("house", None).wire_messages(&messages, "claude-test");
        let wire = serde_json::to_value(&wire_messages).unwrap();

        assert_eq!(
            wire[0]["content"],
            serde_json::json!([
                {"type": "thinking", "thinking": "", "signature": "sig-own"},
                {"type": "tool_use", "id": "toolu_01", "name": "bash", "input": {"command": "pwd"}},
            ])
        );
        assert_eq!(
            wire[2]["content"],
            serde_json::json!([
                {"type": "thinking", "thinking": "", "signature": "sig-reply"},
                {"type": "text", "text": "Done."},
            ])
        );

        for (provider, replay, model) in [
            ("house", None, "claude-third"),
            ("mirror-two", None, "claude-test"),
            ("house", Some(ReasoningReplay::Off), "claude-test"),
        ] {
            let (_system, elsewhere) =
                provider_for(provider, replay).wire_messages(&messages, model);
            let elsewhere = serde_json::to_value(&elsewhere).unwrap();
            assert_eq!(
                elsewhere[0]["content"][0]["type"], "tool_use",
                "{provider} {model}"
            );
            assert_eq!(elsewhere[2]["content"], "Done.", "{provider} {model}");
        }
    }

    /// Thinking streams in pieces and is kept whole, signature included, for
    /// the model the request named; a redacted block is kept as it came.
    #[tokio::test]
    async fn streamed_thinking_is_kept_whole_for_the_requested_model() {
        let chunks = fixture_chunks(vec![
            event(
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":0}}}"#,
            ),
            event(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
            ),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"first "}}"#,
            ),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"second"}}"#,
            ),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"c2ln"}}"#,
            ),
            event(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            event(
                "content_block_start",
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"ZW5j"}}"#,
            ),
            event(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":1}"#,
            ),
            event(
                "content_block_start",
                r#"{"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}"#,
            ),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"Answer."}}"#,
            ),
            event(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":2}"#,
            ),
            event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}"#,
            ),
            event("message_stop", r#"{"type":"message_stop"}"#),
        ])
        .await;

        let kept: Vec<&NativeReasoning> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::NativeReasoning(kept) => Some(kept),
                _ => None,
            })
            .collect();
        assert_eq!(
            kept,
            [
                &NativeReasoning {
                    format: NativeReasoningFormat::AnthropicMessages,
                    provider: "anthropic".into(),
                    model: "claude-test".into(),
                    item: serde_json::json!({
                        "type": "thinking",
                        "thinking": "first second",
                        "signature": "c2ln",
                    }),
                },
                &NativeReasoning {
                    format: NativeReasoningFormat::AnthropicMessages,
                    provider: "anthropic".into(),
                    model: "claude-test".into(),
                    item: serde_json::json!({"type": "redacted_thinking", "data": "ZW5j"}),
                },
            ]
        );
        assert!(
            chunks.iter().any(
                |chunk| matches!(chunk, StreamChunk::Delta { content } if content == "Answer.")
            )
        );
        assert!(matches!(chunks.last(), Some(StreamChunk::Done { .. })));
    }

    // --- multi-block content for tool results ---

    #[test]
    fn anthropic_message_with_string_content_serialises_as_string() {
        let msg = AnthropicMessage {
            role: "user".into(),
            content: MessageContent::Text("hello".into()),
        };
        let json = serde_json::to_value(&msg).unwrap();
        assert_eq!(json["content"], "hello");
    }

    #[test]
    fn anthropic_message_with_blocks_serialises_as_array() {
        let msg = AnthropicMessage {
            role: "user".into(),
            content: MessageContent::Blocks(vec![serde_json::json!({
                "type": "tool_result",
                "tool_use_id": "toolu_01",
                "content": "command output"
            })]),
        };
        let json = serde_json::to_value(&msg).unwrap();
        let blocks = json["content"].as_array().expect("content should be array");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[0]["tool_use_id"], "toolu_01");
    }

    // --- tool_use accumulator ---

    #[test]
    fn accumulator_emits_tool_use_on_complete_lifecycle() {
        // Simulates the 3-event tool_use sequence: start → delta(s) → stop.
        let mut acc = ToolUseAccumulator::new();

        let start = event(
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_01abc","name":"bash"}}"#,
        );
        assert_eq!(
            acc.process_event(&start),
            Some(StreamChunk::ToolPreparing {
                index: 1,
                name: Some("bash".into()),
                arguments: String::new(),
            })
        );

        let delta1 = event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"com"}}"#,
        );
        assert!(matches!(
            acc.process_event(&delta1),
            Some(StreamChunk::ToolPreparing {
                index: 1,
                name: None,
                ..
            })
        ));

        let delta2 = event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"mand\":\"ls\"}"}}"#,
        );
        assert!(matches!(
            acc.process_event(&delta2),
            Some(StreamChunk::ToolPreparing {
                index: 1,
                name: None,
                ..
            })
        ));

        let stop = event(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":1}"#,
        );
        let chunk = acc
            .process_event(&stop)
            .expect("should emit ToolUse on stop");
        match chunk {
            StreamChunk::ToolUseAt {
                index: 1,
                call:
                    ToolCall {
                        call_id,
                        name,
                        arguments,
                    },
                ..
            } => {
                assert_eq!(call_id, "toolu_01abc");
                assert_eq!(name, "bash");
                assert_eq!(arguments, serde_json::json!({"command": "ls"}));
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn accumulator_ignores_text_block_start() {
        // A text content_block_start should not activate tool accumulation.
        let mut acc = ToolUseAccumulator::new();

        let start = event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
        );
        assert!(acc.process_event(&start).is_none());

        // content_block_stop without pending tool should return None.
        let stop = event(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        );
        assert!(acc.process_event(&stop).is_none());
    }

    #[test]
    fn accumulator_ignores_unrelated_events() {
        let mut acc = ToolUseAccumulator::new();
        let ev = event("message_start", r#"{"type":"message_start"}"#);
        assert!(acc.process_event(&ev).is_none());
    }

    #[test]
    fn accumulator_reports_malformed_tool_use_frame() {
        let mut acc = ToolUseAccumulator::new();
        let ev = event("content_block_start", "{not-json");
        let chunk = acc.process_event(&ev).unwrap();
        assert!(matches!(
            chunk,
            StreamChunk::Error { message }
                if message.contains("failed to parse Anthropic tool-use frame")
        ));
    }

    #[test]
    fn accumulator_handles_empty_arguments() {
        let mut acc = ToolUseAccumulator::new();

        let start = event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_02","name":"list_files"}}"#,
        );
        acc.process_event(&start);

        // Single delta with the complete JSON.
        let delta = event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
        );
        acc.process_event(&delta);

        let stop = event(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        );
        let chunk = acc.process_event(&stop).unwrap();
        match chunk {
            StreamChunk::ToolUseAt {
                call: ToolCall { arguments, .. },
                ..
            } => {
                assert_eq!(arguments, serde_json::json!({}));
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    // --- map_stop_reason ---

    #[test]
    fn map_stop_reason_end_turn_maps_to_stop() {
        use swage_core::FinishReason;
        assert_eq!(
            map_stop_reason(Some("end_turn")).unwrap(),
            FinishReason::Stop
        );
    }

    #[test]
    fn map_stop_reason_tool_use_maps_to_tool_use() {
        use swage_core::FinishReason;
        assert_eq!(
            map_stop_reason(Some("tool_use")).unwrap(),
            FinishReason::ToolUse
        );
    }

    #[test]
    fn map_stop_reason_max_tokens_maps_to_length() {
        use swage_core::FinishReason;
        assert_eq!(
            map_stop_reason(Some("max_tokens")).unwrap(),
            FinishReason::Length
        );
    }

    #[test]
    fn map_stop_reason_unknown_and_none_map_to_unknown() {
        use swage_core::FinishReason;
        assert_eq!(
            map_stop_reason(Some("content_filter")).unwrap(),
            FinishReason::Unknown
        );
        assert_eq!(map_stop_reason(None).unwrap(), FinishReason::Unknown);
    }

    // --- ContentBlock enum deserialisation ---

    #[test]
    fn content_block_text_deserialises() {
        let json = r#"{"type":"text","text":"hello world"}"#;
        let block: ContentBlock = serde_json::from_str(json).unwrap();
        assert!(matches!(block, ContentBlock::Text { ref text } if text == "hello world"));
    }

    #[test]
    fn content_block_tool_use_deserialises() {
        let json = r#"{"type":"tool_use","id":"toolu_01","name":"bash","input":{"command":"ls"}}"#;
        let block: ContentBlock = serde_json::from_str(json).unwrap();
        match block {
            ContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "toolu_01");
                assert_eq!(name, "bash");
                assert_eq!(input["command"], "ls");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    // --- build_request_for_completion ---

    #[test]
    fn build_request_for_completion_extracts_system_message() {
        use swage_core::{ChatMessage, CompletionRequest, Role};
        let provider = AnthropicProvider::new("key", "claude-3-opus");
        let request = CompletionRequest {
            effort: None,
            messages: vec![
                ChatMessage::new(Role::System, "be helpful"),
                ChatMessage::new(Role::User, "hello"),
            ],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        let body = provider.build_request_for_completion(&request, false);
        let system = body.system.expect("the system prompt is sent");
        assert_eq!(system.len(), 1);
        assert_eq!(system[0]["text"], "be helpful");
        assert_eq!(body.messages.len(), 1);
        assert_eq!(body.messages[0].role, "user");
    }

    #[test]
    fn build_request_for_completion_uses_config_model_when_request_model_is_none() {
        use swage_core::CompletionRequest;
        let provider = AnthropicProvider::new("key", "claude-3-opus");
        let request = CompletionRequest {
            effort: None,
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        let body = provider.build_request_for_completion(&request, false);
        assert_eq!(body.model, "claude-3-opus");
    }

    #[test]
    fn build_request_for_completion_overrides_model_when_specified() {
        use swage_core::CompletionRequest;
        let provider = AnthropicProvider::new("key", "claude-3-opus");
        let request = CompletionRequest {
            effort: None,
            messages: vec![],
            model: Some("claude-3-haiku".into()),
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        let body = provider.build_request_for_completion(&request, false);
        assert_eq!(body.model, "claude-3-haiku");
    }

    #[test]
    fn build_request_for_completion_sets_stream_flag() {
        use swage_core::CompletionRequest;
        let provider = AnthropicProvider::new("key", "model");
        let request = CompletionRequest {
            effort: None,
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        let streaming = provider.build_request_for_completion(&request, true);
        let non_streaming = provider.build_request_for_completion(&request, false);
        assert_eq!(streaming.stream, Some(true));
        assert!(non_streaming.stream.is_none());
    }

    #[test]
    fn request_record_names_a_temperature_the_model_is_not_sent() {
        use swage_core::CompletionRequest;
        let provider = AnthropicProvider::new("key", "claude-haiku-5-5");
        let request = CompletionRequest {
            effort: None,
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: Some(0.7),
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        let snapshot = provider.provider_request_snapshot(&request, true);
        assert!(snapshot["body"].get("temperature").is_none());
        assert!(
            snapshot["divergences"]
                .as_array()
                .unwrap()
                .iter()
                .any(|entry| entry[1]
                    .as_str()
                    .unwrap()
                    .starts_with("temperature 0.7 was asked for and is not sent")),
            "{snapshot}"
        );
    }

    // --- build_request_for_tool_completion ---

    #[test]
    fn build_request_for_tool_completion_includes_tools() {
        use swage_core::ToolCompletionRequest;
        let provider = AnthropicProvider::new("key", "model");
        let request = ToolCompletionRequest {
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![serde_json::json!({
                "name": "search",
                "description": "Search the web",
                "input_schema": {
                    "type": "object",
                    "properties": { "query": { "type": "string" } }
                }
            })],
        };
        let body = provider.build_request_for_tool_completion(&request, false);
        let json = serde_json::to_value(&body).unwrap();
        let tools = json["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "search");
        assert_eq!(tools[0]["description"], "Search the web");
    }

    #[test]
    fn build_request_for_tool_completion_accepts_parameters_as_input_schema() {
        // OpenAI-style tool definitions use "parameters" instead of "input_schema".
        // The Anthropic provider should accept both field names transparently.
        use swage_core::ToolCompletionRequest;
        let provider = AnthropicProvider::new("key", "model");
        let request = ToolCompletionRequest {
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![serde_json::json!({
                "name": "bash",
                "description": "Run bash",
                "parameters": { "type": "object", "properties": {} }
            })],
        };
        let body = provider.build_request_for_tool_completion(&request, false);
        let json = serde_json::to_value(&body).unwrap();
        let tools = json["tools"].as_array().unwrap();
        // Anthropic requires input_schema — not parameters — in the wire format.
        assert!(
            tools[0].get("input_schema").is_some(),
            "input_schema should be present"
        );
        assert!(
            tools[0].get("parameters").is_none(),
            "parameters must not appear in Anthropic wire format"
        );
    }

    #[test]
    fn build_request_for_tool_completion_flattens_provider_facing_schema() {
        use swage_core::ToolCompletionRequest;
        let provider = AnthropicProvider::new("key", "model");
        let request = ToolCompletionRequest {
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![serde_json::json!({
                "name": "search",
                "description": "Search",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "minLength": 3,
                            "pattern": "^[a-z]+$"
                        },
                        "oneOf": { "type": "string" }
                    },
                    "required": ["query"],
                    "oneOf": [{"required": ["query"]}]
                }
            })],
        };

        let body = provider.build_request_for_tool_completion(&request, false);
        let json = serde_json::to_value(&body).unwrap();
        let schema = &json["tools"][0]["input_schema"];

        assert_eq!(schema["type"], "object");
        assert!(schema.get("oneOf").is_none());
        assert!(schema["properties"]["query"].get("minLength").is_none());
        assert!(schema["properties"]["query"].get("pattern").is_none());
        assert_eq!(schema["properties"]["oneOf"]["type"], "string");
        assert!(
            schema["description"]
                .as_str()
                .unwrap()
                .contains("requires `query`")
        );
    }

    #[test]
    fn accumulator_resets_after_emitting() {
        let mut acc = ToolUseAccumulator::new();

        // First tool call.
        acc.process_event(&event(
            "content_block_start",
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_01","name":"bash"}}"#,
        ));
        acc.process_event(&event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}"#,
        ));
        let first = acc.process_event(&event(
            "content_block_stop",
            r#"{"type":"content_block_stop","index":0}"#,
        ));
        assert!(first.is_some());

        // Second tool call — accumulator should handle it independently.
        acc.process_event(&event(
            "content_block_start",
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_02","name":"read_file"}}"#,
        ));
        acc.process_event(&event(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"/tmp\"}"}}"#,
        ));
        let second = acc
            .process_event(&event(
                "content_block_stop",
                r#"{"type":"content_block_stop","index":1}"#,
            ))
            .unwrap();
        match second {
            StreamChunk::ToolUseAt {
                call: ToolCall { call_id, name, .. },
                ..
            } => {
                assert_eq!(call_id, "toolu_02");
                assert_eq!(name, "read_file");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    fn conversation(turns: &[(Role, &str)]) -> CompletionRequest {
        CompletionRequest {
            effort: None,
            messages: std::iter::once(ChatMessage::new(Role::System, "Be careful."))
                .chain(
                    turns
                        .iter()
                        .map(|(role, text)| ChatMessage::new(*role, *text)),
                )
                .collect(),
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    /// The positions of the blocks a request body marks as cache
    /// breakpoints, as (message, block); the system prompt as message -1.
    fn breakpoints(body: &serde_json::Value) -> Vec<(i64, usize)> {
        let marked = |blocks: &serde_json::Value| -> Vec<usize> {
            blocks
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter(|(_, block)| block.get("cache_control").is_some())
                .map(|(position, _)| position)
                .collect()
        };
        let mut found: Vec<(i64, usize)> = marked(&body["system"])
            .into_iter()
            .map(|block| (-1, block))
            .collect();
        for (position, message) in body["messages"].as_array().unwrap().iter().enumerate() {
            for block in marked(&message["content"]) {
                found.push((position as i64, block));
            }
        }
        found
    }

    /// The Messages API reads from its cache only what a request marks: the
    /// system prompt, the message the request before this one ended on and
    /// the last message are marked, each for an hour, and the first request
    /// of a conversation marks its one message.
    #[test]
    fn a_request_marks_its_cache_breakpoints() {
        let provider = AnthropicProvider::new("key", "claude-opus-5-5");
        let first = serde_json::to_value(
            provider.build_request_for_completion(&conversation(&[(Role::User, "hello")]), true),
        )
        .unwrap();
        assert_eq!(breakpoints(&first), [(-1, 0), (0, 0)]);
        assert_eq!(
            first["system"][0]["cache_control"],
            serde_json::json!({ "type": "ephemeral", "ttl": "1h" })
        );

        let next = serde_json::to_value(provider.build_request_for_completion(
            &conversation(&[
                (Role::User, "hello"),
                (Role::Assistant, "hi"),
                (Role::User, "and again"),
            ]),
            true,
        ))
        .unwrap();
        assert_eq!(breakpoints(&next), [(-1, 0), (0, 0), (2, 0)]);
    }

    /// Moving a breakpoint changes nothing the cache keys on: a turn's
    /// request opens with exactly what the turn before it sent, once the
    /// markers are set aside.
    #[test]
    fn the_next_turn_opens_as_the_last_one_did() {
        fn unmarked(mut value: serde_json::Value) -> serde_json::Value {
            fn strip(value: &mut serde_json::Value) {
                match value {
                    serde_json::Value::Object(map) => {
                        map.remove("cache_control");
                        map.values_mut().for_each(strip);
                    }
                    serde_json::Value::Array(items) => items.iter_mut().for_each(strip),
                    _ => {}
                }
            }
            strip(&mut value);
            value
        }
        let provider = AnthropicProvider::new("key", "claude-opus-5-5");
        let first = unmarked(
            serde_json::to_value(
                provider
                    .build_request_for_completion(&conversation(&[(Role::User, "hello")]), true),
            )
            .unwrap(),
        );
        let next = unmarked(
            serde_json::to_value(provider.build_request_for_completion(
                &conversation(&[
                    (Role::User, "hello"),
                    (Role::Assistant, "hi"),
                    (Role::User, "and again"),
                ]),
                true,
            ))
            .unwrap(),
        );
        assert_eq!(first["system"], next["system"]);
        assert_eq!(first["messages"][0], next["messages"][0]);
    }

    /// A thinking block takes no breakpoint: the reply's last other block
    /// carries it.
    #[test]
    fn a_breakpoint_passes_over_thinking() {
        let mut messages = vec![AnthropicMessage {
            role: "assistant".into(),
            content: MessageContent::Blocks(vec![
                serde_json::json!({ "type": "text", "text": "answer" }),
                serde_json::json!({ "type": "thinking", "thinking": "hm", "signature": "s" }),
            ]),
        }];
        assert!(mark_cache_breakpoints(None, &mut messages).is_none());
        let blocks = messages[0].content.take_blocks();
        assert!(blocks[0].get("cache_control").is_some());
        assert!(blocks[1].get("cache_control").is_none());
    }

    #[tokio::test]
    async fn input_requires_both_cache_counts_or_neither_on_whole_and_streamed_replies() {
        for (read, written, expected) in [
            (None, None, Some(10)),
            (Some(100), None, None),
            (None, Some(100), None),
            (Some(0), None, None),
            (None, Some(0), None),
            (Some(0), Some(0), Some(10)),
            (Some(100), Some(0), Some(110)),
        ] {
            let mut usage = serde_json::json!({"input_tokens":10,"output_tokens":5});
            if let Some(n) = read {
                usage["cache_read_input_tokens"] = n.into();
            }
            if let Some(n) = written {
                usage["cache_creation_input_tokens"] = n.into();
            }
            let whole = serde_json::from_value::<ApiUsage>(usage.clone())
                .unwrap()
                .token_usage();
            assert_eq!(whole.input_tokens, expected);
            assert_eq!(whole.output_tokens, Some(5));
            assert_eq!(whole.cache_read_input_tokens, read);
            assert_eq!(whole.cache_write_input_tokens, written);
            let start = serde_json::json!({"message":{"usage":usage}}).to_string();
            let chunks = fixture_chunks(vec![
                event("message_start", &start),
                event("message_stop", "{}"),
            ])
            .await;
            let mut call = crate::CallUsage::default();
            for chunk in chunks {
                match chunk {
                    StreamChunk::Usage(delta) => call.add_increment(&delta),
                    StreamChunk::ProviderResponseWitness(witness) => {
                        call.report_totals(&witness.usage.unwrap())
                    }
                    _ => {}
                }
            }
            assert_eq!(call.totals(), Some(whole));
        }
    }

    /// A stream's usage says how much of its prompt the cache served and
    /// how much it wrote, and of the writes how many were kept for an hour,
    /// with every part of the prompt counted as read.
    #[tokio::test]
    async fn a_streams_usage_says_what_the_cache_served_and_wrote() {
        let chunks = fixture_chunks(vec![
            event(
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":0,"cache_creation_input_tokens":40,"cache_read_input_tokens":1000,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":40}}}}"#,
            ),
            event(
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            event(
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
            ),
            event("content_block_stop", r#"{"type":"content_block_stop","index":0}"#),
            event(
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}"#,
            ),
            event("message_stop", r#"{"type":"message_stop"}"#),
        ])
        .await;
        let mut total = TokenUsage::default();
        for chunk in &chunks {
            if let StreamChunk::Usage(usage) = chunk {
                total.add(usage);
            }
        }
        assert_eq!(
            total,
            TokenUsage::new(1045, 3)
                .with_cache(Some(1000), Some(40), Some(40))
                .with_write_lifetime(Some(3600))
                .with_lifetime_renewed_by_reads(Some(true))
        );
        let witness = chunks
            .iter()
            .find_map(|chunk| match chunk {
                StreamChunk::ProviderResponseWitness(witness) => witness.usage.clone(),
                _ => None,
            })
            .expect("the witness keeps the usage");
        assert_eq!(witness, total);
    }
}
