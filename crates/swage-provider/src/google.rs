//! Google Gemini LLM provider.
//!
//! Translates Swage types to Google's `generateContent` format and handles
//! Google-specific conventions: `system_instruction` field, `parts` structure,
//! and API key authentication via a request header.

use std::collections::HashMap;
use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use reqwest::header::HeaderValue;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, ContentPart, EffortCapability,
    EffortControl, FinishReason, NativeReasoning, NativeReasoningFormat,
    ProviderAttemptDestination, ProviderError, ProviderResponseWitness, Role, StreamChunk,
    TokenUsage, ToolCall, ToolCompletionRequest, ToolCompletionResponse, ToolReplayPart,
};

use crate::http::{
    build_provider_client, provider_read_bound, request_destination, sse_stream_from_bytes,
};
use crate::provider::{
    CallObservation, CallReport, LlmProvider, ProviderConfig, ReasoningOrigin,
    spawn_stream_forwarder, stream_ended_early,
};
use swage_config::effort_control::google_effort_capability;

/// Where the Google File API serves an uploaded resource: the only address
/// Gemini reads as an image's `fileData.fileUri`.
pub const FILE_SERVICE_PREFIX: &str = "https://generativelanguage.googleapis.com/";

/// The name this adapter's reasoning is kept under when its configuration
/// names no provider.
const ADAPTER: &str = "google";

/// The thought signatures kept for one model message: by the Swage call id
/// of the function call each came on, and, in the order the model returned
/// them, the text parts that carried one.
#[derive(Default)]
struct ThoughtSignatures {
    by_call: HashMap<String, String>,
    on_text: Vec<SignedText>,
}

/// A text part the model returned with a thought signature: its text, and
/// how far its start lay from the end of that response's text.
struct SignedText {
    signature: String,
    text: String,
    from_end: usize,
}

impl ThoughtSignatures {
    fn from_kept<'a>(kept: impl Iterator<Item = &'a NativeReasoning>) -> Self {
        let mut signatures = Self::default();
        for kept in kept {
            let item = &kept.item;
            let Some(signature) = item.get("thoughtSignature").and_then(Value::as_str) else {
                continue;
            };
            if let Some(call_id) = item.get("call_id").and_then(Value::as_str) {
                signatures
                    .by_call
                    .insert(call_id.to_owned(), signature.to_owned());
            } else if let (Some(text), Some(from_end)) = (
                item.get("text").and_then(Value::as_str),
                item.get("text_from_end")
                    .and_then(Value::as_u64)
                    .and_then(|from_end| usize::try_from(from_end).ok()),
            ) {
                signatures.on_text.push(SignedText {
                    signature: signature.to_owned(),
                    text: text.to_owned(),
                    from_end,
                });
            }
        }
        signatures
    }

    /// `text` as the parts the model returned it in: each signed part with
    /// its own text and signature, and the text between them unsigned.
    /// Where the signed parts can no longer be found in `text`, it goes back
    /// whole, carrying the last signature.
    fn text_parts(&self, text: &str) -> Vec<GeminiPart> {
        let Some(last) = self.on_text.last() else {
            return (!text.is_empty())
                .then(|| text_part(text, None))
                .into_iter()
                .collect();
        };
        let Some(end) = self.response_end(text) else {
            return vec![text_part(text, Some(&last.signature))];
        };
        let mut parts = Vec::new();
        let mut cursor = 0;
        for signed in &self.on_text {
            let start = end - signed.from_end;
            if start > cursor {
                parts.push(text_part(&text[cursor..start], None));
            }
            cursor = start + signed.text.len();
            parts.push(text_part(&text[start..cursor], Some(&signed.signature)));
        }
        if cursor < text.len() {
            parts.push(text_part(&text[cursor..], None));
        }
        parts
    }

    /// Where in `text` the response that returned the signed parts ends,
    /// such that each signed part's text stands at its place, in order.
    /// The response is looked for at the end of `text` first, as a reply
    /// ends with its last round's text, and otherwise from the latest place
    /// its first signed text appears.
    fn response_end(&self, text: &str) -> Option<usize> {
        let fits = |end: usize| {
            end <= text.len()
                && self
                    .on_text
                    .iter()
                    .try_fold(0, |cursor, signed| {
                        let start = end.checked_sub(signed.from_end)?;
                        let stop = start + signed.text.len();
                        (start >= cursor && text.get(start..stop) == Some(signed.text.as_str()))
                            .then_some(stop)
                    })
                    .is_some()
        };
        let anchor = self.on_text.iter().find(|signed| !signed.text.is_empty());
        std::iter::once(text.len())
            .chain(anchor.into_iter().flat_map(|signed| {
                text.rmatch_indices(signed.text.as_str())
                    .map(move |(start, _)| start + signed.from_end)
            }))
            .find(|&end| fits(end))
    }
}

fn text_part(text: &str, signature: Option<&str>) -> GeminiPart {
    GeminiPart {
        text: Some(text.to_owned()),
        inline_data: None,
        file_data: None,
        function_call: None,
        function_response: None,
        thought_signature: signature.map(str::to_owned),
        thought: None,
    }
}

// ---------------------------------------------------------------------------
// Google Gemini wire types
// ---------------------------------------------------------------------------

/// Request body for POST /v1beta/models/{model}:generateContent.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GenerateContentRequest {
    contents: Vec<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GenerationConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<GeminiTool>,
}

/// Gemini 2.5 Flash models accept a numeric thinking-token budget. A zero
/// budget is their documented true disable; other resolved budgets pass through.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GeminiThinkingConfig {
    thinking_budget: u32,
}

/// The request builder expresses an already-resolved control only.
fn google_thinking_config(control: EffortControl) -> Option<GeminiThinkingConfig> {
    match control {
        // A caller supplying an unresolved zero must not disable thinking.
        EffortControl::Budget { tokens: 0 } => None,
        EffortControl::Budget { tokens } => Some(GeminiThinkingConfig {
            thinking_budget: tokens,
        }),
        EffortControl::Disabled => Some(GeminiThinkingConfig { thinking_budget: 0 }),
        // A switch-only control is never served to this adapter
        // (`Protocol::carries_effort`).
        EffortControl::Level { .. } | EffortControl::Enabled | EffortControl::Omitted => None,
    }
}

/// A content block in the Gemini format.
#[derive(Serialize, Deserialize, Debug, Clone)]
struct GeminiContent {
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    parts: Vec<GeminiPart>,
}

/// A single part within a Gemini content block.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct GeminiPart {
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inline_data: Option<GeminiBlob>,
    #[serde(skip_serializing_if = "Option::is_none")]
    file_data: Option<GeminiFileData>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_call: Option<GeminiFunctionCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    function_response: Option<GeminiFunctionResponse>,
    /// The signature of the model's thinking, on the part it led to; sent
    /// back on the same part so the model can resume from it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thought_signature: Option<String>,
    /// Marks a part as the model's thinking; reasoning a step supplied goes
    /// as such a part, opening the model's turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    thought: Option<bool>,
}

/// Raw media bytes carried in a Gemini `inlineData` part.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct GeminiBlob {
    mime_type: String,
    data: String,
}

/// URI-based media carried in a Gemini `fileData` part.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct GeminiFileData {
    file_uri: String,
}

/// A function call issued by the model.
#[derive(Serialize, Deserialize, Debug, Clone)]
struct GeminiFunctionCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    #[serde(default)]
    args: serde_json::Value,
}

// Calls without a Gemini ID still need unique Swage IDs for tool replay.
const LOCAL_CALL_ID_PREFIX: &str = "swage-gemini-";

impl GeminiFunctionCall {
    fn to_tool_call(&self) -> ToolCall {
        ToolCall {
            call_id: self
                .id
                .clone()
                .unwrap_or_else(|| format!("{LOCAL_CALL_ID_PREFIX}{}", uuid::Uuid::new_v4())),
            name: self.name.clone(),
            arguments: self.args.clone(),
        }
    }
}

fn replay_call_id(id: &str) -> Option<String> {
    (!id.starts_with(LOCAL_CALL_ID_PREFIX)).then(|| id.to_owned())
}

/// A function response provided by the caller.
#[derive(Serialize, Deserialize, Debug, Clone)]
struct GeminiFunctionResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    name: String,
    response: serde_json::Value,
    /// Images the function's result carries, as the multimodal function
    /// responses of the Gemini API take them: inline data beside `response`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    parts: Vec<GeminiFunctionResponsePart>,
}

/// One image within a function response.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct GeminiFunctionResponsePart {
    inline_data: GeminiBlob,
}

/// Generation configuration (temperature, max tokens, stop sequences).
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stop_sequences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking_config: Option<GeminiThinkingConfig>,
}

/// Tool definition for function calling.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GeminiTool {
    function_declarations: Vec<GeminiFunctionDeclaration>,
}

/// A function declaration within a tool.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GeminiFunctionDeclaration {
    name: String,
    description: String,
    parameters_json_schema: serde_json::Value,
}

// ---------------------------------------------------------------------------
// Response types
// ---------------------------------------------------------------------------

/// Response from generateContent.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct GenerateContentResponse {
    error: Option<serde_json::Value>,
    model_version: Option<String>,
    #[serde(default)]
    candidates: Vec<Candidate>,
    #[serde(default)]
    usage_metadata: Option<UsageMetadata>,
    /// Present when Google blocked the prompt itself, in which case there
    /// are no candidates.
    #[serde(default)]
    prompt_feedback: Option<PromptFeedback>,
}

/// Google's account of a prompt it would not answer.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct PromptFeedback {
    #[serde(default)]
    block_reason: Option<String>,
    #[serde(default)]
    block_reason_message: Option<String>,
}

impl GenerateContentResponse {
    /// Why the prompt was blocked, in Google's words, when it was.
    fn prompt_block(&self) -> Option<String> {
        let feedback = self.prompt_feedback.as_ref()?;
        let reason = feedback.block_reason.as_deref()?;
        Some(match feedback.block_reason_message.as_deref() {
            Some(message) if !message.trim().is_empty() => {
                format!("prompt blocked ({reason}): {message}")
            }
            _ => format!("prompt blocked ({reason})"),
        })
    }

    fn finish_reason(&self) -> Option<Result<FinishReason, ProviderError>> {
        if self
            .prompt_feedback
            .as_ref()
            .is_some_and(|feedback| feedback.block_reason.is_some())
        {
            return Some(Ok(FinishReason::ContentFilter));
        }
        let candidate = self.candidates.first()?;
        if candidate.safety_ratings.iter().any(|rating| rating.blocked) {
            return Some(Ok(FinishReason::ContentFilter));
        }
        candidate
            .finish_reason
            .as_deref()
            .map(|reason| GoogleProvider::parse_finish_reason(Some(reason)))
    }

    /// The provider's own words on why the reply stopped: the prompt's
    /// block, or the first candidate's finish message and blocking
    /// categories.
    fn stop_reason(&self) -> Option<String> {
        self.prompt_block()
            .or_else(|| self.candidates.first().and_then(Candidate::stop_reason))
    }
}

/// A single candidate response.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Candidate {
    content: Option<GeminiContent>,
    #[serde(default)]
    finish_reason: Option<String>,
    /// The provider's explanation of why generation stopped, when it gives one.
    #[serde(default)]
    finish_message: Option<String>,
    #[serde(default)]
    safety_ratings: Vec<SafetyRating>,
}

/// A safety rating on a candidate; `blocked` marks the categories that
/// stopped it.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct SafetyRating {
    category: String,
    #[serde(default)]
    blocked: bool,
}

impl Candidate {
    /// The provider's own words on why this candidate stopped: its finish
    /// message, then the safety categories that blocked it.
    fn stop_reason(&self) -> Option<String> {
        let blocked = self
            .safety_ratings
            .iter()
            .filter(|rating| rating.blocked)
            .map(|rating| rating.category.as_str())
            .collect::<Vec<_>>();
        let blocked = (!blocked.is_empty()).then(|| format!("blocked: {}", blocked.join(", ")));
        let parts = self
            .finish_message
            .as_deref()
            .filter(|message| !message.trim().is_empty())
            .map(str::to_owned)
            .into_iter()
            .chain(blocked)
            .collect::<Vec<_>>();
        (!parts.is_empty()).then(|| parts.join(" "))
    }
}

/// Token usage metadata.
#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct UsageMetadata {
    #[serde(default)]
    prompt_token_count: Option<u32>,
    #[serde(default)]
    candidates_token_count: Option<u32>,
    /// Gemini bills thoughts as output but counts them separately.
    thoughts_token_count: Option<u32>,
    /// The part of the prompt the model's cache served, implicitly or from
    /// a cached content; Gemini reports no writes.
    #[serde(default)]
    cached_content_token_count: Option<u32>,
}

impl From<&UsageMetadata> for TokenUsage {
    fn from(usage: &UsageMetadata) -> Self {
        let output = usage
            .candidates_token_count
            .and_then(|candidates| candidates.checked_add(usage.thoughts_token_count.unwrap_or(0)));
        Self::reported(usage.prompt_token_count, output).with_cache(
            usage.cached_content_token_count,
            None,
            None,
        )
    }
}

// ---------------------------------------------------------------------------
// GoogleProvider
// ---------------------------------------------------------------------------

/// LLM provider for the Google Gemini API.
///
/// Key differences from OpenAI:
/// - API key uses the `x-goog-api-key` header
/// - System messages go in a dedicated `system_instruction` field
/// - Streaming uses a separate endpoint (`streamGenerateContent`)
/// - The response format uses `candidates[].content.parts[]` instead of `choices[].message`
pub struct GoogleProvider {
    config: ProviderConfig,
}

/// The path under the base URL that a `generateContent` request for `model`
/// goes to, streamed or whole.
fn generate_content_path(model: &str, stream: bool) -> String {
    if stream {
        format!("/v1beta/models/{model}:streamGenerateContent?alt=sse")
    } else {
        format!("/v1beta/models/{model}:generateContent")
    }
}

impl GoogleProvider {
    fn request_document(body: &GenerateContentRequest, stream: bool) -> serde_json::Value {
        serde_json::json!({
            "provider": "google",
            "protocol": "generate_content",
            "stream": stream,
            "body": body,
        })
    }

    async fn complete_once(
        &self,
        model: &str,
        body: &GenerateContentRequest,
        report: &CallReport<'_>,
    ) -> Result<GenerateContentResponse, ProviderError> {
        let request = self.http_request(model, false, body)?;
        let response = crate::call_wrapper::send_observed(
            swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
            self.config.call_wrapper(),
            self.config.provider_id_or(ADAPTER),
            &self.config.base_url,
            request,
            |rewritten: Option<bytes::Bytes>| {
                report(CallObservation::RequestSent {
                    model: model.to_owned(),
                    request: crate::call_wrapper::as_sent(
                        Self::request_document(body, false),
                        rewritten.as_ref(),
                    ),
                });
            },
        )
        .await
        .map_err(|error| self.redacted(error.into()))?;

        let status = response.status().as_u16();
        if !response.status().is_success() {
            let body_text = crate::http::failure_text(response, &self.config.base_url).await?;
            return Err(crate::http::map_keyed_http_error(
                self.config.provider_id_or(ADAPTER),
                status,
                body_text,
                None,
                self.config.api_key.as_deref(),
            ));
        }

        let gemini_response: GenerateContentResponse = crate::http::completion_json(
            response,
            &self.config.base_url,
            self.config.provider_id_or(ADAPTER),
        )
        .await?;

        if let Some(model) = &gemini_response.model_version {
            report(CallObservation::ResponseModel(model.clone()));
        }
        if let Some(usage) = &gemini_response.usage_metadata {
            report(CallObservation::Usage(usage.into()));
        }
        Ok(gemini_response)
    }

    /// Create a provider from a resolved configuration.
    pub fn from_config(config: ProviderConfig) -> Self {
        Self { config }
    }

    fn http_request(
        &self,
        model: &str,
        stream: bool,
        body: &GenerateContentRequest,
    ) -> Result<reqwest::RequestBuilder, ProviderError> {
        let url = format!(
            "{}{}",
            self.config.base_url,
            generate_content_path(model, stream)
        );
        let api_key = self.config.api_key.as_deref();
        let client = build_provider_client(
            self.config.provider_id_or(ADAPTER),
            &url,
            self.config.call_wrapper(),
            |builder| provider_read_bound(builder, stream),
            || crate::http::key_redirects(api_key.is_some()),
        )?;
        let mut request = client.post(url).json(body);
        if let Some(key) = self.config.api_key.as_deref() {
            let mut value =
                HeaderValue::from_str(key).map_err(|_| ProviderError::InvalidConfig {
                    message: "Google API key is invalid as a request header".into(),
                })?;
            value.set_sensitive(true);
            request = request.header("x-goog-api-key", value);
        }
        Ok(request)
    }

    /// `error` with the API key taken out of whatever text it carries. A
    /// stopped call's reason is the wrapper's own and carries no key.
    fn redacted(&self, error: ProviderError) -> ProviderError {
        Self::redact_error(error, self.config.api_key.as_deref())
    }

    fn redact_error(error: ProviderError, api_key: Option<&str>) -> ProviderError {
        match error {
            ProviderError::StreamError(message) => {
                ProviderError::StreamError(Self::redact_api_key(&message, api_key))
            }
            other => other,
        }
    }

    fn redact_api_key(text: &str, api_key: Option<&str>) -> String {
        crate::provider::without_key(text, api_key)
    }

    /// Extract system messages from the conversation and return them as
    /// a single `system_instruction`, plus the remaining non-system messages.
    fn extract_system(messages: &[ChatMessage]) -> (Option<GeminiContent>, Vec<&ChatMessage>) {
        let mut system_texts = Vec::new();
        let mut remaining = Vec::new();

        for msg in messages {
            if msg.role() == Role::System {
                let text: String = msg
                    .content()
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.is_empty() {
                    system_texts.push(text);
                }
            } else {
                remaining.push(msg);
            }
        }

        let system_instruction = if system_texts.is_empty() {
            None
        } else {
            Some(GeminiContent {
                role: None,
                parts: vec![GeminiPart {
                    text: Some(system_texts.join("\n\n")),
                    inline_data: None,
                    file_data: None,
                    function_call: None,
                    function_response: None,
                    thought_signature: None,
                    thought: None,
                }],
            })
        };

        (system_instruction, remaining)
    }

    /// `messages` as the request to `model` sends them, carrying the thought
    /// signatures this provider's `model` returned, unless the model is set
    /// to have none sent back. Reasoning a step supplied opens its message
    /// as a thought part.
    fn wire_contents(&self, messages: &[&ChatMessage], model: &str) -> Vec<GeminiContent> {
        Self::convert_messages(messages, &|kept| {
            self.config.sends_back(
                kept,
                NativeReasoningFormat::GoogleGenerateContent,
                ADAPTER,
                model,
            )
        })
    }

    /// Convert non-system ChatMessages to Gemini contents array, each
    /// message's parts carrying the kept thought signatures `sends_back`
    /// accepts: on the function call each came on, and the one that came on
    /// the reply's text on its last part.
    fn convert_messages(
        messages: &[&ChatMessage],
        sends_back: &dyn Fn(&NativeReasoning) -> bool,
    ) -> Vec<GeminiContent> {
        let mut call_names = HashMap::new();
        let contents = messages
            .iter()
            .map(|msg| {
                let signatures = ThoughtSignatures::from_kept(
                    msg.reasoning().iter().filter(|kept| sends_back(kept)),
                );
                let role = match msg.role() {
                    Role::User | Role::Tool => "user",
                    Role::Assistant => "model",
                    Role::System => "user", // Should not happen — system is extracted
                };

                let mut parts: Vec<GeminiPart> = msg
                    .supplied_reasoning()
                    .map(|text| GeminiPart {
                        thought: Some(true),
                        ..text_part(text, None)
                    })
                    .into_iter()
                    .collect();

                if let Some(replay) = msg.tool_replay() {
                    parts.extend(Self::convert_tool_replay_parts(
                        replay,
                        &mut call_names,
                        &signatures,
                    ));
                } else {
                    // The signed text parts are found in the message's last
                    // text, which is the reply's own.
                    let last_text = msg
                        .content()
                        .iter()
                        .rposition(|part| matches!(part, ContentPart::Text { .. }));
                    if last_text.is_none() {
                        parts.extend(signatures.text_parts(""));
                    }
                    // `data:` URLs supply the base64 bytes Gemini needs for
                    // `inlineData`; URI references use its `fileData` form.
                    for (index, part) in msg.content().iter().enumerate() {
                        match part {
                            ContentPart::Text { text } if Some(index) == last_text => {
                                parts.extend(signatures.text_parts(text));
                            }
                            ContentPart::Text { text } if !text.is_empty() => {
                                parts.push(text_part(text, None));
                            }
                            ContentPart::ImageUrl { url } => {
                                parts.extend(Self::image_part(url));
                            }
                            ContentPart::Text { .. } => {}
                        }
                    }
                }

                GeminiContent {
                    role: Some(role.to_string()),
                    parts,
                }
            })
            .collect::<Vec<_>>();
        Self::one_content_per_turn(contents)
    }

    /// `contents` as Gemini takes them: no part that carries nothing, and
    /// no content left with no parts, which it refuses and which a message
    /// holding only another provider's reasoning leaves once that is taken
    /// out; and one content for each run of contents of one role, which
    /// interrupted tool rounds, notices and deliveries put side by side. A
    /// joined user content opens with its function responses and a joined
    /// model content with its thoughts.
    fn one_content_per_turn(contents: Vec<GeminiContent>) -> Vec<GeminiContent> {
        let carries_something = |part: &GeminiPart| {
            part.text.as_deref().is_some_and(|text| !text.is_empty())
                || part.inline_data.is_some()
                || part.file_data.is_some()
                || part.function_call.is_some()
                || part.function_response.is_some()
                || part.thought_signature.is_some()
        };
        let mut joined: Vec<GeminiContent> = Vec::with_capacity(contents.len());
        for content in contents {
            let parts: Vec<GeminiPart> = content
                .parts
                .into_iter()
                .filter(carries_something)
                .collect();
            if parts.is_empty() {
                continue;
            }
            match joined.last_mut() {
                Some(previous) if previous.role == content.role => {
                    previous.parts.extend(parts);
                    let (leading, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut previous.parts)
                        .into_iter()
                        .partition(|part| {
                            part.function_response.is_some() || part.thought == Some(true)
                        });
                    previous.parts = leading.into_iter().chain(rest).collect();
                }
                _ => joined.push(GeminiContent {
                    role: content.role,
                    parts,
                }),
            }
        }
        joined
    }

    fn convert_tool_replay_parts<'a>(
        replay: &'a [ToolReplayPart],
        call_names: &mut HashMap<&'a str, &'a str>,
        signatures: &ThoughtSignatures,
    ) -> Vec<GeminiPart> {
        let has_text = replay
            .iter()
            .any(|part| matches!(part, ToolReplayPart::Text { .. }));
        let unplaced = if has_text {
            Vec::new()
        } else {
            signatures.text_parts("")
        };
        unplaced
            .into_iter()
            .chain(replay.iter().flat_map(|part| match part {
                ToolReplayPart::Text { text } => signatures.text_parts(text),
                ToolReplayPart::ToolCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    call_names.insert(call_id, name);
                    vec![GeminiPart {
                        text: None,
                        inline_data: None,
                        file_data: None,
                        function_call: Some(GeminiFunctionCall {
                            id: replay_call_id(call_id),
                            name: name.clone(),
                            args: arguments.clone(),
                        }),
                        function_response: None,
                        thought_signature: signatures.by_call.get(call_id).cloned(),
                        thought: None,
                    }]
                }
                ToolReplayPart::ToolResult {
                    call_id,
                    content,
                    images,
                    ..
                } => vec![GeminiPart {
                    text: None,
                    inline_data: None,
                    file_data: None,
                    function_call: None,
                    function_response: Some(GeminiFunctionResponse {
                        id: replay_call_id(call_id),
                        name: call_names
                            .get(call_id.as_str())
                            .copied()
                            .unwrap_or(call_id)
                            .to_owned(),
                        response: serde_json::json!({ "result": content }),
                        parts: images
                            .iter()
                            .filter_map(|image| {
                                Some(GeminiFunctionResponsePart {
                                    inline_data: GeminiBlob {
                                        mime_type: image.media_type.clone(),
                                        data: image.data.clone()?,
                                    },
                                })
                            })
                            .collect(),
                    }),
                    thought_signature: None,
                    thought: None,
                }],
            }))
            .collect()
    }

    /// An image reference in Gemini's own terms: a base64 `data:` URL is
    /// carried inline as bytes, and a Google File API address becomes a
    /// `fileData.fileUri`. Gemini fetches nothing, so the intake gate admits
    /// only references of those two forms to a turn on it; any other, which
    /// a turn on another provider admitted earlier in the conversation, is
    /// sent as a note that it was attached, since Gemini refuses a request
    /// whose `fileUri` is not its own. An inline reference without a media
    /// type or bytes is not sent at all.
    fn image_part(url: &str) -> Option<GeminiPart> {
        if !url.starts_with("data:") && !url.starts_with(FILE_SERVICE_PREFIX) {
            return Some(text_part(
                swage_core::model_images::IMAGE_ADDRESS_NOT_SENT,
                None,
            ));
        }
        let (inline_data, file_data) = if let Some(data_url) = url.strip_prefix("data:") {
            let (metadata, data) = data_url.split_once(',')?;
            let mime_type = metadata.strip_suffix(";base64")?;
            if mime_type.is_empty() || data.is_empty() {
                return None;
            }
            (
                Some(GeminiBlob {
                    mime_type: mime_type.to_string(),
                    data: data.to_string(),
                }),
                None,
            )
        } else {
            (
                None,
                Some(GeminiFileData {
                    file_uri: url.to_string(),
                }),
            )
        };
        Some(GeminiPart {
            text: None,
            inline_data,
            file_data,
            function_call: None,
            function_response: None,
            thought_signature: None,
            thought: None,
        })
    }

    /// Build the request body for a text-only completion.
    fn build_request(&self, request: &CompletionRequest) -> GenerateContentRequest {
        let messages = self.config.messages_for_model(&request.messages);
        let (system_instruction, remaining) = Self::extract_system(&messages);
        let contents = self.wire_contents(
            &remaining,
            request.model.as_deref().unwrap_or(&self.config.model),
        );

        let thinking_config = request
            .effort
            .as_ref()
            .and_then(|effort| google_thinking_config(effort.control));
        let generation_config = if request.max_tokens.is_some()
            || request.temperature.is_some()
            || request.stop_sequences.is_some()
            || thinking_config.is_some()
        {
            Some(GenerationConfig {
                max_output_tokens: request.max_tokens,
                temperature: request.temperature,
                stop_sequences: request.stop_sequences.clone(),
                thinking_config,
            })
        } else {
            None
        };

        let declarations: Vec<GeminiFunctionDeclaration> = request
            .tool_definitions
            .iter()
            .filter_map(|def| {
                let name = def.get("name")?.as_str()?.to_string();
                let description = def
                    .get("description")
                    .and_then(|value| value.as_str())
                    .unwrap_or("")
                    .to_string();
                let parameters = def
                    .get("parameters")
                    .or_else(|| def.get("input_schema"))
                    .map(crate::tool_schema::provider_tool_schema)
                    .unwrap_or_else(|| serde_json::json!({"type": "object"}));
                Some(GeminiFunctionDeclaration {
                    name,
                    description,
                    parameters_json_schema: parameters,
                })
            })
            .collect();

        let tools = if declarations.is_empty() {
            Vec::new()
        } else {
            vec![GeminiTool {
                function_declarations: declarations,
            }]
        };

        GenerateContentRequest {
            contents,
            system_instruction,
            generation_config,
            tools,
        }
    }

    /// Build the request body for a tool-calling completion.
    fn build_tool_request(&self, request: &ToolCompletionRequest) -> GenerateContentRequest {
        let messages = self.config.messages_for_model(&request.messages);
        let (system_instruction, remaining) = Self::extract_system(&messages);
        let contents = self.wire_contents(
            &remaining,
            request.model.as_deref().unwrap_or(&self.config.model),
        );

        let generation_config = if request.max_tokens.is_some()
            || request.temperature.is_some()
            || request.stop_sequences.is_some()
        {
            Some(GenerationConfig {
                max_output_tokens: request.max_tokens,
                temperature: request.temperature,
                stop_sequences: request.stop_sequences.clone(),
                thinking_config: None,
            })
        } else {
            None
        };

        // Convert tool definitions to Gemini function declarations.
        let declarations: Vec<GeminiFunctionDeclaration> = request
            .tool_definitions
            .iter()
            .filter_map(|def| {
                let name = def.get("name")?.as_str()?.to_string();
                let description = def.get("description")?.as_str()?.to_string();
                let parameters = def
                    .get("parameters")
                    .or_else(|| def.get("input_schema"))
                    .map(crate::tool_schema::provider_tool_schema)
                    .unwrap_or_else(|| serde_json::json!({"type": "object"}));
                Some(GeminiFunctionDeclaration {
                    name,
                    description,
                    parameters_json_schema: parameters,
                })
            })
            .collect();

        let tools = if declarations.is_empty() {
            Vec::new()
        } else {
            vec![GeminiTool {
                function_declarations: declarations,
            }]
        };

        GenerateContentRequest {
            contents,
            system_instruction,
            generation_config,
            tools,
        }
    }

    /// Parse the Gemini finish reason string.
    fn parse_finish_reason(reason: Option<&str>) -> Result<FinishReason, ProviderError> {
        match reason {
            Some("STOP") => Ok(FinishReason::Stop),
            Some("MAX_TOKENS" | "CONTINUATION") => Ok(FinishReason::Length),
            Some("PUP_LIMITED_DISABLED") => Ok(FinishReason::Refusal),
            Some(
                "SAFETY"
                | "ESCALATION"
                | "LANGUAGE"
                | "RECITATION"
                | "BLOCKLIST"
                | "PROHIBITED_CONTENT"
                | "SPII"
                | "IMAGE_SAFETY"
                | "IMAGE_PROHIBITED_CONTENT"
                | "IMAGE_RECITATION",
            ) => Ok(FinishReason::ContentFilter),
            Some(
                failure @ ("MALFORMED_FUNCTION_CALL"
                | "MALFORMED_RESPONSE"
                | "TOO_MANY_TOOL_CALLS"
                | "UNEXPECTED_TOOL_CALL"
                | "MISSING_THOUGHT_SIGNATURE"
                | "IMAGE_OTHER"
                | "NO_IMAGE"),
            ) => Err(ProviderError::InvalidResponse(format!(
                "Gemini could not complete the reply ({failure})"
            ))),
            _ => Ok(FinishReason::Unknown),
        }
    }

    /// Parse a Gemini response into a CompletionResponse.
    fn parse_response(
        response: &GenerateContentResponse,
    ) -> Result<(String, Vec<ToolCall>, FinishReason), ProviderError> {
        if response
            .error
            .as_ref()
            .is_some_and(crate::context_length::refused)
        {
            return Err(ProviderError::InvalidResponse(
                crate::context_length::FULL_CONTEXT.into(),
            ));
        }
        // A prompt Google blocked has no candidates: it is filtered, not
        // malformed.
        if response.candidates.is_empty() && response.prompt_block().is_some() {
            return Ok((String::new(), Vec::new(), FinishReason::ContentFilter));
        }
        let candidate = response.candidates.first().ok_or_else(|| {
            ProviderError::InvalidResponse("no candidates in response".to_string())
        })?;

        let mut text_parts = Vec::new();
        let mut tool_calls = Vec::new();

        if let Some(ref content) = candidate.content {
            for part in &content.parts {
                if let Some(ref text) = part.text {
                    text_parts.push(text.as_str());
                }
                if let Some(ref fc) = part.function_call {
                    tool_calls.push(fc.to_tool_call());
                }
            }
        }

        let finish_reason = response
            .finish_reason()
            .transpose()?
            .unwrap_or(FinishReason::Unknown);
        if finish_reason == FinishReason::Refusal {
            tool_calls.clear();
        }

        // Gemini uses STOP for a successful reply that includes tool calls.
        let finish_reason = if !tool_calls.is_empty() && finish_reason == FinishReason::Stop {
            FinishReason::ToolUse
        } else {
            finish_reason
        };

        Ok((text_parts.join(""), tool_calls, finish_reason))
    }
}

#[derive(Default)]
struct GeminiStream {
    /// Where the stream's thought signatures come from; none keeps none.
    origin: Option<ReasoningOrigin>,
    /// The bytes of text the stream has returned so far.
    text_len: usize,
    /// The text parts that carried a signature, each with its signature,
    /// its text and where it started; kept once the response's text is
    /// whole, so each can be placed from the response's end.
    signed_text: Vec<(String, String, usize)>,
    call_ids: swage_core::tool::CallIds,
    finish_reason: Option<Result<FinishReason, ProviderError>>,
    stop_reason: Option<String>,
    model_version: Option<String>,
    usage: Option<UsageMetadata>,
}

impl GeminiStream {
    // Counts are cumulative and may arrive on different frames. Reconcile
    // each component before adding candidates and thoughts together.
    fn report_usage(&mut self, report: UsageMetadata) {
        let Some(total) = self.usage.as_mut() else {
            self.usage = Some(report);
            return;
        };
        total.prompt_token_count = total.prompt_token_count.max(report.prompt_token_count);
        total.candidates_token_count = total
            .candidates_token_count
            .max(report.candidates_token_count);
        total.thoughts_token_count = total.thoughts_token_count.max(report.thoughts_token_count);
        total.cached_content_token_count = total
            .cached_content_token_count
            .max(report.cached_content_token_count);
    }

    fn totals(&self) -> Option<TokenUsage> {
        self.usage.as_ref().map(TokenUsage::from)
    }

    /// After the finish only the accounting fields can still change.
    fn read_trailing_usage(&mut self, data: &str) {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct TrailingUsage {
            model_version: Option<String>,
            usage_metadata: Option<UsageMetadata>,
        }
        if let Ok(frame) = serde_json::from_str::<TrailingUsage>(data) {
            if let Some(model) = frame.model_version.filter(|name| !name.trim().is_empty()) {
                self.model_version = Some(model);
            }
            if let Some(usage) = frame.usage_metadata {
                self.report_usage(usage);
            }
        }
    }

    /// Whether the finish reason says that no more of the reply's calls may
    /// start.
    fn cut_off(&self) -> bool {
        self.finish_reason.as_ref().is_some_and(|finish| {
            finish
                .as_ref()
                .map_or(true, FinishReason::cuts_off_tool_calls)
        })
    }

    fn parse_event(&mut self, data: &str) -> Result<Vec<StreamChunk>, ProviderError> {
        let response: GenerateContentResponse = serde_json::from_str(data).map_err(|error| {
            ProviderError::InvalidResponse(format!("failed to parse Gemini SSE payload: {error}"))
        })?;

        if let Some(error) = &response.error {
            let provider = self
                .origin
                .as_ref()
                .map_or(ADAPTER, ReasoningOrigin::provider_id);
            return Ok(vec![crate::http::stream_failure(provider, error, || {
                error["message"]
                    .as_str()
                    .unwrap_or("Gemini stream error")
                    .to_owned()
            })]);
        }
        self.finish_reason = response.finish_reason();
        if let Some(reason) = response.stop_reason() {
            self.stop_reason = Some(reason);
        }
        if let Some(model) = response
            .model_version
            .filter(|model| !model.trim().is_empty())
        {
            self.model_version = Some(model);
        }
        if let Some(usage) = response.usage_metadata {
            self.report_usage(usage);
        }

        let mut chunks = Vec::new();
        // A candidate can carry both calls and the reason they cannot start.
        let cut_off = self.cut_off();
        if let Some(candidate) = response.candidates.into_iter().next()
            && let Some(content) = candidate.content
        {
            for part in content.parts {
                let text = part.text.unwrap_or_default();
                if part.thought == Some(true) && !text.is_empty() {
                    chunks.push(StreamChunk::Reasoning {
                        content: text,
                        details: None,
                    });
                    continue;
                }
                let start = self.text_len;
                self.text_len += text.len();
                if part.function_call.is_none()
                    && let Some(signature) = &part.thought_signature
                    && self.origin.is_some()
                {
                    self.signed_text
                        .push((signature.clone(), text.clone(), start));
                }
                if !text.is_empty() {
                    chunks.push(StreamChunk::Delta { content: text });
                }
                let mut call_id = None;
                if !cut_off && let Some(function) = part.function_call {
                    let mut call = function.to_tool_call();
                    // The signature below must follow the same call on replay.
                    self.call_ids.claim(&mut call.call_id);
                    call_id = Some(call.call_id.clone());
                    chunks.push(StreamChunk::ToolUse {
                        call_id: call.call_id,
                        name: call.name,
                        arguments: call.arguments,
                    });
                }
                if let Some(call_id) = call_id
                    && let Some(signature) = part.thought_signature
                    && let Some(origin) = &self.origin
                {
                    chunks.push(StreamChunk::NativeReasoning(origin.keep(
                        NativeReasoningFormat::GoogleGenerateContent,
                        serde_json::json!({ "thoughtSignature": signature, "call_id": call_id }),
                    )));
                }
            }
        }
        Ok(chunks)
    }

    /// The signed text parts of a response whose text is now whole, each
    /// kept with its text and how far its start lies from the text's end.
    fn take_signed_text(&mut self) -> Vec<StreamChunk> {
        let Some(origin) = &self.origin else {
            return Vec::new();
        };
        self.signed_text
            .drain(..)
            .map(|(signature, text, start)| {
                StreamChunk::NativeReasoning(origin.keep(
                    NativeReasoningFormat::GoogleGenerateContent,
                    serde_json::json!({
                        "thoughtSignature": signature,
                        "text": text,
                        "text_from_end": self.text_len - start,
                    }),
                ))
            })
            .collect()
    }

    fn take_finish_reason(&mut self) -> Result<FinishReason, ProviderError> {
        match self.finish_reason.take() {
            Some(Ok(FinishReason::Stop)) if !self.call_ids.is_empty() => Ok(FinishReason::ToolUse),
            Some(reason) => reason,
            None => Ok(FinishReason::Unknown),
        }
    }
}

// ---------------------------------------------------------------------------
// LlmProvider implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl LlmProvider for GoogleProvider {
    fn model_id(&self) -> &str {
        &self.config.model
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        google_effort_capability(model)
    }

    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        Self::request_document(&self.build_request(request), stream)
    }

    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        let model = request.model.as_deref().unwrap_or(&self.config.model);
        request_destination(&self.config.base_url, &generate_content_path(model, stream))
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
        let model = request.model.as_deref().unwrap_or(&self.config.model);
        let body = self.build_request(&request);
        let gemini_response = self.complete_once(model, &body, report).await?;

        let (content, _tool_calls, finish_reason) = Self::parse_response(&gemini_response)?;

        let usage = gemini_response.usage_metadata.as_ref();
        Ok(CompletionResponse {
            content,
            usage: usage.map(TokenUsage::from),
            finish_reason,
            provider_stop_reason: gemini_response.stop_reason(),
            cost: None,
            model: gemini_response.model_version.clone(),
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
        let model = request.model.as_deref().unwrap_or(&self.config.model);
        let body = self.build_tool_request(&request);
        let gemini_response = self.complete_once(model, &body, report).await?;

        let (content, tool_calls, finish_reason) = Self::parse_response(&gemini_response)?;

        let usage = gemini_response.usage_metadata.as_ref();
        Ok(ToolCompletionResponse {
            content,
            usage: usage.map(TokenUsage::from),
            finish_reason,
            cost: None,
            tool_calls,
            model: gemini_response.model_version.clone(),
            upstream: None,
        })
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let model = request.model.as_deref().unwrap_or(&self.config.model);
        let body = self.build_request(&request);
        let request = self.http_request(model, true, &body);
        let api_key = self.config.api_key.clone();
        let provider_id = self.config.provider_id_or(ADAPTER).to_owned();
        let origin = self.config.reasoning_origin(ADAPTER, model);
        let wrapper = self.config.call_wrapper().cloned();
        let address = self.config.base_url.clone();
        let document = Self::request_document(&body, true);

        spawn_stream_forwarder(move |tx| async move {
            let request = match request {
                Ok(request) => request,
                Err(error) => {
                    let _ = tx.send(crate::http::failure_chunk(error));
                    return;
                }
            };
            let departure = crate::call_wrapper::StreamDeparture::default();
            let response = match crate::call_wrapper::send_observed(
                swage_protocol::plugin::provider_call::ProviderCallPurpose::Round,
                wrapper.as_ref(),
                &provider_id,
                &address,
                request,
                departure.reporter(&tx, document),
            )
            .await
            {
                Ok(r) => r,
                Err(error) => {
                    return departure.fail(
                        &tx,
                        crate::http::failure_chunk(GoogleProvider::redact_error(
                            error.into(),
                            api_key.as_deref(),
                        )),
                    );
                }
            };

            if !response.status().is_success() {
                let status = response.status().as_u16();
                let body_text = match crate::http::failure_text(response, &address).await {
                    Ok(text) => text,
                    Err(stopped) => {
                        let _ = tx.send(crate::http::failure_chunk(stopped.into()));
                        return;
                    }
                };
                let err = crate::http::map_keyed_http_error(
                    &provider_id,
                    status,
                    body_text,
                    None,
                    api_key.as_deref(),
                );
                let _ = tx.send(crate::http::failure_chunk(err));
                return;
            }

            let http_status = response.status().as_u16();
            let wrapped = crate::http::wrapped_reply(&response);
            let reads_reply = crate::http::reply_is_wrapped(&response);
            let events = sse_stream_from_bytes(response.bytes_stream(), reads_reply, &address);
            tokio::pin!(events);
            let mut stream = GeminiStream {
                origin: Some(origin),
                ..GeminiStream::default()
            };
            let mut forwarded = crate::usage::ReportedUsage::default();
            let mut saw_output = false;
            // Heard at the finish reason, the provider's last word: what
            // follows it is read for a bounded time for the usage it
            // reports, and nothing in it undoes the reply but a wrapper's
            // stop, which `stopped` keeps until the provider's own account
            // of the reply has been given.
            let mut read_on = crate::http::ReadOn::default();
            let mut stopped = None;
            let mut serving_model = None;

            loop {
                let Some(event) = read_on.next(&mut events).await else {
                    break;
                };
                if matches!(&event, Ok(event) if event.data == crate::http::END_OF_EVENTS) {
                    break;
                }
                let parsed = if read_on.has_heard() {
                    match event {
                        Ok(event) => stream.read_trailing_usage(&event.data),
                        Err(error @ ProviderError::CallStopped { .. }) => {
                            stopped = Some(error);
                            break;
                        }
                        Err(_) => break,
                    }
                    Ok(Vec::new())
                } else {
                    event.and_then(|event| stream.parse_event(&event.data))
                };
                // Waiting calls lose their place before anything of this
                // frame is told.
                if !read_on.has_heard()
                    && stream.cut_off()
                    && tx.send(StreamChunk::ToolCallsClosed).is_err()
                {
                    return;
                }
                // Forward the model before a later stop or transport error can
                // end the stream. A normal STOP often carries no explanation.
                if let Some(model) = stream.model_version.take()
                    && serving_model.as_ref() != Some(&model)
                {
                    serving_model =
                        Some(GoogleProvider::redact_api_key(&model, api_key.as_deref()));
                    let witness = ProviderResponseWitness {
                        http_status,
                        model: serving_model.clone(),
                        ..Default::default()
                    };
                    if tx
                        .send(StreamChunk::ProviderResponseWitness(witness))
                        .is_err()
                    {
                        return;
                    }
                }
                let chunks = match parsed {
                    Ok(chunks) => chunks,
                    Err(error @ ProviderError::CallStopped { .. }) => {
                        let _ = tx.send(crate::http::failure_chunk(error));
                        return;
                    }
                    Err(error) => {
                        let error = StreamChunk::Error {
                            message: GoogleProvider::redact_api_key(
                                &error.to_string(),
                                api_key.as_deref(),
                            ),
                        };
                        return crate::http::end_reply(
                            &tx,
                            events.as_mut(),
                            None,
                            error,
                            wrapped.as_ref(),
                            !stream.call_ids.is_empty(),
                        )
                        .await;
                    }
                };
                for mut chunk in chunks {
                    if matches!(
                        chunk,
                        StreamChunk::Error { .. } | StreamChunk::ProviderFailure(_)
                    ) {
                        crate::provider::mask_failure(&mut chunk, api_key.as_deref());
                        return crate::http::end_reply(
                            &tx,
                            events.as_mut(),
                            None,
                            chunk,
                            wrapped.as_ref(),
                            !stream.call_ids.is_empty(),
                        )
                        .await;
                    }
                    saw_output |= matches!(
                        &chunk,
                        StreamChunk::Delta { content } if !content.is_empty()
                    ) || matches!(chunk, StreamChunk::ToolUse { .. });
                    if tx.send(chunk).is_err() {
                        return;
                    }
                }
                if let Some(growth) = stream.totals().and_then(|u| forwarded.growth(u))
                    && tx.send(StreamChunk::Usage(growth)).is_err()
                {
                    return;
                }
                // A finish reason is the provider's last word: the reply is
                // settled on it, not on the body's end.
                if stream.finish_reason.is_some() && !read_on.has_heard() {
                    read_on.heard();
                }
            }

            // A stream whose last candidate carried no finishReason was cut off.
            // The usage it reported before ending still reaches the record.
            if stream.finish_reason.is_none() {
                let account = StreamChunk::ProviderResponseWitness(ProviderResponseWitness {
                    http_status,
                    model: serving_model,
                    usage: stream.totals(),
                    ..ProviderResponseWitness::default()
                });
                // The rest is read as a known failure's is, for a wrapper's
                // stop in it.
                let early = stream_ended_early("Gemini", saw_output);
                return crate::http::end_reply(
                    &tx,
                    events.as_mut(),
                    Some(account),
                    early,
                    wrapped.as_ref(),
                    !stream.call_ids.is_empty(),
                )
                .await;
            }
            if stopped.is_some() && !stream.call_ids.is_empty() {
                let _ = tx.send(StreamChunk::ToolCallsClosed);
            }
            for kept in stream.take_signed_text() {
                if tx.send(kept).is_err() {
                    return;
                }
            }
            let finish_reason = stream.take_finish_reason();
            if let Some(reason) = stream.stop_reason.take() {
                let _ = tx.send(StreamChunk::ProviderResponseWitness(
                    ProviderResponseWitness {
                        http_status,
                        model: serving_model,
                        stop_reason: Some(GoogleProvider::redact_api_key(
                            &reason,
                            api_key.as_deref(),
                        )),
                        usage: stream.totals(),
                        ..ProviderResponseWitness::default()
                    },
                ));
            }
            if let Some(stopped) = stopped {
                let _ = tx.send(crate::http::failure_chunk(stopped));
                return;
            }
            let terminal = match finish_reason {
                Ok(reason) => StreamChunk::Done {
                    finish_reason: Some(reason),
                },
                Err(error) => crate::http::failure_chunk(error),
            };
            read_on
                .end(
                    &tx,
                    events.as_mut(),
                    None,
                    terminal,
                    wrapped.as_ref(),
                    !stream.call_ids.is_empty(),
                )
                .await;
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;
    use swage_core::{ChatMessage, ReasoningReplay, Role};

    // --- System message extraction ---

    /// Another provider's conversation reaches Gemini as it takes one: the
    /// empty reply left out, each run of one role one content, and the tool
    /// result as a function response naming its call, not as plain text.
    /// The part of the prompt Gemini's cache served is kept with the usage.
    #[test]
    fn usage_says_how_much_of_the_prompt_the_cache_served() {
        let usage: UsageMetadata = serde_json::from_str(
            r#"{"promptTokenCount":5000,"candidatesTokenCount":20,"cachedContentTokenCount":4096}"#,
        )
        .unwrap();
        assert_eq!(
            TokenUsage::from(&usage),
            TokenUsage::new(5000, 20).with_cache(Some(4096), None, None)
        );
    }

    #[test]
    fn another_providers_conversation_is_sent_as_gemini_takes_it() {
        let provider = GoogleProvider::from_config(crate::test_support::local_provider_config());
        let body = provider.provider_request_snapshot(
            &crate::test_support::another_providers_conversation(),
            false,
        )["body"]
            .clone();
        let contents = body["contents"].as_array().unwrap();
        let roles: Vec<&str> = contents
            .iter()
            .map(|c| c["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, ["user", "model", "user"], "{body:#}");
        assert_eq!(contents[0]["parts"].as_array().unwrap().len(), 3);
        assert_eq!(contents[1]["parts"][0]["functionCall"]["name"], "file_read");
        let answer = &contents[2]["parts"];
        assert_eq!(answer[0]["functionResponse"]["name"], "file_read");
        assert_eq!(answer[0]["functionResponse"]["response"]["result"], "alpha");
        assert_eq!(answer[1]["text"], "A notice.");
    }

    #[test]
    fn extract_system_separates_system_messages() {
        let messages = vec![
            ChatMessage::new(Role::System, "Be helpful"),
            ChatMessage::new(Role::User, "Hello"),
            ChatMessage::new(Role::System, "Be concise"),
        ];
        let (system, remaining) = GoogleProvider::extract_system(&messages);
        assert!(system.is_some());
        let instruction = system.unwrap();
        let text = instruction.parts[0].text.as_ref().unwrap();
        assert!(text.contains("Be helpful"));
        assert!(text.contains("Be concise"));
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].role(), Role::User);
    }

    #[test]
    fn extract_system_returns_none_when_no_system_messages() {
        let messages = vec![ChatMessage::new(Role::User, "Hello")];
        let (system, remaining) = GoogleProvider::extract_system(&messages);
        assert!(system.is_none());
        assert_eq!(remaining.len(), 1);
    }

    // --- Message conversion ---

    #[test]
    fn convert_user_message_to_gemini_format() {
        let msg = ChatMessage::new(Role::User, "Hello");
        let converted = GoogleProvider::convert_messages(&[&msg], &|_| true);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0].role.as_deref(), Some("user"));
        assert_eq!(converted[0].parts[0].text.as_deref(), Some("Hello"));
    }

    #[test]
    fn convert_assistant_message_uses_model_role() {
        let msg = ChatMessage::new(Role::Assistant, "Hi there");
        let converted = GoogleProvider::convert_messages(&[&msg], &|_| true);
        assert_eq!(converted[0].role.as_deref(), Some("model"));
    }

    #[test]
    fn convert_image_parts_use_inline_data_and_file_data() {
        let message = ChatMessage::new_parts(
            Role::User,
            vec![
                ContentPart::Text {
                    text: "Describe these images".into(),
                },
                ContentPart::ImageUrl {
                    url: "data:image/png;base64,cG5nLWJ5dGVz".into(),
                },
                ContentPart::ImageUrl {
                    url: "https://generativelanguage.googleapis.com/v1beta/files/abc123".into(),
                },
            ],
        );

        let json =
            serde_json::to_value(GoogleProvider::convert_messages(&[&message], &|_| true)).unwrap();
        assert_eq!(
            json[0]["parts"],
            serde_json::json!([
                {"text": "Describe these images"},
                {"inlineData": {"mimeType": "image/png", "data": "cG5nLWJ5dGVz"}},
                {"fileData": {
                    "fileUri": "https://generativelanguage.googleapis.com/v1beta/files/abc123"
                }}
            ])
        );
    }

    /// An image attached by web address on a turn served elsewhere reaches
    /// Gemini as a note, never as a `fileUri` it would refuse.
    #[test]
    fn an_image_at_a_web_address_is_sent_as_a_note() {
        let message = ChatMessage::new_parts(
            Role::User,
            vec![
                ContentPart::Text {
                    text: "What is this?".into(),
                },
                ContentPart::ImageUrl {
                    url: "https://example.test/cat.png".into(),
                },
            ],
        );
        let json =
            serde_json::to_value(GoogleProvider::convert_messages(&[&message], &|_| true)).unwrap();
        assert_eq!(
            json[0]["parts"],
            serde_json::json!([
                {"text": "What is this?"},
                {"text": swage_core::model_images::IMAGE_ADDRESS_NOT_SENT},
            ])
        );
    }

    #[test]
    fn image_part_rejects_an_empty_inline_payload() {
        assert!(GoogleProvider::image_part("data:image/png;base64,").is_none());
    }

    #[test]
    fn convert_image_only_user_keeps_the_image_part() {
        let message = ChatMessage::new_parts(
            Role::User,
            vec![ContentPart::ImageUrl {
                url: "data:image/png;base64,cG5nLWJ5dGVz".into(),
            }],
        );

        let json =
            serde_json::to_value(GoogleProvider::convert_messages(&[&message], &|_| true)).unwrap();
        assert_eq!(
            json,
            serde_json::json!([{
                "role": "user",
                "parts": [{"inlineData": {"mimeType": "image/png", "data": "cG5nLWJ5dGVz"}}]
            }])
        );
    }

    #[test]
    fn convert_tool_replay_to_function_call_and_response_parts() {
        let messages = swage_core::build_tool_round_messages(
            &[ToolCall {
                call_id: "call_1".into(),
                name: "search".into(),
                arguments: serde_json::json!({"query": "rust"}),
            }],
            &[swage_core::ToolResult {
                call_id: "call_1".into(),
                content: "found rust".into(),
                is_error: false,
            }],
            "Searching.",
        );
        assert!(
            messages[0].tool_replay().is_some(),
            "fixture should exercise canonical replay"
        );
        assert!(
            messages[1].tool_replay().is_some(),
            "fixture should exercise canonical replay"
        );

        let converted =
            GoogleProvider::convert_messages(&messages.iter().collect::<Vec<_>>(), &|_| true);

        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0].role.as_deref(), Some("model"));
        assert_eq!(converted[0].parts[0].text.as_deref(), Some("Searching."));
        let fc = converted[0]
            .parts
            .iter()
            .find_map(|part| part.function_call.as_ref())
            .expect("function call should be present");
        assert_eq!(fc.name, "search");
        assert_eq!(fc.args["query"], "rust");

        assert_eq!(converted[1].role.as_deref(), Some("user"));
        let fr = converted[1]
            .parts
            .iter()
            .find_map(|part| part.function_response.as_ref())
            .expect("function response should be present");
        assert_eq!(fr.name, "search");
        assert_eq!(fr.id.as_deref(), fc.id.as_deref());
        assert_eq!(fr.response["result"], "found rust");
    }

    // --- Request building ---

    #[test]
    fn build_request_separates_system_instruction() {
        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "key",
            "gemini-pro",
            "https://generativelanguage.googleapis.com",
        ));
        let request = CompletionRequest {
            effort: None,
            messages: vec![
                ChatMessage::new(Role::System, "Be helpful"),
                ChatMessage::new(Role::User, "Hello"),
            ],
            model: None,
            max_tokens: Some(100),
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        let body = provider.build_request(&request);
        assert!(body.system_instruction.is_some());
        assert_eq!(body.contents.len(), 1); // Only user message.
        assert_eq!(
            body.generation_config.as_ref().unwrap().max_output_tokens,
            Some(100)
        );
    }

    #[test]
    fn provider_request_snapshot_uses_generate_content_wire_body() {
        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "key",
            "gemini-pro",
            "https://generativelanguage.googleapis.com",
        ));
        let request = CompletionRequest {
            effort: None,
            messages: vec![
                ChatMessage::new(Role::System, "Be helpful"),
                ChatMessage::new(Role::User, "Use a tool"),
            ],
            model: None,
            max_tokens: Some(100),
            temperature: None,
            stop_sequences: None,
            metadata: None,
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

        assert_eq!(snapshot["provider"], "google");
        assert_eq!(snapshot["protocol"], "generate_content");
        assert!(snapshot.get("endpoint").is_none());
        let stream_destination = provider.provider_request_destination(&request, true);
        assert_eq!(
            stream_destination.map(|d| d.url).as_deref(),
            Some(
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-pro:streamGenerateContent?alt=sse"
            )
        );
        let whole_request = CompletionRequest {
            model: Some("gemini-flash".into()),
            ..request
        };
        let destination = provider.provider_request_destination(&whole_request, false);
        assert_eq!(
            destination.map(|d| d.url).as_deref(),
            Some(
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-flash:generateContent"
            )
        );
        assert_eq!(snapshot["stream"], true);
        assert_eq!(
            snapshot["body"]["systemInstruction"]["parts"][0]["text"],
            "Be helpful"
        );
        assert_eq!(snapshot["body"]["contents"][0]["role"], "user");
        assert_eq!(
            snapshot["body"]["tools"][0]["functionDeclarations"][0]["name"],
            "ping"
        );
    }

    #[test]
    fn only_explicit_supported_off_sends_a_zero_google_budget() {
        use swage_core::Effort;
        assert!(google_thinking_config(EffortControl::Budget { tokens: 0 }).is_none());
        for (model, floor) in [
            ("gemini-2.5-flash", 1),
            ("gemini-2.5-flash-lite", 512),
            ("custom", 1),
        ] {
            for can_disable in [false, true] {
                for max_tokens in [0, 1, 24576] {
                    let capability = swage_config::Protocol::Google.served_effort_capability(
                        model,
                        Some(EffortCapability::Budget {
                            min_tokens: 0,
                            max_tokens,
                            can_disable,
                        }),
                        None,
                    );
                    for level in Effort::ALL {
                        let resolved = swage_core::resolve_effort(level, &capability);
                        let sent = google_thinking_config(resolved.control)
                            .map(|config| config.thinking_budget);
                        if can_disable && level == Effort::Off {
                            assert_eq!(sent, Some(0));
                        } else if max_tokens < floor {
                            assert_eq!(sent, None);
                        } else {
                            assert!((floor..=max_tokens).contains(&sent.unwrap()));
                            if matches!(level, Effort::Off | Effort::Minimal) {
                                assert_eq!(sent, Some(floor));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn every_resolved_google_budget_reaches_the_wire() {
        use swage_core::Effort;

        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "key",
            "gemini-2.5-flash",
            "https://generativelanguage.googleapis.com",
        ));
        let capability = google_effort_capability("gemini-2.5-flash").expect("known family");
        let mut previous = None;

        for level in Effort::ALL {
            let resolved = swage_core::resolve_effort(level, &capability);
            let body = serde_json::to_value(provider.build_request(&CompletionRequest {
                effort: Some(resolved),
                messages: vec![],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            }))
            .unwrap();
            let expected_google_body = serde_json::json!({
                "contents": [],
                "generationConfig": {"thinkingConfig": {"thinkingBudget": 1}}
            });
            assert!(
                body["generationConfig"].get("thinkingConfig").is_some(),
                "the documented positive-control body nests thinkingConfig in generationConfig"
            );
            let budget = body["generationConfig"]["thinkingConfig"]["thinkingBudget"]
                .as_u64()
                .expect("resolved Google control is a numeric budget");
            if level == Effort::Minimal {
                assert_eq!(
                    body["generationConfig"], expected_google_body["generationConfig"],
                    "the documented positive-control fixture is the generated request shape"
                );
            }
            assert!(previous.is_none_or(|previous| budget > previous));
            previous = Some(budget);
        }
    }

    #[test]
    fn lowest_non_off_google_effort_resolves_to_each_flash_family_floor() {
        use swage_core::Effort;

        for (model, expected_budget) in [("gemini-2.5-flash-lite", 512), ("gemini-2.5-flash", 1)] {
            let provider = GoogleProvider::from_config(ProviderConfig::new(
                "key",
                model,
                "https://generativelanguage.googleapis.com",
            ));
            let capability = google_effort_capability(model).expect("known Flash family");
            let resolved = swage_core::resolve_effort(Effort::Minimal, &capability);
            let body = serde_json::to_value(provider.build_request(&CompletionRequest {
                effort: Some(resolved),
                messages: vec![],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            }))
            .expect("Google request serialises");

            assert_eq!(
                body["generationConfig"]["thinkingConfig"]["thinkingBudget"], expected_budget,
                "{model} sends its documented lowest non-off thinking budget"
            );
        }
    }

    #[test]
    fn resolved_google_disable_and_omission_reach_the_wire_as_resolved() {
        use swage_core::Effort;

        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "key",
            "gemini-2.5-flash",
            "https://generativelanguage.googleapis.com",
        ));
        let capability = google_effort_capability("gemini-2.5-flash").expect("known family");
        let disabled = swage_core::resolve_effort(Effort::Off, &capability);
        let body = serde_json::to_value(provider.build_request(&CompletionRequest {
            effort: Some(disabled),
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }))
        .unwrap();
        let expected_google_body = serde_json::json!({
            "contents": [],
            "generationConfig": {"thinkingConfig": {"thinkingBudget": 0}}
        });
        assert_eq!(
            body["generationConfig"], expected_google_body["generationConfig"],
            "the documented positive-control fixture is the generated disable shape"
        );

        let omitted = serde_json::to_value(provider.build_request(&CompletionRequest {
            effort: None,
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }))
        .unwrap();
        assert!(omitted.get("generationConfig").is_none());
    }

    #[test]
    fn effort_capability_is_declared_only_for_documented_google_models() {
        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "key",
            "gemini-2.5-flash",
            "https://generativelanguage.googleapis.com",
        ));
        assert!(provider.effort_capability("gemini-2.5-flash").is_some());
        assert!(
            provider
                .effort_capability("gemini-2.5-flash-lite")
                .is_some()
        );
        assert!(provider.effort_capability("gemini-2.5-pro").is_none());
        assert!(provider.effort_capability("gemini-3-pro").is_none());
    }

    #[test]
    fn build_tool_request_includes_function_declarations() {
        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "key",
            "gemini-pro",
            "https://generativelanguage.googleapis.com",
        ));
        let request = ToolCompletionRequest {
            messages: vec![ChatMessage::new(Role::User, "search")],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![serde_json::json!({
                "name": "search",
                "description": "Web search",
                "parameters": { "type": "object", "properties": { "q": { "type": "string" } } }
            })],
        };
        let body = provider.build_tool_request(&request);
        assert_eq!(body.tools.len(), 1);
        assert_eq!(body.tools[0].function_declarations.len(), 1);
        assert_eq!(body.tools[0].function_declarations[0].name, "search");
    }

    #[test]
    fn build_tool_request_flattens_provider_facing_schema() {
        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "key",
            "gemini-pro",
            "https://generativelanguage.googleapis.com",
        ));
        let request = ToolCompletionRequest {
            messages: vec![ChatMessage::new(Role::User, "search")],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![serde_json::json!({
                "name": "search",
                "description": "Web search",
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

        let body = provider.build_tool_request(&request);
        let schema = &body.tools[0].function_declarations[0].parameters_json_schema;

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

    // --- HTTP requests ---

    #[test]
    fn requests_put_the_api_key_in_a_sensitive_header() {
        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "test-key",
            "gemini-pro",
            "https://generativelanguage.googleapis.com",
        ));
        let body = GenerateContentRequest {
            contents: Vec::new(),
            system_instruction: None,
            generation_config: None,
            tools: Vec::new(),
        };
        for (stream, path, query) in [
            (false, "/v1beta/models/gemini-pro:generateContent", None),
            (
                true,
                "/v1beta/models/gemini-pro:streamGenerateContent",
                Some("alt=sse"),
            ),
        ] {
            let request = provider
                .http_request("gemini-pro", stream, &body)
                .unwrap()
                .build()
                .unwrap();
            assert_eq!(request.url().path(), path);
            assert_eq!(request.url().query(), query);
            let key = &request.headers()["x-goog-api-key"];
            assert_eq!(key, "test-key");
            assert!(key.is_sensitive());
        }
    }

    #[tokio::test]
    async fn a_redirect_cannot_forward_the_api_key_to_another_origin() {
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };

        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let destination = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin.local_addr().unwrap();
        let destination_addr = destination.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = origin.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 1024];
            while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
                let count = socket.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0, "request ended before its headers arrived");
                bytes.extend_from_slice(&buffer[..count]);
            }
            let request = String::from_utf8_lossy(&bytes);
            assert!(request.starts_with("POST /v1beta/models/gemini-pro:generateContent HTTP/1.1"));
            assert!(request.contains("x-goog-api-key: test-key\r\n"));
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{destination_addr}/redirected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        });

        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "test-key",
            "gemini-pro",
            format!("http://{origin_addr}"),
        ));
        let request = provider
            .http_request(
                "gemini-pro",
                false,
                &GenerateContentRequest {
                    contents: Vec::new(),
                    system_instruction: None,
                    generation_config: None,
                    tools: Vec::new(),
                },
            )
            .unwrap();
        let response = tokio::time::timeout(std::time::Duration::from_secs(5), request.send())
            .await
            .expect("request should stop at the redirect")
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        server.await.unwrap();
    }

    /// Stops every call, keeping what it was handed.
    #[derive(Debug, Default)]
    struct Refusing(std::sync::Mutex<Vec<crate::call_wrapper::OutgoingCall>>);

    #[async_trait::async_trait]
    impl crate::call_wrapper::CallWrapper for Refusing {
        async fn before_send(
            &self,
            call: crate::call_wrapper::OutgoingCall,
        ) -> Result<crate::call_wrapper::Admitted, crate::call_wrapper::CallStopped> {
            let provider = call.provider.clone();
            self.0.lock().unwrap().push(call);
            Err(crate::call_wrapper::CallStopped {
                provider,
                reason: "No evidence for this endpoint.".into(),
                address_refused: false,
            })
        }
    }

    #[tokio::test]
    async fn whole_and_streamed_requests_pass_the_call_wrapper_without_the_key() {
        let wrapper = std::sync::Arc::new(Refusing::default());
        let endpoint = crate::test_support::Unanswering::start();
        let provider = GoogleProvider::from_config(
            ProviderConfig::new("test-key", "gemini-pro", endpoint.base_url())
                .with_call_wrapper(Some(wrapper.clone())),
        );
        let request = CompletionRequest {
            effort: None,
            messages: vec![ChatMessage::new(Role::User, "hi")],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        let error = provider
            .complete(request.clone())
            .await
            .expect_err("stopped");
        assert!(
            matches!(&error, ProviderError::CallStopped { reason, .. } if reason == "No evidence for this endpoint."),
            "{error:?}"
        );
        let chunks: Vec<_> = provider.stream(request).collect().await;
        assert!(
            matches!(chunks.last(), Some(StreamChunk::ProviderCallStopped { message, sent: false })
                if message.contains("No evidence for this endpoint.")),
            "{chunks:?}"
        );
        {
            let handed = wrapper.0.lock().unwrap();
            assert_eq!(handed.len(), 2);
            for call in handed.iter() {
                assert!(!call.headers.contains_key("x-goog-api-key"), "{call:?}");
                assert!(!String::from_utf8_lossy(&call.body).contains("test-key"));
            }
        }
        // The wrapper keeps every call it was handed, and with each a
        // handle on the connection its request would have left on, which
        // the transport has closed all the same.
        assert_eq!(
            endpoint.received(2).await,
            b"",
            "nothing of either request left, and neither connection is open"
        );
        assert_eq!(wrapper.0.lock().unwrap().len(), 2);
    }

    /// The chunks a wrapped Gemini stream of `frames` gives, under a
    /// wrapper that stops the reply at its end.
    async fn stopped_at_the_end(frames: &[&str]) -> Vec<StreamChunk> {
        let body: String = frames
            .iter()
            .map(|frame| format!("data: {}\n\n", frame.replace('\n', "")))
            .collect();
        let server = crate::test_support::serve_sse_once(body);
        let provider = GoogleProvider::from_config(
            ProviderConfig::new("key", "gemini-test", server.base_url())
                .with_call_wrapper(Some(std::sync::Arc::new(crate::test_support::StopsAtEnd))),
        );
        let chunks = provider
            .stream(CompletionRequest {
                effort: None,
                messages: vec![ChatMessage::new(Role::User, "Go")],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .collect()
            .await;
        drop(server);
        chunks
    }

    /// A wrapper's stop met while the rest of a finished reply is read
    /// ends the call, and the provider's own reason for the finish is still
    /// given ahead of it.
    #[tokio::test]
    async fn a_stop_after_the_finish_keeps_the_providers_reason() {
        let chunks = stopped_at_the_end(&[
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hi"}]},
                "finishReason":"STOP","finishMessage":"The reply was complete."}]}"#,
            r#"{"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1}}"#,
        ])
        .await;
        let reason = chunks.iter().position(|chunk| {
            matches!(chunk,
            StreamChunk::ProviderResponseWitness(witness)
                if witness.stop_reason.as_deref() == Some("The reply was complete."))
        });
        let stopped = chunks.iter().position(|chunk| {
            matches!(chunk,
            StreamChunk::ProviderCallStopped { message, .. }
                if message.contains(crate::test_support::StopsAtEnd::REASON))
        });
        assert!(
            matches!((reason, stopped), (Some(reason), Some(stopped)) if reason < stopped),
            "{chunks:?}"
        );
        assert_eq!(stopped, Some(chunks.len() - 1), "{chunks:?}");
        assert!(
            !chunks
                .iter()
                .any(|chunk| matches!(chunk, StreamChunk::Done { .. }))
        );
    }

    /// A wrapped stream that ends before its finish reason is read on as a
    /// known failure's is, so a wrapper's stop at its end ends the call.
    #[tokio::test]
    async fn a_stop_after_an_early_end_ends_the_call() {
        let chunks = stopped_at_the_end(&[
            r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hi"}]}}]}"#,
        ])
        .await;
        assert!(
            matches!(chunks.last(), Some(StreamChunk::ProviderCallStopped { message, .. })
                if message.contains(crate::test_support::StopsAtEnd::REASON)),
            "{chunks:?}"
        );
    }

    #[tokio::test]
    async fn plain_stop_and_trailing_frames_both_report_the_serving_model() {
        let chunks = stopped_at_the_end(&[
            r#"{"modelVersion":"first"}"#,
            r#"{"modelVersion":"first","candidates":[{"finishReason":"STOP"}]}"#,
            r#"{"modelVersion":"served","usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1}}"#,
        ]).await;
        let models: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::ProviderResponseWitness(w) => w.model.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(models, ["first", "served"]);
    }

    /// Usage after the finish reason is kept though a part of its event
    /// that the adapter does not take cannot be read.
    #[tokio::test]
    async fn trailing_usage_survives_a_part_it_does_not_take() {
        let mut stream = GeminiStream::default();
        stream.read_trailing_usage(
            r#"{"candidates":"not a list","usageMetadata":{"promptTokenCount":7,"candidatesTokenCount":2}}"#,
        );
        let usage = stream.totals().expect("the usage is kept");
        assert_eq!(
            (usage.input_tokens, usage.output_tokens),
            (Some(7), Some(2))
        );
    }

    #[test]
    fn redact_api_key_in_text_removes_embedded_key() {
        let redacted = GoogleProvider::redact_api_key(
            "request failed for https://x.test?key=test-key with body test-key",
            Some("test-key"),
        );
        assert!(redacted.contains("REDACTED"));
        assert!(!redacted.contains("test-key"));
    }

    // --- Finish reason parsing ---

    #[test]
    fn parse_finish_reason_stop() {
        assert_eq!(
            GoogleProvider::parse_finish_reason(Some("STOP")).unwrap(),
            FinishReason::Stop
        );
    }

    #[test]
    fn parse_finish_reason_max_tokens() {
        assert_eq!(
            GoogleProvider::parse_finish_reason(Some("MAX_TOKENS")).unwrap(),
            FinishReason::Length
        );
    }

    #[test]
    fn parse_finish_reason_safety() {
        assert_eq!(
            GoogleProvider::parse_finish_reason(Some("SAFETY")).unwrap(),
            FinishReason::ContentFilter
        );
    }

    #[test]
    fn parse_finish_reason_recitation() {
        assert_eq!(
            GoogleProvider::parse_finish_reason(Some("RECITATION")).unwrap(),
            FinishReason::ContentFilter,
        );
    }

    #[test]
    fn parse_finish_reason_unknown_variant() {
        assert_eq!(
            GoogleProvider::parse_finish_reason(Some("OTHER")).unwrap(),
            FinishReason::Unknown
        );
        assert_eq!(
            GoogleProvider::parse_finish_reason(None).unwrap(),
            FinishReason::Unknown
        );
    }

    // --- Response parsing ---

    /// A blocked candidate's finish message and blocking categories are the
    /// provider's own account of why it stopped.
    #[test]
    fn a_blocked_candidate_carries_the_providers_stop_reason() {
        let response: GenerateContentResponse = serde_json::from_str(
            r#"{"candidates":[{"finishReason":"SAFETY",
                "finishMessage":"Provider safety rule: summary blocked.",
                "safetyRatings":[
                    {"category":"HARM_CATEGORY_DANGEROUS_CONTENT","probability":"HIGH","blocked":true},
                    {"category":"HARM_CATEGORY_HARASSMENT","probability":"NEGLIGIBLE"}]}]}"#,
        )
        .unwrap();
        let candidate = &response.candidates[0];
        assert_eq!(
            candidate.stop_reason().as_deref(),
            Some("Provider safety rule: summary blocked. blocked: HARM_CATEGORY_DANGEROUS_CONTENT")
        );
        let (content, _, finish) = GoogleProvider::parse_response(&response).unwrap();
        assert_eq!(content, "");
        assert_eq!(finish, FinishReason::ContentFilter);

        let plain: GenerateContentResponse =
            serde_json::from_str(r#"{"candidates":[{"finishReason":"STOP"}]}"#).unwrap();
        assert_eq!(plain.candidates[0].stop_reason(), None);
    }

    /// A prompt Google blocks has no candidates; it is filtered, with the
    /// block reason and message as the provider's stop reason.
    #[test]
    fn a_blocked_prompt_is_filtered_with_its_block_reason() {
        let response: GenerateContentResponse = serde_json::from_str(
            r#"{"promptFeedback":{"blockReason":"SAFETY",
                "blockReasonMessage":"Review prompt blocked by provider safety policy"}}"#,
        )
        .unwrap();
        let (content, calls, finish) = GoogleProvider::parse_response(&response).unwrap();
        assert_eq!(content, "");
        assert!(calls.is_empty());
        assert_eq!(finish, FinishReason::ContentFilter);
        assert_eq!(
            response.stop_reason().as_deref(),
            Some("prompt blocked (SAFETY): Review prompt blocked by provider safety policy")
        );
    }

    #[test]
    fn parse_response_extracts_text() {
        let response = GenerateContentResponse {
            error: None,
            model_version: None,
            candidates: vec![Candidate {
                content: Some(GeminiContent {
                    role: Some("model".into()),
                    parts: vec![GeminiPart {
                        text: Some("Hello!".into()),
                        inline_data: None,
                        file_data: None,
                        function_call: None,
                        function_response: None,
                        thought_signature: None,
                        thought: None,
                    }],
                }),
                finish_reason: Some("STOP".into()),
                finish_message: None,
                safety_ratings: Vec::new(),
            }],
            usage_metadata: Some(UsageMetadata {
                prompt_token_count: Some(10),
                candidates_token_count: Some(5),
                thoughts_token_count: None,
                cached_content_token_count: None,
            }),
            prompt_feedback: None,
        };
        let (content, tool_calls, finish) = GoogleProvider::parse_response(&response).unwrap();
        assert_eq!(content, "Hello!");
        assert!(tool_calls.is_empty());
        assert_eq!(finish, FinishReason::Stop);
    }

    #[test]
    fn parse_response_extracts_function_calls() {
        let response = GenerateContentResponse {
            error: None,
            model_version: None,
            candidates: vec![Candidate {
                content: Some(GeminiContent {
                    role: Some("model".into()),
                    parts: vec![GeminiPart {
                        text: None,
                        inline_data: None,
                        file_data: None,
                        function_call: Some(GeminiFunctionCall {
                            id: None,
                            name: "get_weather".into(),
                            args: serde_json::json!({"location": "London"}),
                        }),
                        function_response: None,
                        thought_signature: None,
                        thought: None,
                    }],
                }),
                finish_reason: Some("STOP".into()),
                finish_message: None,
                safety_ratings: Vec::new(),
            }],
            usage_metadata: None,
            prompt_feedback: None,
        };
        let (content, tool_calls, finish) = GoogleProvider::parse_response(&response).unwrap();
        assert!(content.is_empty());
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].name, "get_weather");
        // Gemini returns STOP for function calls — we override to ToolUse.
        assert_eq!(finish, FinishReason::ToolUse);
    }

    #[test]
    fn parse_response_errors_on_empty_candidates() {
        let response = GenerateContentResponse {
            error: None,
            model_version: None,
            candidates: vec![],
            usage_metadata: None,
            prompt_feedback: None,
        };
        assert!(GoogleProvider::parse_response(&response).is_err());
    }

    // --- Streaming event parsing ---

    #[test]
    fn thought_text_is_separate_from_the_answer() {
        let mut stream = GeminiStream::default();
        let chunks = stream
            .parse_event(
                r#"{"candidates":[{"content":{"parts":[
            {"thought":true,"text":"Compare."},
            {"text":"Result."}
        ]}}]}"#,
            )
            .unwrap();
        assert!(matches!(chunks.as_slice(), [
            StreamChunk::Reasoning { content, details: None },
            StreamChunk::Delta { content: reply },
        ] if content == "Compare." && reply == "Result."));
    }

    /// A thought signature is kept with the function call it came on, or
    /// with the text part it came on once the response's text is whole, for
    /// the provider and model the request went to.
    #[test]
    fn streamed_thought_signatures_are_kept_with_their_parts() {
        let mut stream = GeminiStream {
            origin: Some(
                ProviderConfig::new("key", "gemini-test", "http://localhost")
                    .with_provider_id("house")
                    .reasoning_origin(ADAPTER, "gemini-test"),
            ),
            ..GeminiStream::default()
        };
        let mut chunks = stream
            .parse_event(
                r#"{"candidates":[{"content":{"role":"model","parts":[
                    {"text":"First part.","thoughtSignature":"sig-first"},
                    {"functionCall":{"id":"fc_1","name":"read","args":{}},"thoughtSignature":"sig-call"}
                ]}}]}"#,
            )
            .unwrap();
        chunks.extend(
            stream
                .parse_event(
                    r#"{"candidates":[{"content":{"role":"model","parts":[
                        {"text":"Last "},
                        {"text":"part."},
                        {"text":"","thoughtSignature":"sig-last"}
                    ]}}]}"#,
                )
                .unwrap(),
        );
        chunks.extend(stream.take_signed_text());
        let kept: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::NativeReasoning(kept) => Some(kept),
                _ => None,
            })
            .collect();
        let expected = |item| NativeReasoning {
            format: NativeReasoningFormat::GoogleGenerateContent,
            provider: "house".into(),
            model: "gemini-test".into(),
            item,
        };
        assert_eq!(
            kept,
            [
                &expected(serde_json::json!({"thoughtSignature": "sig-call", "call_id": "fc_1"})),
                &expected(serde_json::json!({
                    "thoughtSignature": "sig-first", "text": "First part.", "text_from_end": 21
                })),
                &expected(serde_json::json!({
                    "thoughtSignature": "sig-last", "text": "", "text_from_end": 0
                })),
            ]
        );
    }

    /// Signed text parts go back as the parts they came as, each with its
    /// own text and signature, wherever the response's text stands in the
    /// message: alone, or at the end of a reply that began in earlier
    /// rounds. Text that no longer holds them goes back whole with the last
    /// signature.
    #[test]
    fn signed_text_goes_back_as_the_parts_it_came_as() {
        let signed = |signature: &str, text: &str, from_end: usize| NativeReasoning {
            format: NativeReasoningFormat::GoogleGenerateContent,
            provider: "house".into(),
            model: "gemini-test".into(),
            item: serde_json::json!({
                "thoughtSignature": signature, "text": text, "text_from_end": from_end
            }),
        };
        let two_parts = vec![
            signed("sig-first", "First part.", 21),
            signed("sig-last", "Last part.", 10),
        ];
        let provider = GoogleProvider::from_config(
            ProviderConfig::new("key", "gemini-test", "http://localhost").with_provider_id("house"),
        );
        let parts = |text: &str, kept: Vec<NativeReasoning>| {
            let reply = ChatMessage::new(Role::Assistant, text).with_reasoning(kept);
            serde_json::to_value(provider.wire_contents(&[&reply], "gemini-test")).unwrap()[0]
                ["parts"]
                .clone()
        };

        assert_eq!(
            parts("First part.Last part.", two_parts.clone()),
            serde_json::json!([
                {"text": "First part.", "thoughtSignature": "sig-first"},
                {"text": "Last part.", "thoughtSignature": "sig-last"},
            ])
        );
        assert_eq!(
            parts("Looked it up. First part.Last part.", two_parts.clone()),
            serde_json::json!([
                {"text": "Looked it up. "},
                {"text": "First part.", "thoughtSignature": "sig-first"},
                {"text": "Last part.", "thoughtSignature": "sig-last"},
            ])
        );
        assert_eq!(
            parts("Looked it up. Last part.", vec![signed("sig-last", "", 0)]),
            serde_json::json!([
                {"text": "Looked it up. Last part."},
                {"text": "", "thoughtSignature": "sig-last"},
            ])
        );
        assert_eq!(
            parts("Rewritten.", two_parts),
            serde_json::json!([{"text": "Rewritten.", "thoughtSignature": "sig-last"}])
        );
    }

    /// A streamed reply whose text parts each carried a signature goes back
    /// on the next request as those same parts, each with its signature,
    /// ahead of which the stream keeps them.
    #[tokio::test]
    async fn a_streamed_reply_goes_back_as_its_signed_parts() {
        let frame = r#"{"modelVersion":"served","candidates":[{"content":{"role":"model","parts":[
            {"text":"First part.","thoughtSignature":"sig-first"},
            {"text":"Last part.","thoughtSignature":"sig-last"}
        ]},"finishReason":"STOP"}]}"#
            .replace('\n', "");
        let server = crate::test_support::serve_sse_once(format!("data: {frame}\n\n"));
        let provider = GoogleProvider::from_config(
            ProviderConfig::new("key", "gemini-test", server.base_url()).with_provider_id("house"),
        );
        let chunks: Vec<StreamChunk> = provider
            .stream(CompletionRequest {
                effort: None,
                messages: vec![ChatMessage::new(Role::User, "Go")],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .collect()
            .await;
        drop(server);

        let done = chunks
            .iter()
            .position(|chunk| matches!(chunk, StreamChunk::Done { .. }))
            .expect("the stream completes");
        assert!(chunks[..done].iter().any(|chunk| matches!(chunk,
            StreamChunk::ProviderResponseWitness(w) if w.model.as_deref() == Some("served"))));
        let mut text = String::new();
        let mut kept = Vec::new();
        for chunk in &chunks[..done] {
            match chunk {
                StreamChunk::Delta { content } => text.push_str(content),
                StreamChunk::NativeReasoning(item) => kept.push(item.clone()),
                _ => {}
            }
        }
        let reply = ChatMessage::new(Role::Assistant, text).with_reasoning(kept);
        let wire = serde_json::to_value(provider.wire_contents(&[&reply], "gemini-test")).unwrap();
        assert_eq!(
            wire[0]["parts"],
            serde_json::json!([
                {"text": "First part.", "thoughtSignature": "sig-first"},
                {"text": "Last part.", "thoughtSignature": "sig-last"},
            ])
        );
    }

    /// The image a tool result carries goes inside its function response as
    /// inline data, for a model that reads images; for one that reads none
    /// the response carries the result's text alone.
    #[test]
    fn a_tool_result_image_goes_inside_the_function_response() {
        use crate::test_support::{RESULT_IMAGE, tool_result_image_body};
        let read = tool_result_image_body(GoogleProvider::from_config, true);
        let response = read["contents"]
            .as_array()
            .expect("contents")
            .iter()
            .flat_map(|content| content["parts"].as_array().cloned().unwrap_or_default())
            .find_map(|part| part.get("functionResponse").cloned())
            .expect("the call's response");
        assert_eq!(
            response["parts"],
            serde_json::json!([{ "inlineData": { "mimeType": "image/png", "data": RESULT_IMAGE } }])
        );
        assert!(response["response"]["result"].is_string());
        let unread = tool_result_image_body(GoogleProvider::from_config, false);
        assert!(!unread.to_string().contains(RESULT_IMAGE));
    }

    /// Reasoning a step supplied opens the model's turn as a thought part
    /// where the model accepts supplied reasoning, in the request the
    /// inspector shows; otherwise the turn goes as it would with none.
    #[test]
    fn supplied_reasoning_opens_the_reply_as_a_thought_part_where_accepted() {
        use crate::test_support::{SUPPLIED, supplied_reasoning_body};
        let accepted = supplied_reasoning_body(GoogleProvider::from_config, true);
        assert_eq!(
            accepted["contents"][1]["parts"],
            serde_json::json!([
                { "text": SUPPLIED, "thought": true },
                { "text": "Yes." },
            ])
        );
        let refused = supplied_reasoning_body(GoogleProvider::from_config, false);
        assert_eq!(
            refused["contents"][1]["parts"],
            serde_json::json!([{ "text": "Yes." }])
        );
        assert!(!refused.to_string().contains(SUPPLIED));
    }

    #[test]
    fn repeated_ids_keep_each_signature_and_response_on_its_call() {
        let config =
            ProviderConfig::new("key", "gemini-test", "http://localhost").with_provider_id("house");
        let mut stream = GeminiStream {
            origin: Some(config.reasoning_origin(ADAPTER, "gemini-test")),
            ..GeminiStream::default()
        };
        let mut calls = Vec::new();
        let mut signatures = Vec::new();
        for signature in ["first", "second"] {
            let frame = serde_json::json!({"candidates":[{"content":{"role":"model","parts":[
                {"functionCall":{"id":"same","name":"read","args":{}},"thoughtSignature":signature}
            ]}}]});
            for chunk in stream.parse_event(&frame.to_string()).unwrap() {
                match chunk {
                    StreamChunk::ToolUse {
                        call_id,
                        name,
                        arguments,
                    } => calls.push(ToolCall {
                        call_id,
                        name,
                        arguments,
                    }),
                    StreamChunk::NativeReasoning(kept) => signatures.push(kept),
                    _ => {}
                }
            }
        }
        let results = calls
            .iter()
            .map(|call| swage_core::ToolResult {
                call_id: call.call_id.clone(),
                content: "text".into(),
                is_error: false,
            })
            .collect::<Vec<_>>();
        let round =
            swage_core::build_tool_round_messages_with_reasoning(&calls, &results, "", &signatures);
        let provider = GoogleProvider::from_config(config);
        let wire =
            serde_json::to_value(provider.wire_contents(&[&round[0], &round[1]], "gemini-test"))
                .unwrap();
        let sent = &wire[0]["parts"];
        assert_ne!(sent[0]["functionCall"]["id"], sent[1]["functionCall"]["id"]);
        for (i, signature) in ["first", "second"].iter().enumerate() {
            assert_eq!(sent[i]["thoughtSignature"], *signature);
            assert_eq!(
                sent[i]["functionCall"]["id"],
                wire[1]["parts"][i]["functionResponse"]["id"]
            );
        }
    }

    /// Kept signatures go back on the parts they came on: the call's on its
    /// function call and the text's on its text; another provider's, another
    /// model's or a model set to have none sent back, none.
    #[test]
    fn thought_signatures_go_back_on_their_parts() {
        let signature = |provider: &str, model: &str, item| NativeReasoning {
            format: NativeReasoningFormat::GoogleGenerateContent,
            provider: provider.into(),
            model: model.into(),
            item,
        };
        let round = swage_core::build_tool_round_messages_with_reasoning(
            &[ToolCall {
                call_id: "fc_1".into(),
                name: "read".into(),
                arguments: serde_json::json!({}),
            }],
            &[swage_core::ToolResult {
                call_id: "fc_1".into(),
                content: "text".into(),
                is_error: false,
            }],
            "",
            &[
                signature(
                    "house",
                    "gemini-test",
                    serde_json::json!({"thoughtSignature": "sig-call", "call_id": "fc_1"}),
                ),
                signature(
                    "mirror",
                    "gemini-test",
                    serde_json::json!({"thoughtSignature": "sig-mirror", "call_id": "fc_1"}),
                ),
            ],
        );
        let reply = ChatMessage::new(Role::Assistant, "Done.").with_reasoning(vec![signature(
            "house",
            "gemini-test",
            serde_json::json!({"thoughtSignature": "sig-text", "text": "Done.", "text_from_end": 5}),
        )]);
        let messages = [&round[0], &round[1], &reply];
        let provider = |id: &str, replay| {
            GoogleProvider::from_config(
                ProviderConfig::new("key", "gemini-test", "http://localhost")
                    .with_provider_id(id)
                    .with_reasoning_replay(replay),
            )
        };

        let wire =
            serde_json::to_value(provider("house", None).wire_contents(&messages, "gemini-test"))
                .unwrap();
        assert_eq!(wire[0]["parts"][0]["thoughtSignature"], "sig-call");
        assert_eq!(wire[0]["parts"][0]["functionCall"]["name"], "read");
        assert!(wire[1]["parts"][0].get("thoughtSignature").is_none());
        assert_eq!(wire[2]["parts"][0]["text"], "Done.");
        assert_eq!(wire[2]["parts"][0]["thoughtSignature"], "sig-text");

        for (id, replay, model) in [
            ("house", None, "gemini-other"),
            ("elsewhere", None, "gemini-test"),
            ("house", Some(ReasoningReplay::Off), "gemini-test"),
        ] {
            let wire =
                serde_json::to_value(provider(id, replay).wire_contents(&messages, model)).unwrap();
            assert!(
                !wire.to_string().contains("thoughtSignature"),
                "{id} {model}"
            );
        }
    }

    #[test]
    fn parse_stream_event_reports_malformed_payload() {
        let error = GeminiStream::default()
            .parse_event("{not-json")
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to parse Gemini SSE payload")
        );
    }

    // --- Wire format deserialisation ---

    #[test]
    fn deserialise_generate_content_response() {
        let json = r#"{
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{"text": "Hi"}]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 5,
                "candidatesTokenCount": 2
            }
        }"#;
        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        assert_eq!(response.candidates.len(), 1);
        assert_eq!(
            response.candidates[0].content.as_ref().unwrap().parts[0]
                .text
                .as_deref(),
            Some("Hi"),
        );
        assert_eq!(response.usage_metadata.unwrap().prompt_token_count, Some(5));
    }

    #[test]
    fn deserialise_function_call_response() {
        let json = r#"{
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{
                        "functionCall": {
                            "name": "search",
                            "args": {"query": "rust"}
                        }
                    }]
                },
                "finishReason": "STOP"
            }]
        }"#;
        let response: GenerateContentResponse = serde_json::from_str(json).unwrap();
        let fc = &response.candidates[0].content.as_ref().unwrap().parts[0]
            .function_call
            .as_ref()
            .unwrap();
        assert_eq!(fc.name, "search");
        assert_eq!(fc.args["query"], "rust");
    }

    // --- Model ID ---

    #[test]
    fn model_id_returns_configured_model() {
        let provider = GoogleProvider::from_config(ProviderConfig::new(
            "key",
            "gemini-1.5-pro",
            "https://example.com",
        ));
        assert_eq!(provider.model_id(), "gemini-1.5-pro");
    }

    // --- Keyless operation ---

    #[test]
    fn keyless_request_has_no_credential() {
        let provider = GoogleProvider::from_config(ProviderConfig::keyless(
            "gemini-pro",
            "https://localhost:8080",
        ));
        let request = provider
            .http_request(
                "gemini-pro",
                false,
                &GenerateContentRequest {
                    contents: Vec::new(),
                    system_instruction: None,
                    generation_config: None,
                    tools: Vec::new(),
                },
            )
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.url().query(), None);
        assert!(!request.headers().contains_key("x-goog-api-key"));
    }
}
