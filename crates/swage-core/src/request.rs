//! Request and response types for LLM completions.
//!
//! Two complementary APIs coexist here:
//! - `LlmRequest`/`LlmResponse` with builder pattern and streaming, kept for
//!   legacy provider entry points.
//! - `CompletionRequest`/`CompletionResponse` and
//!   `ToolCompletionRequest`/`ToolCompletionResponse` — lower-level types
//!   used by active gateway and provider paths.

use serde::{Deserialize, Serialize};

pub use swage_protocol::provider::{
    FinishReason, ProviderContentBlockWitness, ProviderResponseWitness, TokenCount, TokenUsage,
};

use crate::message::ChatMessage;
use crate::tool::{ToolCall, ToolDefinition};

// ---------------------------------------------------------------------------
// LLM request / response (primary API)
// ---------------------------------------------------------------------------

/// Request to an LLM provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub system_prompt: Option<String>,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f32>,
    pub stream: bool,
    /// Tool definitions available to the model. Empty vec means no tools.
    pub tools: Vec<ToolDefinition>,
}

impl LlmRequest {
    /// Start building an LlmRequest with defaults (stream=true, max_tokens=4096).
    pub fn builder(model: impl Into<String>) -> LlmRequestBuilder {
        LlmRequestBuilder {
            model: model.into(),
            messages: Vec::new(),
            system_prompt: None,
            max_tokens: Some(4096),
            temperature: None,
            stream: true,
            tools: Vec::new(),
        }
    }
}

/// Builder for `LlmRequest`.
pub struct LlmRequestBuilder {
    model: String,
    messages: Vec<ChatMessage>,
    system_prompt: Option<String>,
    max_tokens: Option<u32>,
    temperature: Option<f32>,
    stream: bool,
    tools: Vec<ToolDefinition>,
}

impl LlmRequestBuilder {
    pub fn messages(mut self, messages: Vec<ChatMessage>) -> Self {
        self.messages = messages;
        self
    }

    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    pub fn max_tokens(mut self, n: u32) -> Self {
        self.max_tokens = Some(n);
        self
    }

    pub fn temperature(mut self, t: f32) -> Self {
        self.temperature = Some(t);
        self
    }

    pub fn stream(mut self, s: bool) -> Self {
        self.stream = s;
        self
    }

    pub fn tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    pub fn build(self) -> LlmRequest {
        LlmRequest {
            model: self.model,
            messages: self.messages,
            system_prompt: self.system_prompt,
            max_tokens: self.max_tokens,
            temperature: self.temperature,
            stream: self.stream,
            tools: self.tools,
        }
    }
}

/// Complete response from an LLM provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmResponse {
    pub message: ChatMessage,
    pub usage: TokenUsage,
    pub model: String,
}

/// Whether an attempt's request may have left for its endpoint, shared by
/// the transport sending it and whoever reads the attempt's stream. The
/// transport marks it as it puts the request on a connection to its
/// endpoint, and a reader giving the stream up stops it. Whichever is first
/// settles it: a request marked may have left, and one stopped is not sent.
/// So a reader never waits on a chunk still on its way to know which.
#[derive(Clone, Default)]
pub struct RequestDeparture(std::sync::Arc<std::sync::atomic::AtomicU8>);

impl RequestDeparture {
    const HELD: u8 = 0;
    const LEFT: u8 = 1;
    const STOPPED: u8 = 2;

    /// Settle a request still held as `to`, and give what it settled as.
    fn settle(&self, to: u8) -> u8 {
        use std::sync::atomic::Ordering::SeqCst;
        match self.0.compare_exchange(Self::HELD, to, SeqCst, SeqCst) {
            Ok(_) => to,
            Err(settled) => settled,
        }
    }

    /// The request is about to leave. `false` where its reader has given it
    /// up: it is not to be sent then.
    pub fn mark(&self) -> bool {
        self.settle(Self::LEFT) == Self::LEFT
    }

    /// Give the request up, so that it does not leave from here on. `true`
    /// where it may have left already.
    pub fn stop(&self) -> bool {
        self.settle(Self::STOPPED) == Self::LEFT
    }

    /// Whether the request may have left.
    pub fn may_have_left(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst) == Self::LEFT
    }
}

impl std::fmt::Debug for RequestDeparture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RequestDeparture")
            .field(&self.may_have_left())
            .finish()
    }
}

/// Two departures are alike when they say the same of their requests.
impl PartialEq for RequestDeparture {
    fn eq(&self, other: &Self) -> bool {
        self.may_have_left() == other.may_have_left()
    }
}

impl Serialize for RequestDeparture {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(self.may_have_left())
    }
}

impl<'de> Deserialize<'de> for RequestDeparture {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let departure = Self::default();
        if bool::deserialize(deserializer)? {
            departure.mark();
        }
        Ok(departure)
    }
}

/// A chunk from a streaming LLM response.
///
/// A stream only adds. Each chunk gives its reader something more, and none
/// withdraws, moves or relabels what an earlier chunk gave: text sent as
/// `Delta` is the reply's text, in the order it was sent, and reasoning sent
/// as `Reasoning` is reasoning. Every reader of a stream is built on that:
/// the reply is shown as it arrives and its secrets are masked across
/// fragments, the turn's record takes each chunk as it comes, and the retry
/// and failover wrappers commit an attempt once output has reached the
/// caller, because it cannot be taken back.
///
/// So an adapter settles what a piece of output is before it sends it.
/// Where it cannot tell yet, it holds that piece back until it can, as a
/// fragment that may be the start of a tag is held, and sends on everything
/// the question does not touch. What it has sent stands, whatever the
/// provider sends afterwards: later evidence changes how the adapter reads
/// the rest of the stream, never what the stream has already said.
///
/// Reply text held back that way is still what the model said, and a reader
/// that stops reading before the stream ends would lose it. So the adapter
/// says what it holds, in `HeldReplyText`. That chunk gives nothing: the
/// text in it is not shown and commits no attempt, and the stream may
/// restate it or let it go. [`ReportedHeldText`] is how a reader follows
/// it.
/// Where one of a reply's calls stands among them, which its index does not
/// tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderedCall {
    /// The index that `ToolPreparing` and `ToolUseAt` give the call.
    pub index: u64,
    /// No two calls share a place, and one left free is for a call to come.
    pub place: u64,
    /// Empty if still unknown.
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StreamChunk {
    /// A piece of the assistant's response text.
    Delta { content: String },
    /// The reply text the adapter is holding back at this point, while it
    /// settles what the text is: all of it, in place of whatever the stream
    /// last said it held, and empty once nothing is held. It is text the
    /// provider has sent that would follow everything given as `Delta`, and
    /// it is the reply's unless the stream goes on to say otherwise.
    ///
    /// An adapter sends one each time what it holds changes. Text it
    /// settles as the reply's goes out as a `Delta` and needs no chunk of
    /// this kind beside it: a `Delta` that carries text ends what was held
    /// before it, so the same text is never both held and given, and an
    /// adapter still holding something after one says so again. Text it
    /// settles as anything else, as a tag that opens reasoning is, is let
    /// go with an empty one. It owes none before its terminal chunk: by
    /// then it has settled everything it held.
    ///
    /// A reader keeps only the latest and uses it at one moment: when it
    /// stops reading before the terminal chunk, what is held then ends the
    /// partial reply it keeps. It never shows held text, which may yet turn
    /// out not to be the reply's, and never counts it as output received.
    /// A reader that reaches the terminal chunk has no use for it.
    ///
    /// A retry or failover wrapper passes one on as it comes, before its
    /// attempt commits and without committing it, and where it gives up on
    /// an attempt whose held text it passed on, it sends an empty one, so
    /// that nothing of a discarded attempt is kept as the reply.
    HeldReplyText { content: String },
    /// Provider reasoning side-channel content.
    ///
    /// This is not visible assistant text and must not be merged into the
    /// response transcript unless a caller explicitly opts into reasoning
    /// replay.
    Reasoning {
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<serde_json::Value>,
    },
    /// Reasoning as the provider returned it, to be sent back to the same
    /// model on later requests. It is never shown as response text; the
    /// adapter that produced it is the one that sends it back.
    NativeReasoning(crate::message::NativeReasoning),
    /// Tokens the provider has reported for the request. A stream may send
    /// several. Apply each with [`TokenUsage::add`] in order so a retracted
    /// count starts afresh while other counts continue to accumulate.
    /// They come before the terminal chunk (`Done`, `Error` or
    /// `ProviderFailure`, `ProviderAnomaly`, `ProviderClientUnavailable`, `ProviderCallStopped`
    /// or `ProviderRedirected`), which ends the caller's read. An adapter may send
    /// them as the provider reports them or only at the end, and a retry or
    /// failover wrapper holds them until its attempt commits, so a caller
    /// that stops reading early may not have every count reported.
    Usage(TokenUsage),
    /// The relay named this provider as answering the current attempt.
    /// It may repeat the name on several frames of a single response.
    Upstream(String),
    /// Redacted response metadata retained for audit and diagnosis.
    ProviderResponseWitness(ProviderResponseWitness),
    /// The reply has been refused or cut short, or has failed. Stop admitting
    /// calls now, while continuing to read the provider's words, usage and
    /// outcome. It is no answer of its own: an attempt that gave nothing else
    /// can still be tried again, and a wrapper holds this until it commits.
    ToolCallsClosed,
    /// Stream complete — no more chunks will follow.
    Done {
        /// Reason the model stopped, if the provider reported one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_reason: Option<FinishReason>,
    },
    /// The durable state of an actual provider stream attempt.
    ProviderAttempt(swage_protocol::client::context::ProviderAttemptRecord),
    /// The provider-visible request the current attempt sent, from an
    /// adapter that prepares its body as the attempt starts and so cannot
    /// state it through `provider_request_snapshot`. The attempt's record
    /// takes it as its request.
    ProviderRequestSent {
        request: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        destination: Option<swage_protocol::client::context::ProviderAttemptDestination>,
    },
    /// The current attempt's request never reached its endpoint — its
    /// address did not resolve, the endpoint refused the connection, or
    /// the call ended before it was sent — so the attempt's record settles
    /// as not sent. The failure itself follows as its own chunk.
    ProviderRequestNotSent,
    /// The endpoint refused the request last sent. With `resending`, the
    /// stream goes on to correct it: what follows is told of the request
    /// that replaces it, whose departure this is, so that a reader stopping
    /// here knows whether it left. Otherwise this is why the replacement
    /// itself was refused, ahead of the first refusal, which the stream
    /// then ends on.
    ProviderRequestRefused {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resending: Option<RequestDeparture>,
    },
    /// The current attempt's request is ready and has not left: a wrapper
    /// may still be deciding on it, or its connection be opening. The
    /// transport marks the [`RequestDeparture`] as the request leaves, so a
    /// caller that stops the stream reads there, without waiting on a
    /// later chunk, whether the attempt may have sent anything.
    ProviderRequestHeld(RequestDeparture),
    /// A provider retry is waiting before the next attempt.
    ProviderRetryStarted {
        /// 1-indexed retry attempt number.
        attempt: u32,
        /// Maximum configured retry attempts.
        max_retries: u32,
        /// Provider or model label available at the retry boundary.
        provider: String,
        /// Wait duration before the next attempt starts.
        wait_ms: u64,
    },
    /// A provider retry wait has settled and streaming is resuming or failing.
    ProviderRetrySettled {
        /// 1-indexed retry attempt number.
        attempt: u32,
        /// Maximum configured retry attempts.
        max_retries: u32,
        /// Provider or model label available at the retry boundary.
        provider: String,
        /// Whether a later attempt produced a usable stream.
        success: bool,
    },
    /// A failure whose cause the adapter knows. Keep the same decision
    /// about retries as for a whole reply, even through stream wrappers.
    ProviderFailure(crate::ProviderError),
    /// A provider-side error terminated the stream without a known cause.
    Error { message: String },
    /// This machine could not construct the client. No request was sent.
    ProviderClientUnavailable { message: String },
    /// What the install stands around its provider calls stopped this one,
    /// with the reason in `message`. Like a client that could not be made,
    /// it ends the completion where it is: the same call would be stopped
    /// again, and another provider's endpoint is not this one's substitute.
    ProviderCallStopped {
        message: String,
        #[serde(default = "default_call_was_sent")]
        sent: bool,
    },
    /// A wrapped request reached the endpoint and received a redirect.
    /// The redirect ends this call without retry or failover.
    ProviderRedirected { message: String },
    /// A completed provider response contained no usable model output.
    ProviderAnomaly { message: String },
    /// The provider has named a call whose arguments are still arriving.
    /// A name can identify an earlier call holding up completed calls.
    /// This progress cannot start the proposed call or commit an attempt.
    ToolPreparing {
        index: u32,
        name: Option<String>,
        arguments: String,
    },
    /// A complete call with the index of its ToolPreparing fragments.
    /// Block indexes can include text and reasoning. When the call overtook
    /// unfinished calls, earlier lists all preceding tools in source order
    /// with their provider indexes and names (empty if still unknown).
    /// Otherwise it is empty and this call fills the next gap like ToolUse.
    ToolUseAt {
        index: u64,
        earlier: Vec<(u64, String)>,
        call: ToolCall,
    },
    /// The order of the reply's calls so far, sent where it is not that of
    /// their indexes or is no longer what it was. It can change as the
    /// provider says where a call stands, and each replaces the one before.
    /// An index that it leaves out has turned out to be no call of its own.
    ToolOrder { calls: Vec<OrderedCall> },
    /// A complete call in order. Any preview uses its zero-based tool
    /// position, as in Chat Completions.
    ToolUse {
        /// Provider-assigned call ID; correlates with the ToolResult returned
        /// to the model.
        call_id: String,
        name: String,
        arguments: serde_json::Value,
    },
}

impl StreamChunk {
    /// A reply cut short, or one that failed, does not authorise any more of
    /// its calls to start. Adapters that hold back the last word for
    /// accounting signal this early with [`Self::ToolCallsClosed`].
    pub fn cuts_off_tool_calls(&self) -> bool {
        match self {
            Self::ToolCallsClosed => true,
            Self::Done {
                finish_reason: Some(reason),
            } => reason.cuts_off_tool_calls(),
            _ => self.fails_reply(),
        }
    }

    /// Whether this ends the reply as a failure, whatever came before it.
    pub fn fails_reply(&self) -> bool {
        matches!(
            self,
            Self::Error { .. }
                | Self::ProviderFailure(_)
                | Self::ProviderAnomaly { .. }
                | Self::ProviderClientUnavailable { .. }
                | Self::ProviderCallStopped { .. }
                | Self::ProviderRedirected { .. }
        )
    }
}

/// The reply text a stream last said it holds, as one reader of the stream
/// follows it: what that reader would lose by stopping where it is.
///
/// Give it every chunk the reader takes, in order. A reader that stops
/// before the stream's terminal chunk ends the partial reply it keeps with
/// [`text`](Self::text); a wrapper that gives up on an attempt sends on what
/// [`let_go`](Self::let_go) returns.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReportedHeldText(String);

impl ReportedHeldText {
    /// Take in `chunk`, which the reader has just been given.
    ///
    /// The match is exhaustive so that a new chunk kind says whether it
    /// changes what is held.
    pub fn follow(&mut self, chunk: &StreamChunk) {
        match chunk {
            StreamChunk::HeldReplyText { content } => self.0.clone_from(content),
            // What was held is in this text or has been let go, and what
            // is held after it is said again. A `Delta` with no text in it
            // settles nothing.
            StreamChunk::Delta { content } => {
                if !content.is_empty() {
                    self.0.clear();
                }
            }
            StreamChunk::Reasoning { .. }
            | StreamChunk::NativeReasoning(_)
            | StreamChunk::Usage(_)
            | StreamChunk::Upstream(_)
            | StreamChunk::ProviderResponseWitness(_)
            | StreamChunk::Done { .. }
            | StreamChunk::ProviderAttempt(_)
            | StreamChunk::ProviderRequestSent { .. }
            | StreamChunk::ProviderRequestNotSent
            | StreamChunk::ProviderRequestRefused { .. }
            | StreamChunk::ProviderRequestHeld(_)
            | StreamChunk::ProviderRetryStarted { .. }
            | StreamChunk::ProviderRetrySettled { .. }
            | StreamChunk::Error { .. }
            | StreamChunk::ProviderFailure(_)
            | StreamChunk::ProviderClientUnavailable { .. }
            | StreamChunk::ProviderCallStopped { .. }
            | StreamChunk::ProviderRedirected { .. }
            | StreamChunk::ProviderAnomaly { .. }
            | StreamChunk::ToolCallsClosed
            | StreamChunk::ToolPreparing { .. }
            | StreamChunk::ToolUseAt { .. }
            | StreamChunk::ToolOrder { .. }
            | StreamChunk::ToolUse { .. } => {}
        }
    }

    /// The text held where the reader now stands; empty when none is.
    pub fn text(&self) -> &str {
        &self.0
    }

    /// Forget what is held, returning the chunk that tells a reader further
    /// on the same; `None` where nothing was held, so that reader was told
    /// of nothing.
    pub fn let_go(&mut self) -> Option<StreamChunk> {
        if self.0.is_empty() {
            return None;
        }
        self.0.clear();
        Some(StreamChunk::HeldReplyText {
            content: String::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// Completion request / response (lower-level API)
// ---------------------------------------------------------------------------

fn default_call_was_sent() -> bool {
    true
}

/// A completion request sent to an LLM provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionRequest {
    /// Conversation messages forming the prompt.
    pub messages: Vec<ChatMessage>,
    /// Model identifier (provider-specific). When `None`, the provider's
    /// default model is used.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The resolved effort for this request: the control the adapter sends,
    /// already reconciled with the model's declared capability. Adapters
    /// express `control` and never re-interpret `requested`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<crate::ResolvedEffort>,
    /// Maximum number of tokens to generate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Sampling temperature (0.0–2.0 typical).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Sequences that cause the model to stop generating.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    /// Arbitrary provider-specific metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// Tool definitions available to the model during streaming or text turns.
    ///
    /// Empty means the provider should make a plain text request with no
    /// function-calling schema attached.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_definitions: Vec<serde_json::Value>,
}

/// A completion response from an LLM provider.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionResponse {
    /// Generated text content.
    pub content: String,
    /// Totals the provider reported for this response, if any. These can
    /// repeat counts already observed while the request was in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// Reason the model stopped generating.
    pub finish_reason: FinishReason,
    /// The provider's own explanation for stopping, including any reported
    /// blocking categories. Absent when the provider gives no explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_stop_reason: Option<String>,
    /// Estimated cost in USD, if the provider reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// The model that answered, as named by the layer that sent the
    /// request; absent when nothing below the caller said. A caller behind
    /// failover reads the serving model here rather than the chain's first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The upstream provider a relaying endpoint named as having answered;
    /// absent where the endpoint names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
}

/// A completion request that includes tool definitions for function calling.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCompletionRequest {
    /// Conversation messages forming the prompt.
    pub messages: Vec<ChatMessage>,
    /// Model identifier (provider-specific).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Maximum number of tokens to generate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    /// Sampling temperature.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Sequences that cause the model to stop generating.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    /// Arbitrary provider-specific metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    /// JSON Schema definitions for tools the model may invoke.
    pub tool_definitions: Vec<serde_json::Value>,
}

/// A completion response that may include tool call requests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCompletionResponse {
    /// Generated text content (may be empty when the model only issues tool calls).
    pub content: String,
    /// Totals the provider reported for this response, if any. These can
    /// repeat counts already observed while the request was in flight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// Reason the model stopped generating.
    pub finish_reason: FinishReason,
    /// Estimated cost in USD, if the provider reports it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost: Option<f64>,
    /// Tool calls requested by the model.
    pub tool_calls: Vec<ToolCall>,
    /// The model that answered, as named by the layer that sent the
    /// request; absent when nothing below the caller said. A caller behind
    /// failover reads the serving model here rather than the chain's first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The upstream provider a relaying endpoint named as having answered;
    /// absent where the endpoint names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream: Option<String>,
}

/// Why a reply asked to summarise a conversation cannot stand in for it.
///
/// A reply cut at its output limit stops mid-account, and nothing in it says
/// so; a refusal's or a content filter's words read as a summary and say
/// nothing of the conversation; an empty reply carries nothing. Each reason
/// is a whole clause, so the same words serve a record and an agent told it
/// has no summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UnusableSummary {
    #[error("the summary reached its output limit and was cut short")]
    Cut,
    #[error("the summarising provider refused to write the summary")]
    Refused,
    #[error("the summarising provider's content filter stopped the summary")]
    Filtered,
    #[error("the summarising provider returned an empty summary")]
    Empty,
}

impl UnusableSummary {
    /// Judge a summary reply by how it ended and what it holds: `None` when
    /// it can stand in for the conversation it summarises.
    pub fn of(finish_reason: &FinishReason, content: &str) -> Option<Self> {
        match finish_reason {
            FinishReason::Length => Some(Self::Cut),
            FinishReason::Refusal => Some(Self::Refused),
            FinishReason::ContentFilter => Some(Self::Filtered),
            _ if content.trim().is_empty() => Some(Self::Empty),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{ContentPart, Role};

    // -- LlmRequest builder ---------------------------------------------------

    #[test]
    fn builder_defaults() {
        // Default builder must set stream=true and max_tokens=4096.
        let req = LlmRequest::builder("gpt-4o").build();
        assert_eq!(req.model, "gpt-4o");
        assert!(req.stream);
        assert_eq!(req.max_tokens, Some(4096));
        assert!(req.messages.is_empty());
        assert!(req.system_prompt.is_none());
        assert!(req.temperature.is_none());
    }

    #[test]
    fn builder_setters() {
        let msg = ChatMessage::new(Role::User, "hi");
        let req = LlmRequest::builder("claude-3")
            .messages(vec![msg.clone()])
            .system_prompt("be helpful")
            .max_tokens(512)
            .temperature(0.7)
            .stream(false)
            .build();

        assert_eq!(req.messages, vec![msg]);
        assert_eq!(req.system_prompt, Some("be helpful".into()));
        assert_eq!(req.max_tokens, Some(512));
        assert!((req.temperature.unwrap() - 0.7).abs() < 1e-6);
        assert!(!req.stream);
    }

    #[test]
    fn llm_request_serde_round_trip() {
        let req = LlmRequest::builder("model-x")
            .system_prompt("think")
            .build();
        let json = serde_json::to_string(&req).unwrap();
        let decoded: LlmRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, decoded);
    }

    #[test]
    fn token_usage_serde_round_trip() {
        let usage = TokenUsage::new(10, 20);
        let json = serde_json::to_string(&usage).unwrap();
        let decoded: TokenUsage = serde_json::from_str(&json).unwrap();
        assert_eq!(usage, decoded);
    }

    #[test]
    fn stream_chunk_serde_round_trip() {
        let chunks = vec![
            StreamChunk::Delta {
                content: "hello".into(),
            },
            StreamChunk::Reasoning {
                content: "private chain".into(),
                details: Some(serde_json::json!([{"type": "summary"}])),
            },
            StreamChunk::HeldReplyText {
                content: "<thi".into(),
            },
            StreamChunk::Usage(TokenUsage::new(5, 3)),
            StreamChunk::Done {
                finish_reason: None,
            },
            StreamChunk::Error {
                message: "oops".into(),
            },
        ];
        for chunk in chunks {
            let json = serde_json::to_string(&chunk).unwrap();
            let decoded: StreamChunk = serde_json::from_str(&json).unwrap();
            assert_eq!(chunk, decoded);
        }
    }

    fn held(content: &str) -> StreamChunk {
        StreamChunk::HeldReplyText {
            content: content.into(),
        }
    }

    /// Each report of held text takes the place of the one before, and a
    /// `Delta` that carries text ends it: text is never both held and given.
    #[test]
    fn held_text_is_the_latest_reported_until_reply_text_follows() {
        let mut reported = ReportedHeldText::default();
        assert_eq!(reported.text(), "");

        reported.follow(&held("<t"));
        reported.follow(&held("<thi"));
        reported.follow(&StreamChunk::Reasoning {
            content: "weighing".into(),
            details: None,
        });
        reported.follow(&StreamChunk::Delta {
            content: String::new(),
        });
        assert_eq!(reported.text(), "<thi");

        reported.follow(&StreamChunk::Delta {
            content: "<this".into(),
        });
        assert_eq!(reported.text(), "");

        reported.follow(&held("<think>"));
        reported.follow(&held(""));
        assert_eq!(reported.text(), "");
    }

    /// Letting held text go yields the chunk that tells the next reader so,
    /// once, and nothing where that reader was told of none.
    #[test]
    fn letting_held_text_go_tells_the_next_reader_once() {
        let mut reported = ReportedHeldText::default();
        assert_eq!(reported.let_go(), None);

        reported.follow(&held("<thi"));
        assert_eq!(reported.let_go(), Some(held("")));
        assert_eq!(reported.text(), "");
        assert_eq!(reported.let_go(), None);
    }

    #[test]
    fn stream_chunk_done_with_finish_reason_roundtrips() {
        let chunk = StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        };
        let json = serde_json::to_string(&chunk).unwrap();
        let decoded: StreamChunk = serde_json::from_str(&json).unwrap();
        assert_eq!(chunk, decoded);
    }

    #[test]
    fn llm_request_tools_defaults_to_empty() {
        // tools must default to an empty vec — backward compatible with callers
        // that don't supply tool definitions.
        let req = LlmRequest::builder("claude-3").build();
        assert!(req.tools.is_empty());
    }

    #[test]
    fn llm_request_tools_builder_method() {
        let tool = ToolDefinition {
            name: "bash".into(),
            description: "Run a shell command".into(),
            input_schema: serde_json::json!({ "type": "object" }),
        };
        let req = LlmRequest::builder("claude-3").tools(vec![tool]).build();
        assert_eq!(req.tools.len(), 1);
        assert_eq!(req.tools[0].name, "bash");
    }

    #[test]
    fn llm_request_with_tools_serde_round_trip() {
        let tool = ToolDefinition {
            name: "read_file".into(),
            description: "Read a file".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } }
            }),
        };
        let req = LlmRequest::builder("model-x").tools(vec![tool]).build();
        let json = serde_json::to_string(&req).unwrap();
        // tools field must appear in the serialised form when non-empty
        assert!(json.contains("read_file"));
        let decoded: LlmRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, decoded);
    }

    #[test]
    fn stream_chunk_tool_use_serde_round_trip() {
        // Provider emits ToolUse when the model decides to call a tool.
        let chunk = StreamChunk::ToolUse {
            call_id: "call_abc123".into(),
            name: "bash".into(),
            arguments: serde_json::json!({ "command": "echo hello" }),
        };
        let json = serde_json::to_string(&chunk).unwrap();
        let decoded: StreamChunk = serde_json::from_str(&json).unwrap();
        assert_eq!(chunk, decoded);
    }

    // -- CompletionRequest ----------------------------------------------------

    #[test]
    fn completion_request_roundtrips_through_json() {
        let request = CompletionRequest {
            effort: None,
            messages: vec![ChatMessage::new_parts(
                Role::User,
                vec![ContentPart::Text {
                    text: "Hello".into(),
                }],
            )],
            model: Some("gpt-4".into()),
            max_tokens: Some(1024),
            temperature: Some(0.7),
            stop_sequences: Some(vec!["STOP".into()]),
            metadata: Some(serde_json::json!({"stream": true})),
            tool_definitions: vec![],
        };

        let json = serde_json::to_string(&request).unwrap();
        let restored: CompletionRequest = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.messages.len(), 1);
        assert_eq!(restored.model, Some("gpt-4".into()));
        assert_eq!(restored.max_tokens, Some(1024));
    }

    #[test]
    fn completion_request_with_all_none_fields() {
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

        let json = serde_json::to_string(&request).unwrap();
        assert!(!json.contains("model"));
        assert!(!json.contains("max_tokens"));

        let restored: CompletionRequest = serde_json::from_str(&json).unwrap();
        assert!(restored.model.is_none());
    }

    // -- CompletionResponse ---------------------------------------------------

    #[test]
    fn completion_response_roundtrips_through_json() {
        let response = CompletionResponse {
            content: "Hello back!".into(),
            usage: Some(TokenUsage::new(10, 5)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: Some(0.001),
            model: None,
            upstream: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        let restored: CompletionResponse = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.content, "Hello back!");
        assert_eq!(restored.usage, response.usage);
        assert_eq!(restored.finish_reason, FinishReason::Stop);
        assert_eq!(restored.cost, Some(0.001));
    }

    #[test]
    fn completion_response_without_cost() {
        let response = CompletionResponse {
            content: "answer".into(),
            usage: Some(TokenUsage::new(1, 1)),
            finish_reason: FinishReason::Length,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        assert!(!json.contains("cost"));
    }

    // -- ToolCompletionRequest ------------------------------------------------

    #[test]
    fn tool_completion_request_roundtrips_through_json() {
        let request = ToolCompletionRequest {
            messages: vec![ChatMessage::new_parts(
                Role::User,
                vec![ContentPart::Text {
                    text: "What's the weather?".into(),
                }],
            )],
            model: Some("gpt-4".into()),
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![serde_json::json!({
                "name": "get_weather",
                "description": "Get weather for a location",
                "parameters": {
                    "type": "object",
                    "properties": { "location": { "type": "string" } }
                }
            })],
        };

        let json = serde_json::to_string(&request).unwrap();
        let restored: ToolCompletionRequest = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.tool_definitions.len(), 1);
        assert_eq!(restored.messages.len(), 1);
    }

    // -- ToolCompletionResponse -----------------------------------------------

    #[test]
    fn tool_completion_response_roundtrips_through_json() {
        let response = ToolCompletionResponse {
            content: String::new(),
            usage: Some(TokenUsage::new(50, 20)),
            finish_reason: FinishReason::ToolUse,
            cost: None,
            tool_calls: vec![ToolCall {
                call_id: "call_abc".into(),
                name: "get_weather".into(),
                arguments: serde_json::json!({"location": "London"}),
            }],
            model: None,
            upstream: None,
        };

        let json = serde_json::to_string(&response).unwrap();
        let restored: ToolCompletionResponse = serde_json::from_str(&json).unwrap();

        assert_eq!(restored.tool_calls.len(), 1);
        assert_eq!(restored.tool_calls[0].name, "get_weather");
        assert_eq!(restored.finish_reason, FinishReason::ToolUse);
    }

    // -- FinishReason ---------------------------------------------------------

    #[test]
    fn finish_reason_all_variants_roundtrip() {
        let variants = [
            FinishReason::Stop,
            FinishReason::Length,
            FinishReason::ToolUse,
            FinishReason::ContentFilter,
            FinishReason::Unknown,
        ];

        for reason in &variants {
            let json = serde_json::to_string(reason).unwrap();
            let restored: FinishReason = serde_json::from_str(&json).unwrap();
            assert_eq!(*reason, restored);
        }
    }

    #[test]
    fn finish_reason_serialises_snake_case() {
        assert_eq!(
            serde_json::to_string(&FinishReason::ToolUse).unwrap(),
            "\"tool_use\""
        );
        assert_eq!(
            serde_json::to_string(&FinishReason::ContentFilter).unwrap(),
            "\"content_filter\""
        );
    }
}
