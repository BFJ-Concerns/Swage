use std::borrow::Cow;
use std::{future::Future, pin::Pin};

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use swage_config::MaskedString;
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, EffortCapability, NativeReasoning,
    NativeReasoningFormat, ProviderAttemptDestination, ProviderError, ReasoningReplay, StreamChunk,
    TokenUsage, ToolCall, ToolCompletionRequest, ToolCompletionResponse,
};
use swage_protocol::client::settings::InstructionLayout;

use crate::corrections::Corrections;

/// Before a normal finish an empty string is indistinguishable from
/// the opening fragment of a call. Only an explicit object is complete.
pub(crate) fn complete_object(id: &str, name: &str, json: &str) -> Option<ToolCall> {
    if id.trim().is_empty() || name.trim().is_empty() {
        return None;
    }
    let arguments = settled_arguments(json)?.ok()?;
    Some(ToolCall {
        call_id: id.to_owned(),
        name: name.to_owned(),
        arguments,
    })
}

/// Streamed arguments that nothing further can change: a whole object, or
/// text that went wrong and that no later fragment can mend. `None` while
/// they may only be unfinished. Read at a closing brace alone, so that long
/// arguments are not parsed again for every fragment; what goes wrong before
/// one is [`ArgumentReader`]'s to notice.
pub(crate) fn settled_arguments(json: &str) -> Option<serde_json::Result<serde_json::Value>> {
    if !json.trim_end().ends_with('}') {
        return None;
    }
    match serde_json::from_str(json) {
        Err(error) if error.is_eof() => None,
        read => Some(read),
    }
}

/// Follows one call's arguments as their fragments arrive, reading each byte
/// once however long they grow.
pub(crate) struct ArgumentReader {
    parser: actson::JsonParser<actson::feeder::PushJsonFeeder>,
    /// The text has parted from JSON, and there is nothing more to follow.
    lost: bool,
}

impl Default for ArgumentReader {
    fn default() -> Self {
        Self {
            parser: actson::JsonParser::new(Default::default()),
            lost: false,
        }
    }
}

impl ArgumentReader {
    /// Read the next `fragment`, with which the arguments are `so_far`.
    /// Gives what is wrong with them as soon as no later fragment could make
    /// them valid. Text that may only be unfinished gives nothing.
    pub fn read(&mut self, fragment: &str, so_far: &str) -> Option<serde_json::Error> {
        if self.lost || !self.departs_from_json(fragment) {
            return None;
        }
        self.lost = true;
        // The whole text is judged by what will read the finished arguments,
        // so the two can't disagree over a call that would have been valid.
        serde_json::from_str::<serde::de::IgnoredAny>(so_far)
            .err()
            .filter(|error| !error.is_eof())
    }

    fn departs_from_json(&mut self, fragment: &str) -> bool {
        let mut rest = fragment.as_bytes();
        while !rest.is_empty() {
            let taken = self.parser.feeder.push_bytes(rest);
            rest = &rest[taken..];
            loop {
                match self.parser.next_event() {
                    Ok(Some(actson::JsonEvent::NeedMoreInput) | None) => break,
                    Ok(Some(_)) => {}
                    Err(_) => return true,
                }
            }
        }
        false
    }
}

/// A call can be complete before the provider closes its output block.
/// Keep the identity and argument fragments together by block index.
#[derive(Default)]
pub(crate) struct PendingCall {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
}

/// State of one tool call block in a streamed reply.
pub(crate) enum BlockSlot {
    Pending(PendingCall),
    Emitted(ToolCall),
}

/// Only tool blocks occupy reply positions. A closed slot keeps the
/// emitted call so later confirmations can be checked and duplicates
/// cannot repeat it. Distinct slots may have the same call id.
#[derive(Default)]
pub(crate) struct ToolBlocks(std::collections::BTreeMap<u64, BlockSlot>);

impl ToolBlocks {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, index: u64) -> Option<&BlockSlot> {
        self.0.get(&index)
    }

    pub fn slot_identity(&self, index: u64) -> Option<(&str, &str)> {
        match self.0.get(&index)? {
            BlockSlot::Pending(call) => Some((call.call_id.as_str(), call.name.as_str())),
            BlockSlot::Emitted(call) => Some((call.call_id.as_str(), call.name.as_str())),
        }
    }

    pub fn pending_indices(&self) -> Vec<u64> {
        self.0
            .iter()
            .filter_map(|(&index, slot)| matches!(slot, BlockSlot::Pending(_)).then_some(index))
            .collect()
    }

    pub fn all_identities(&self) -> impl Iterator<Item = (u64, &str, &str)> {
        self.0.iter().map(|(&index, slot)| match slot {
            BlockSlot::Pending(call) => (index, call.call_id.as_str(), call.name.as_str()),
            BlockSlot::Emitted(call) => (index, call.call_id.as_str(), call.name.as_str()),
        })
    }

    pub fn emitted(&self, index: u64) -> Option<&ToolCall> {
        match self.0.get(&index) {
            Some(BlockSlot::Emitted(call)) => Some(call),
            _ => None,
        }
    }

    pub fn pending(&mut self, index: u64) -> Option<&mut PendingCall> {
        match self
            .0
            .entry(index)
            .or_insert_with(|| BlockSlot::Pending(PendingCall::default()))
        {
            BlockSlot::Pending(call) => Some(call),
            BlockSlot::Emitted(_) => None,
        }
    }

    pub fn ready(&mut self, index: u64) -> Option<StreamChunk> {
        let BlockSlot::Pending(pending) = self.0.get(&index)? else {
            return None;
        };
        let call = complete_object(&pending.call_id, &pending.name, &pending.arguments)?;
        Some(self.finished(index, call))
    }

    pub fn finished(&mut self, index: u64, call: ToolCall) -> StreamChunk {
        self.0.insert(index, BlockSlot::Emitted(call.clone()));
        let earlier = if self
            .0
            .range(..index)
            .any(|(_, slot)| matches!(slot, BlockSlot::Pending(_)))
        {
            self.0
                .range(..index)
                .map(|(&index, slot)| {
                    (
                        index,
                        match slot {
                            BlockSlot::Pending(p) => p.name.clone(),
                            BlockSlot::Emitted(_) => String::new(),
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        StreamChunk::ToolUseAt {
            index,
            earlier,
            call,
        }
    }
}

/// Whether a stream chunk commits the current provider attempt because response
/// content the user could observe has escaped the reliability wrappers.
///
/// Forwarding before commitment is a separate decision: progress can escape
/// immediately, while accounting must wait. Keep this match exhaustive so
/// every new chunk kind must make the commitment decision deliberately.
pub(crate) fn contains_user_visible_content(chunk: &StreamChunk) -> bool {
    match chunk {
        StreamChunk::Delta { content } => !content.trim().is_empty(),
        StreamChunk::Reasoning { .. }
        | StreamChunk::ToolUseAt { .. }
        | StreamChunk::ToolUse { .. } => true,
        // The end of an attempt's calls. One that gave no call, and nothing
        // else, has told the caller nothing yet.
        StreamChunk::ToolCallsClosed => false,
        // Held back and never shown: an attempt that fails holding it is
        // tried again, and the wrapper lets the text go.
        StreamChunk::HeldReplyText { .. } | StreamChunk::ToolPreparing { .. } => false,
        // Kept for sending back, never shown, so it commits nothing.
        StreamChunk::NativeReasoning(_)
        | StreamChunk::Upstream(_)
        | StreamChunk::Usage(_)
        | StreamChunk::ProviderResponseWitness(_)
        | StreamChunk::Done { .. }
        | StreamChunk::ProviderRetryStarted { .. }
        | StreamChunk::ProviderRetrySettled { .. }
        | StreamChunk::ProviderAttempt(_)
        | StreamChunk::ProviderRequestSent { .. }
        | StreamChunk::ProviderRequestNotSent
        | StreamChunk::ProviderRequestRefused { .. }
        | StreamChunk::ProviderRequestHeld(_)
        | StreamChunk::Error { .. }
        | StreamChunk::ProviderAnomaly { .. }
        | StreamChunk::ProviderFailure(_)
        | StreamChunk::ProviderClientUnavailable { .. }
        | StreamChunk::ProviderRedirected { .. }
        | StreamChunk::ProviderCallStopped { .. } => false,
    }
}

/// `text` with every occurrence of `key` replaced by `REDACTED`, so an
/// endpoint's words that echo the key they were sent keep none of it,
/// whether or not the key is still one the gateway masks.
pub(crate) fn without_key(text: &str, key: Option<&str>) -> String {
    match key.filter(|key| !key.is_empty()) {
        Some(key) => text.replace(key, "REDACTED"),
        None => text.to_owned(),
    }
}

/// Mask a key echoed in a failure without losing the HTTP status.
pub(crate) fn mask_failure(chunk: &mut StreamChunk, key: Option<&str>) {
    match chunk {
        StreamChunk::Error { message }
        | StreamChunk::ProviderFailure(
            ProviderError::HttpError { body: message, .. }
            | ProviderError::NotConnected(message)
            | ProviderError::AfterRedirect(message),
        ) => {
            *message = without_key(message, key);
        }
        _ => {}
    }
}

/// The position of the first provider configured for `model`, or `None`
/// where none is. What a request naming a model no provider is configured
/// for is answered by is each caller's own to say.
pub(crate) fn provider_for_model(
    providers: &[std::sync::Arc<dyn LlmProvider>],
    model: &str,
) -> Option<usize> {
    providers
        .iter()
        .position(|provider| provider.model_id() == model)
}

/// The route id an attempt is recorded under when it was opened by the
/// provider in `slot` of a chain: the slot alone for a provider that routes
/// nothing itself (`direct`), else the slot ahead of its own route. The slot
/// is the provider's configured position, not its place in any try order.
pub(crate) fn chain_route_id(slot: usize, inner: &str) -> String {
    if inner == "direct" {
        slot.to_string()
    } else {
        format!("{slot}/{inner}")
    }
}

/// Whether a stream chunk may reach the caller before the current provider
/// attempt commits.
///
/// Content and live progress are useful immediately. Usage and completion are
/// accounting for an attempt that may still be discarded, so they must wait.
/// Keep this match exhaustive so every new chunk kind must make the forwarding
/// decision deliberately.
pub(crate) fn may_forward_before_attempt_commits(chunk: &StreamChunk) -> bool {
    match chunk {
        // Text with something in it commits the attempt as it arrives. Text
        // of whitespace alone waits with the attempt: one that fails is tried
        // again, and its whitespace must not lead the next attempt's reply.
        StreamChunk::Delta { content } => !content.trim().is_empty(),
        StreamChunk::Reasoning { .. }
        | StreamChunk::ToolPreparing { .. }
        | StreamChunk::ToolUseAt { .. }
        | StreamChunk::ToolUse { .. }
        | StreamChunk::ProviderRetryStarted { .. }
        | StreamChunk::ProviderRetrySettled { .. }
        | StreamChunk::ProviderAttempt(_)
        | StreamChunk::ProviderRequestSent { .. }
        | StreamChunk::ProviderRequestNotSent
        | StreamChunk::ProviderRequestRefused { .. }
        | StreamChunk::ProviderRequestHeld(_)
        | StreamChunk::ProviderResponseWitness(_) => true,
        // A caller that stops before the attempt commits keeps the text it
        // holds, so the caller is told of it as it changes. A wrapper that
        // gives up on the attempt takes it back: `ReportedHeldText::let_go`.
        StreamChunk::HeldReplyText { .. } => true,
        // Held with the attempt's accounting: an attempt that is discarded
        // takes its reasoning with it, so none is sent back for output the
        // caller never received. Closing the queue waits too, or a discarded
        // attempt would keep the next one's calls from starting.
        StreamChunk::NativeReasoning(_)
        | StreamChunk::ToolCallsClosed
        | StreamChunk::Upstream(_)
        | StreamChunk::Usage(_)
        | StreamChunk::Done { .. }
        | StreamChunk::Error { .. }
        | StreamChunk::ProviderAnomaly { .. }
        | StreamChunk::ProviderFailure(_)
        | StreamChunk::ProviderClientUnavailable { .. }
        | StreamChunk::ProviderRedirected { .. }
        | StreamChunk::ProviderCallStopped { .. } => false,
    }
}

/// Abort a spawned forwarder instead of detaching it when its stream is gone.
struct AbortTaskOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortTaskOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Tracks whether a streamed response carried model output, so an adapter can
/// refuse a stream that ends — or completes — without any.
///
/// A body that is not the adapter's protocol (an HTML page, another
/// protocol's event stream) parses to no events and never completes; a
/// completion with no reply text, reasoning or tool call carries no output.
/// Either is a provider failure unless an explicit finish cause names an
/// output limit, a content filter or a refusal, which must reach the caller
/// unchanged.
#[derive(Default)]
pub(crate) struct ModelOutputWitness {
    pub(crate) saw_output: bool,
    pub(crate) sent_tool_calls: bool,
    /// The stream delivered a completion with model output or a cause for
    /// having none.
    pub(crate) completed: bool,
}

impl ModelOutputWitness {
    /// Whether the calls still waiting lose their place on `chunk`. A
    /// failure before any call has no queue to close, and the request may yet
    /// be corrected and sent again.
    pub(crate) fn closes_queue(&self, chunk: &StreamChunk) -> bool {
        chunk.cuts_off_tool_calls() && (self.sent_tool_calls || !chunk.fails_reply())
    }

    /// Record `chunk`, returning it to forward, or `None` when it is a
    /// completion without model output that names no cause for having none:
    /// an output limit, a content filter or a refusal.
    pub(crate) fn observe(&mut self, chunk: StreamChunk) -> Option<StreamChunk> {
        self.saw_output |= contains_user_visible_content(&chunk);
        match &chunk {
            StreamChunk::ToolUse { .. } | StreamChunk::ToolUseAt { .. } => {
                self.sent_tool_calls = true
            }
            StreamChunk::Done { .. } if chunk.cuts_off_tool_calls() => self.completed = true,
            StreamChunk::Done { .. } if !self.saw_output => return None,
            StreamChunk::Done { .. } => self.completed = true,
            _ => {}
        }
        Some(chunk)
    }

    /// The failure a stream that never completed settles with.
    pub(crate) fn anomaly(&self, protocol: &str) -> StreamChunk {
        stream_ended_early(protocol, self.saw_output)
    }

    /// The failure a whole reply that never completed settles with, for a
    /// caller that does not stream; `None` once it completed.
    pub(crate) fn failure(&self, protocol: &str) -> Option<ProviderError> {
        (!self.completed)
            .then(|| ProviderError::ProviderAnomaly(ended_early_message(protocol, self.saw_output)))
    }
}

/// The failure a stream settles with when it ends without its protocol's
/// closing signal: a reply cut off where model output had arrived, else an
/// endpoint that sent none.
pub(crate) fn stream_ended_early(protocol: &str, saw_output: bool) -> StreamChunk {
    StreamChunk::ProviderAnomaly {
        message: ended_early_message(protocol, saw_output),
    }
}

fn ended_early_message(protocol: &str, saw_output: bool) -> String {
    if saw_output {
        format!("the {protocol} stream ended before the reply finished; the reply was cut off")
    } else {
        format!(
            "the endpoint returned no {protocol} model output; \
             check that its URL and protocol serve this model"
        )
    }
}

/// What a forwarder's stream ends on when its task stopped on a panic, so the
/// caller reads a failure where the stream would otherwise just close and
/// look like a reply with nothing in it.
pub(crate) trait ForwarderFailure {
    fn forwarder_failed(message: String) -> Self;
}

impl ForwarderFailure for StreamChunk {
    fn forwarder_failed(message: String) -> Self {
        StreamChunk::Error { message }
    }
}

impl<T> ForwarderFailure for Result<T, ProviderError> {
    fn forwarder_failed(message: String) -> Self {
        Err(ProviderError::StreamError(message))
    }
}

/// The account a forwarder's stream ends on when its task panicked.
fn forwarder_panic_message(error: tokio::task::JoinError) -> String {
    let payload = error.into_panic();
    let detail = payload
        .downcast_ref::<&str>()
        .map(|text| (*text).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "no message".to_owned());
    format!("the provider call stopped on an internal error: {detail}")
}

/// Start a forwarding task when its returned stream is first polled.
///
/// The task belongs to the returned stream: dropping the stream aborts the
/// forwarder even when it is waiting for provider output or a retry timer.
/// The task runs under the completion attribution and the attempt of the
/// code that asked for the stream (`attribution::CallPurpose`), so a
/// provider it calls still records the turn it serves and a request it
/// sends still names the attempt it is sent for. A task that panics ends
/// the stream on a failure (`ForwarderFailure`) that says so.
pub(crate) fn spawn_stream_forwarder<T, F, Fut>(
    forwarder: F,
) -> Pin<Box<dyn Stream<Item = T> + Send>>
where
    T: ForwarderFailure + Send + 'static,
    F: FnOnce(tokio::sync::mpsc::UnboundedSender<T>) -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let purpose = crate::attribution::CallPurpose::current();
    // Dropping the stream withdraws every call made for it at once, before
    // the aborts reach the tasks beneath.
    let withdrawn = crate::withdrawal::child_of_current();
    let withdraw_on_drop = withdrawn.clone().drop_guard();
    let departing = crate::departure::Departing::current();
    let lazy_receiver = futures::stream::once(async move {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // OpenAI streams can have large futures. Pass a pointer through
        // the task-local scopes so their poll frames fit a worker stack.
        let stream = Box::pin(forwarder(tx));
        let mut task = Some(AbortTaskOnDrop(tokio::spawn(purpose.carried(
            crate::withdrawal::within(withdrawn, departing.carry(stream)),
        ))));
        futures::stream::poll_fn(move |cx| {
            let _ = &withdraw_on_drop;
            use std::task::Poll;
            if let Some(item) = std::task::ready!(rx.poll_recv(cx)) {
                return Poll::Ready(Some(item));
            }
            // The channel closed: the task has finished or is unwinding.
            // Wait for it to settle, so a panic is told and not lost.
            let Some(running) = task.as_mut() else {
                return Poll::Ready(None);
            };
            let settled = std::task::ready!(Pin::new(&mut running.0).poll(cx));
            task = None;
            Poll::Ready(match settled {
                Err(error) if error.is_panic() => {
                    Some(T::forwarder_failed(forwarder_panic_message(error)))
                }
                _ => None,
            })
        })
    });
    Box::pin(lazy_receiver.flatten())
}

// ---------------------------------------------------------------------------
// ProviderConfig
// ---------------------------------------------------------------------------

/// Resolved configuration for connecting to an LLM provider.
///
/// The API key is optional to support keyless local endpoints (e.g. Ollama
/// running on localhost). Remote providers populate it from a resolved
/// configuration before provider construction. Providers should not know where
/// a credential came from; that keeps secret access in the governed runtime
/// surface that can validate and audit it.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub api_key: Option<MaskedString>,
    pub model: String,
    pub base_url: String,
    provider_id: Option<String>,
    /// What stands around this provider's calls, where the install has
    /// placed something there.
    call_wrapper: Option<Arc<dyn crate::call_wrapper::CallWrapper>>,
    /// How far the model's earlier reasoning is sent back, as its
    /// configuration sets it; `None` leaves each adapter's default.
    reasoning_replay: Option<ReasoningReplay>,
    /// Whether the model takes reasoning a step supplied on an assistant
    /// message; where it does not, the adapter leaves it out.
    accepts_supplied_reasoning: bool,
    /// Whether the model reads images; where it does not, the images tool
    /// results carry are left out and the results reach it as text alone.
    reads_images: bool,
    /// Whether requests ask the model for short replies, as the model's
    /// configuration answers it.
    pub(crate) asks_for_short_replies: bool,
    /// Whether the endpoint switches reasoning on through its own
    /// `reasoning.enabled` field (OpenRouter), where the model names no
    /// switch field of its own.
    pub(crate) switches_reasoning_itself: bool,
    /// How a Chat Completions request asks its endpoint's prompt cache.
    pub(crate) chat_prompt_cache: ChatPromptCache,
    /// How Chat Completions sends this model its instructions.
    pub(crate) instruction_layout: InstructionLayout,
    /// What refusals over this connection have taught, shared with every
    /// adapter built for it.
    pub(crate) corrections: Corrections,
    /// The upstream provider a relay is asked to try first, by the name its
    /// replies give it.
    pub(crate) upstream: Option<String>,
    /// Whether the model may make several tool calls in one reply, over an
    /// API that is told either way.
    pub(crate) several_tool_calls: bool,
}

/// How a Chat Completions request asks its endpoint to cache the opening it
/// shares with the conversation's earlier requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChatPromptCache {
    /// Nothing is asked: the endpoint caches by itself or not at all, and
    /// a strict OpenAI-compatible server refuses a field it does not know.
    #[default]
    Automatic,
    /// The session's id is sent as `prompt_cache_key`, which OpenAI's own
    /// endpoint routes a conversation's requests to its cache by.
    SessionKey,
    /// Every model but Gemini, which caches a repeated prefix by itself, is
    /// sent `cache_control` breakpoints, which OpenRouter passes to the
    /// providers that cache only what a request marks (Anthropic, Alibaba)
    /// and makes OpenAI's own breakpoints; every model is sent the
    /// session's id as `prompt_cache_key`, which keeps a conversation's
    /// requests on the provider holding its cache.
    RoutedBreakpoints,
}

impl ChatPromptCache {
    /// What a Chat Completions endpoint speaking `protocol` at `base_url` is
    /// asked: breakpoints and the session key through OpenRouter, the
    /// session key at OpenAI's own endpoint, and nothing at any other.
    pub fn for_endpoint(protocol: &swage_config::Protocol, base_url: &str) -> Self {
        match protocol {
            swage_config::Protocol::OpenRouter => Self::RoutedBreakpoints,
            _ if url::Url::parse(base_url)
                .is_ok_and(|url| url.host_str() == Some("api.openai.com")) =>
            {
                Self::SessionKey
            }
            _ => Self::Automatic,
        }
    }
}

impl ProviderConfig {
    /// A configured environment source must supply a usable key. Never
    /// include the value, even when the OS could not decode it.
    pub fn environment_key(name: &str) -> Result<String, ProviderError> {
        let unavailable = |why: &str| ProviderError::KeyUnavailable {
            message: format!("Environment variable '{name}' {why}."),
            provider: None,
            model: None,
        };
        let key = std::env::var(name).map_err(|error| match error {
            std::env::VarError::NotPresent => unavailable("is not set"),
            std::env::VarError::NotUnicode(_) => unavailable("is not valid Unicode"),
        })?;
        if key.trim().is_empty() {
            return Err(unavailable("is empty"));
        }
        Ok(key)
    }

    /// Construct a config with an API key (remote providers).
    pub fn new(
        api_key: impl Into<String>,
        model: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Self {
        Self {
            api_key: Some(MaskedString::from(api_key.into())),
            model: model.into(),
            base_url: base_url.into(),
            provider_id: None,
            call_wrapper: None,
            reasoning_replay: None,
            accepts_supplied_reasoning: false,
            reads_images: false,
            asks_for_short_replies: false,
            switches_reasoning_itself: false,
            chat_prompt_cache: ChatPromptCache::Automatic,
            instruction_layout: InstructionLayout::Auto,
            corrections: Corrections::default(),
            upstream: None,
            several_tool_calls: false,
        }
    }

    /// Construct a config without an API key (local endpoints like Ollama).
    pub fn keyless(model: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            api_key: None,
            model: model.into(),
            base_url: base_url.into(),
            provider_id: None,
            call_wrapper: None,
            reasoning_replay: None,
            accepts_supplied_reasoning: false,
            reads_images: false,
            asks_for_short_replies: false,
            switches_reasoning_itself: false,
            chat_prompt_cache: ChatPromptCache::Automatic,
            instruction_layout: InstructionLayout::Auto,
            corrections: Corrections::default(),
            upstream: None,
            several_tool_calls: false,
        }
    }

    /// Name the configured provider in diagnostics for this connection.
    pub fn with_provider_id(mut self, provider_id: impl Into<String>) -> Self {
        self.provider_id = Some(provider_id.into());
        self
    }

    /// Stand `wrapper` around every request this configuration's adapter
    /// sends. Whoever builds adapters for an install sets it on each one,
    /// so that no provider of the install is reached round it.
    #[must_use]
    pub fn with_call_wrapper(
        mut self,
        wrapper: Option<Arc<dyn crate::call_wrapper::CallWrapper>>,
    ) -> Self {
        self.call_wrapper = wrapper;
        self
    }

    /// What stands around this provider's calls: what an adapter passes to
    /// [`crate::call_wrapper::send`] with each request.
    pub fn call_wrapper(&self) -> Option<&Arc<dyn crate::call_wrapper::CallWrapper>> {
        self.call_wrapper.as_ref()
    }

    pub(crate) fn provider_id_or<'a>(&'a self, adapter: &'a str) -> &'a str {
        self.provider_id.as_deref().unwrap_or(adapter)
    }

    /// Set how far the model's earlier reasoning is sent back to it, as the
    /// model's configuration sets it; `None` leaves the adapter's default.
    #[must_use]
    pub fn with_reasoning_replay(mut self, replay: Option<ReasoningReplay>) -> Self {
        self.reasoning_replay = replay;
        self
    }

    /// Set whether the model takes reasoning a step supplied, as the
    /// model's configuration answers it.
    #[must_use]
    pub fn with_supplied_reasoning(mut self, accepted: bool) -> Self {
        self.accepts_supplied_reasoning = accepted;
        self
    }

    /// Set whether the model reads images, as the model's configuration
    /// answers it.
    #[must_use]
    pub fn with_images_read(mut self, read: bool) -> Self {
        self.reads_images = read;
        self
    }

    /// Set whether requests ask the model for short replies, as the
    /// model's configuration answers it.
    #[must_use]
    pub fn with_short_replies(mut self, asked: bool) -> Self {
        self.asks_for_short_replies = asked;
        self
    }

    /// Set how a Chat Completions request asks its endpoint's prompt cache.
    #[must_use]
    pub fn with_chat_prompt_cache(mut self, cache: ChatPromptCache) -> Self {
        self.chat_prompt_cache = cache;
        self
    }

    /// Choose how this model receives instructions over Chat Completions.
    #[must_use]
    pub fn with_instruction_layout(mut self, layout: InstructionLayout) -> Self {
        self.instruction_layout = layout;
        self
    }

    /// Start with what `corrections` holds and add to it what this adapter
    /// learns: the handle every adapter for the same connection is given.
    #[must_use]
    pub fn with_corrections(mut self, corrections: Corrections) -> Self {
        self.corrections = corrections;
        self
    }

    /// Ask a relay to try `upstream` first, a provider named as its replies
    /// name it. Only OpenRouter's requests carry this.
    #[must_use]
    pub fn with_upstream(mut self, upstream: Option<String>) -> Self {
        self.upstream = upstream;
        self
    }

    /// Let the model make several tool calls in one reply. A turn runs one
    /// at a time and never sets it.
    #[must_use]
    pub fn with_several_tool_calls(mut self, let_it: bool) -> Self {
        self.several_tool_calls = let_it;
        self
    }

    /// Set whether the endpoint switches reasoning on through its own
    /// `reasoning.enabled` field, as OpenRouter's does.
    #[must_use]
    pub fn with_own_reasoning_switch(mut self, switches: bool) -> Self {
        self.switches_reasoning_itself = switches;
        self
    }

    /// `messages` as a request to this model may carry them: every tool
    /// round in the replay shape, reasoning a step supplied only where the
    /// model accepts supplied reasoning, images, attached or carried by tool
    /// results, only where the model reads images, and no mark of which
    /// user messages are delivered material, which says how a conversation
    /// is cut down and is nothing a provider takes. Each adapter sends what
    /// stays in its provider's own form.
    pub(crate) fn messages_for_model<'m>(
        &self,
        messages: &'m [ChatMessage],
    ) -> Cow<'m, [ChatMessage]> {
        match crate::transcript::tool_rounds_replayed(messages) {
            Cow::Borrowed(messages) => self.content_for_model(messages),
            Cow::Owned(messages) => Cow::Owned(self.content_for_model(&messages).into_owned()),
        }
    }

    fn content_for_model<'m>(&self, messages: &'m [ChatMessage]) -> Cow<'m, [ChatMessage]> {
        let drops_reasoning = !self.accepts_supplied_reasoning
            && messages
                .iter()
                .any(|message| message.supplied_reasoning().is_some());
        let drops_images = !self.reads_images && messages.iter().any(ChatMessage::carries_images);
        let drops_delivery = messages.iter().any(ChatMessage::is_delivered);
        if !drops_reasoning && !drops_images && !drops_delivery {
            return Cow::Borrowed(messages);
        }
        Cow::Owned(
            messages
                .iter()
                .map(|message| {
                    let message = message.clone().with_delivered(false);
                    let message = if drops_reasoning {
                        message.with_supplied_reasoning(None)
                    } else {
                        message
                    };
                    if drops_images {
                        message.without_images()
                    } else {
                        message
                    }
                })
                .collect(),
        )
    }

    /// Whether reasoning that must be asked for is asked for: a setting
    /// other than off asks; none leaves it to `by_default`, the adapter's
    /// knowledge of whether the model reasons in a form it can send back.
    pub(crate) fn asks_for_reasoning(&self, by_default: bool) -> bool {
        match self.reasoning_replay {
            Some(ReasoningReplay::Off) => false,
            Some(ReasoningReplay::ToolRounds | ReasoningReplay::EveryRequest) => true,
            None => by_default,
        }
    }

    /// Whether `kept` goes back on a request to `model`: the model is not
    /// set to have none sent, and `kept` is in `format` and came from this
    /// provider's `model`. Which turns' reasoning a request carries is the
    /// caller's to decide; this adapter sends what it is given of its own.
    pub(crate) fn sends_back(
        &self,
        kept: &NativeReasoning,
        format: NativeReasoningFormat,
        adapter: &str,
        model: &str,
    ) -> bool {
        self.reasoning_replay != Some(ReasoningReplay::Off)
            && kept.format == format
            && kept.provider == self.provider_id_or(adapter)
            && kept.model == model
    }

    /// Where reasoning a request to `model` returns comes from: this
    /// provider's `model`, to which alone it is sent back.
    pub(crate) fn reasoning_origin(&self, adapter: &str, model: &str) -> ReasoningOrigin {
        ReasoningOrigin {
            provider: self.provider_id_or(adapter).to_owned(),
            model: model.to_owned(),
        }
    }
}

/// The provider and model a stream's reasoning comes from, carried into the
/// task that reads the stream so that each item it keeps names them.
#[derive(Debug, Clone)]
pub(crate) struct ReasoningOrigin {
    provider: String,
    model: String,
}

impl ReasoningOrigin {
    pub(crate) fn provider_id(&self) -> &str {
        &self.provider
    }

    /// `item`, reasoning in `format`, kept to be sent back to its origin.
    pub(crate) fn keep(
        &self,
        format: NativeReasoningFormat,
        item: serde_json::Value,
    ) -> NativeReasoning {
        NativeReasoning {
            format,
            provider: self.provider.clone(),
            model: self.model.clone(),
            item,
        }
    }
}

impl
    TryFrom<(
        &swage_config::ProviderEndpointConfig,
        &swage_config::ModelEndpointConfig,
    )> for ProviderConfig
{
    type Error = ProviderError;

    /// Legacy conversion path for callers that have not moved credential
    /// resolution into the gateway yet.
    ///
    /// New gateway-owned provider construction resolves `api_key_secret_ref`
    /// through `SecretManager` and calls `ProviderConfig::new` or `keyless`.
    fn try_from(
        (provider, model): (
            &swage_config::ProviderEndpointConfig,
            &swage_config::ModelEndpointConfig,
        ),
    ) -> Result<Self, Self::Error> {
        let api_key_env =
            provider
                .api_key_env
                .as_deref()
                .ok_or_else(|| ProviderError::KeyUnavailable {
                    message: "No environment variable is configured for the key.".into(),
                    provider: Some(model.provider_id.clone()),
                    model: Some(model.model_id.clone()),
                })?;
        let api_key = Self::environment_key(api_key_env)?;

        Ok(Self {
            api_key: Some(api_key.into()),
            model: model.model_id.clone(),
            base_url: provider.request_base_url().to_owned(),
            provider_id: Some(model.provider_id.clone()),
            call_wrapper: None,
            reasoning_replay: model.declared_reasoning_replay(),
            accepts_supplied_reasoning: model.accepts_supplied_reasoning(&provider.protocol).answer,
            reads_images: model.reads_images(&provider.protocol).answer,
            asks_for_short_replies: model.asks_for_short_replies(provider).answer,
            switches_reasoning_itself: provider.protocol == swage_config::Protocol::OpenRouter,
            chat_prompt_cache: ChatPromptCache::for_endpoint(
                &provider.protocol,
                provider.request_base_url(),
            ),
            instruction_layout: model.capabilities.instruction_layout,
            corrections: Corrections::default(),
            upstream: None,
            several_tool_calls: false,
        })
    }
}

// ---------------------------------------------------------------------------
// Trait
// ---------------------------------------------------------------------------

/// Facts observed as a non-streamed provider call runs, including on failure.
#[derive(Debug)]
pub enum CallObservation {
    RequestSent {
        model: String,
        request: serde_json::Value,
    },
    /// The endpoint refused the request last sent. With `resending`, the
    /// call goes on to correct it: what follows is told of the request
    /// that replaces it, which has not left yet. Otherwise this is why the
    /// replacement itself failed, refused or never sent, where the call goes
    /// on to fail for the first refusal instead.
    Refused {
        message: String,
        resending: bool,
    },
    ResponseModel(String),
    /// A snapshot of this call’s totals, possibly repeated in the reply.
    Usage(TokenUsage),
    /// Reasoning a whole reply carried apart from its text, where the
    /// adapter reads it; a streamed reply sends its reasoning as chunks.
    Reasoning(String),
}

/// Receives observations in order, including each send if a call retries.
pub type CallReport<'a> = dyn Fn(CallObservation) + Send + Sync + 'a;

/// Abstraction over any LLM backend.
///
/// Four methods cover the full provider surface:
/// - `model_id` — identify which model this provider targets (synchronous)
/// - `complete` — one-shot text completion
/// - `complete_with_tools` — completion with tool definitions and tool call parsing
/// - `stream` — streaming completion returning a chunk stream
///
/// The trait is object-safe: all async methods return boxed futures (via
/// `async_trait`) and `stream` returns a boxed stream. Implementations must
/// be `Send + Sync` so they can be shared across async tasks.
#[async_trait]
pub trait LlmProvider: Send + Sync {
    /// The model identifier this provider is configured to use.
    fn model_id(&self) -> &str;

    /// The effort control the named model accepts through this provider,
    /// when the adapter knows it. The catalogue's own declaration for the
    /// model takes precedence; this is the adapter's account of the
    /// provider's documented control for models it recognises. `None`
    /// means the adapter cannot say, and resolution treats the model as
    /// having no control. Every decorating or forwarding impl delegates
    /// explicitly — a default method is invisible to a wrapper.
    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        let _ = model;
        None
    }

    /// The most output tokens one response from the named model may carry,
    /// when the adapter knows it: the provider's documented limit for models
    /// it recognises, or the limit the provider has stated for the model. The
    /// catalogue's own declaration for the model takes precedence; `None`
    /// means the adapter cannot say yet, and a request carrying no limit of
    /// its own then takes whatever the adapter sends for an unknown model.
    /// Every decorating or forwarding impl delegates
    /// explicitly — a default method is invisible to a wrapper.
    fn output_limit(&self, model: &str) -> Option<u32> {
        let _ = model;
        None
    }

    /// Configured identity of a concrete provider, separate from its adapter
    /// name. A wrapper around one provider forwards that provider's identity.
    fn configured_provider_id(&self) -> Option<&str> {
        None
    }

    /// Return the provider-visible request body for a completion request.
    ///
    /// Concrete providers override this with their exact wire conversion. The
    /// default keeps tests and unsupported providers debuggable without
    /// pretending to know a provider-specific protocol.
    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        serde_json::json!({
            "provider": "generic",
            "model_id": self.model_id(),
            "stream": stream,
            "body": request,
        })
    }

    /// Where a completion request would be sent, as an attempt's record
    /// states it: the address the adapter's own transport requests for
    /// `request`, which may turn on the request's model and on whether it
    /// streams.
    ///
    /// This is the one place an adapter states a destination. It is not also
    /// a key of `provider_request_snapshot`: that document's shape is the
    /// provider's own, so nothing reading a record can know its keys. `None`
    /// means the adapter cannot say, which is the default and the answer for
    /// an address that does not read as a URL. Every decorating or forwarding
    /// impl delegates explicitly — a default method is invisible to a wrapper.
    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        let _ = (request, stream);
        None
    }

    /// Whether a request handed to this provider can leave the gateway. A
    /// stand-in that answers every request with the reason it cannot send —
    /// a credential it refuses to send in plaintext, a model no adapter
    /// serves — sends nothing, and its attempts are recorded as not sent.
    /// Every decorating or forwarding impl delegates explicitly — a default
    /// method is invisible to a wrapper.
    fn sends_requests(&self, request: &CompletionRequest) -> bool {
        let _ = request;
        true
    }

    /// Count the tokens `request` occupies under this provider's own
    /// tokenizer, generating nothing.
    ///
    /// `Ok(None)` means the provider has no native counting operation — the
    /// honest default for a surface most vendors do not expose — and the
    /// caller falls back to its own estimate. Every decorating or forwarding
    /// impl (retry, failover, circuit breaker, the `Arc<dyn LlmProvider>`
    /// forwarder below, the builder's `ArcProvider`) must delegate
    /// explicitly: a default method is invisible to a wrapper, so an
    /// unforwarded operation silently reports `None` even when the wrapped
    /// provider counts natively.
    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        let _ = request;
        Ok(None)
    }

    /// Send a completion request and collect the full response.
    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError>;

    /// Send a completion request with tool definitions and collect a response
    /// that may include tool call requests.
    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError>;

    /// [`complete`](Self::complete), reporting through `report` what the
    /// call learns as it goes — the body it sent
    /// ([`CallObservation::RequestSent`]), the serving model and usage
    /// reported by the endpoint — so a caller keeps them even when
    /// the call then fails or is given up. An adapter reports each request
    /// as it leaves: a call that ends having reported none and with no reply
    /// is recorded as never sent. The default reports nothing. The
    /// `Arc<dyn LlmProvider>` forwarder and the builder's `ArcProvider` must
    /// delegate explicitly, as for `count_tokens`.
    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let _ = report;
        self.complete(request).await
    }

    /// [`complete_with_tools`](Self::complete_with_tools), reporting as
    /// [`complete_reporting`](Self::complete_reporting) does.
    async fn complete_with_tools_reporting(
        &self,
        request: ToolCompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        let _ = report;
        self.complete_with_tools(request).await
    }

    /// Send a completion request and return a stream of chunks for progressive
    /// rendering.
    fn stream(&self, request: CompletionRequest)
    -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>>;
}

// ---------------------------------------------------------------------------
// UnsupportedLlmProvider
// ---------------------------------------------------------------------------

/// LLM provider placeholder for configurations that must fail closed.
///
/// This preserves gateway startup for recoverable configuration workflows while
/// ensuring a broken provider/model link never falls through to a real backend.
pub struct UnsupportedLlmProvider {
    error: ProviderError,
    model_id: Option<String>,
}

impl UnsupportedLlmProvider {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            error: ProviderError::InvalidConfig {
                message: reason.into(),
            },
            model_id: None,
        }
    }

    /// Stand in for a configured model that sends nothing.
    pub fn for_model(reason: impl Into<String>, model_id: impl Into<String>) -> Self {
        Self::unavailable(
            ProviderError::InvalidConfig {
                message: reason.into(),
            },
            model_id,
        )
    }

    /// Preserve the local cause for calls with and without streaming.
    pub fn unavailable(error: ProviderError, model_id: impl Into<String>) -> Self {
        Self {
            error,
            model_id: Some(model_id.into()),
        }
    }
}

#[async_trait]
impl LlmProvider for UnsupportedLlmProvider {
    fn model_id(&self) -> &str {
        self.model_id.as_deref().unwrap_or("unavailable")
    }

    fn sends_requests(&self, _request: &CompletionRequest) -> bool {
        false
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        Err(self.error.clone())
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        Err(self.error.clone())
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        Box::pin(futures::stream::once(std::future::ready(
            match &self.error {
                ProviderError::InvalidConfig { message } => StreamChunk::Error {
                    message: message.clone(),
                },
                error => crate::http::failure_chunk(error.clone()),
            },
        )))
    }
}

// ---------------------------------------------------------------------------
// Blanket impl for Arc<dyn LlmProvider>
// ---------------------------------------------------------------------------

use std::sync::Arc;

/// Allows `Arc<dyn LlmProvider>` to be used anywhere `impl LlmProvider` is
/// expected (e.g. as an argument to `ProviderChainBuilder::provider()`).
///
/// This is useful when a provider is shared across threads (e.g. in tests
/// where you want to observe calls via a shared counter) and must also be
/// handed off to a builder that takes ownership.
#[async_trait]
impl LlmProvider for Arc<dyn LlmProvider> {
    fn model_id(&self) -> &str {
        (**self).model_id()
    }

    fn configured_provider_id(&self) -> Option<&str> {
        (**self).configured_provider_id()
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        (**self).effort_capability(model)
    }

    fn output_limit(&self, model: &str) -> Option<u32> {
        (**self).output_limit(model)
    }

    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        (**self).provider_request_snapshot(request, stream)
    }

    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        (**self).provider_request_destination(request, stream)
    }

    fn sends_requests(&self, request: &CompletionRequest) -> bool {
        (**self).sends_requests(request)
    }

    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        (**self).count_tokens(request).await
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        (**self).complete(request).await
    }

    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        (**self).complete_with_tools(request).await
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        (**self).complete_reporting(request, report).await
    }

    async fn complete_with_tools_reporting(
        &self,
        request: ToolCompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        (**self)
            .complete_with_tools_reporting(request, report)
            .await
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        (**self).stream(request)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// Every beginning of valid arguments may still be finished, wherever a
    /// fragment ends, and text that parts from them is known at the character
    /// that does it.
    #[test]
    fn arguments_are_lost_at_the_character_nothing_can_follow() {
        let whole =
            r#" {"path":"notes ]}\n\"é\ud83d\ude00","n":[-1.5e+3,0,{"a":null}, true],"o":{}} "#;
        let pages = format!("1{}", "0".repeat(400));
        for valid in [whole, "{}", &format!("{{\"n\":{pages}e-400}}")] {
            serde_json::from_str::<serde_json::Value>(valid).unwrap();
            let mut reader = ArgumentReader::default();
            for (at, next) in valid.char_indices() {
                let end = at + next.len_utf8();
                assert!(
                    reader.read(&valid[at..end], &valid[..end]).is_none(),
                    "{}",
                    &valid[..end]
                );
            }
        }
        for (start, wrong) in [
            (r#"{"page":"#, "]"),
            (r#"{"page":1"#, "]"),
            (r#"{"page""#, ","),
            (r#"{"#, "p"),
            (r#"{"page":1}"#, "{"),
            (r#"{"page":"a"#, "\n"),
            ("", "]"),
        ] {
            let mut reader = ArgumentReader::default();
            assert!(reader.read(start, start).is_none(), "{start}");
            let so_far = format!("{start}{wrong}");
            assert!(reader.read(wrong, &so_far).is_some(), "{so_far}");
        }
        // Long text is read in one piece as well as many.
        let long = format!("{{\"text\":\"{}\"]", "a".repeat(5000));
        assert!(ArgumentReader::default().read(&long, &long).is_some());
    }

    #[test]
    fn whitespace_delta_does_not_commit_the_attempt() {
        assert!(!contains_user_visible_content(&StreamChunk::Delta {
            content: " \n\t".into(),
        }));
    }

    /// A forwarder that stops on a panic ends its stream on a failure that
    /// carries the panic's words, where the stream would otherwise close and
    /// read as a reply with nothing in it.
    #[tokio::test]
    async fn a_forwarder_that_panics_ends_its_stream_on_a_failure() {
        let stream = spawn_stream_forwarder(
            |_tx: tokio::sync::mpsc::UnboundedSender<StreamChunk>| async {
                panic!("no certificate store")
            },
        );
        let chunks: Vec<StreamChunk> = stream.collect().await;
        assert!(
            matches!(chunks.as_slice(), [StreamChunk::Error { message }] if message.contains("no certificate store")),
            "{chunks:?}"
        );
    }

    /// A forwarder that ends on its own ends its stream with what it sent.
    #[tokio::test]
    async fn a_forwarder_that_returns_ends_its_stream_with_what_it_sent() {
        let stream = spawn_stream_forwarder(|tx| async move {
            let _ = tx.send(StreamChunk::Done {
                finish_reason: None,
            });
        });
        let chunks: Vec<StreamChunk> = stream.collect().await;
        assert!(
            matches!(chunks.as_slice(), [StreamChunk::Done { .. }]),
            "{chunks:?}"
        );
    }
    use futures::StreamExt;
    use swage_core::{
        ChatMessage, CompletionRequest, CompletionResponse, FinishReason, Role, ToolCall,
        ToolCompletionRequest, ToolCompletionResponse,
    };

    // -----------------------------------------------------------------------
    // MockProvider — minimal impl used to verify the trait compiles and works.
    // -----------------------------------------------------------------------

    struct MockProvider;

    #[async_trait]
    impl LlmProvider for MockProvider {
        fn model_id(&self) -> &str {
            "mock-model"
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            Ok(CompletionResponse {
                content: "mock response".into(),
                usage: Some(TokenUsage::new(10, 5)),
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
                upstream: None,
            })
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            Ok(ToolCompletionResponse {
                content: String::new(),
                usage: Some(TokenUsage::new(10, 5)),
                finish_reason: FinishReason::ToolUse,
                cost: None,
                tool_calls: vec![ToolCall {
                    call_id: "call_mock".into(),
                    name: "test_tool".into(),
                    arguments: serde_json::json!({}),
                }],
                model: None,
                upstream: None,
            })
        }

        fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            // Three delta chunks followed by Done — the standard stream shape.
            Box::pin(futures::stream::iter(vec![
                StreamChunk::Delta {
                    content: "chunk1".into(),
                },
                StreamChunk::Delta {
                    content: "chunk2".into(),
                },
                StreamChunk::Delta {
                    content: "chunk3".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]))
        }
    }

    #[test]
    fn provider_config_new() {
        let cfg = ProviderConfig::new("sk-test", "gpt-4o", "https://api.openai.com/v1");
        assert_eq!(cfg.api_key.as_deref(), Some("sk-test"));
        let debug = format!("{cfg:?}");
        assert!(debug.contains("[REDACTED]"));
        assert!(!debug.contains("sk-test"));
        assert_eq!(cfg.model, "gpt-4o");
        assert_eq!(cfg.base_url, "https://api.openai.com/v1");
    }

    #[test]
    fn provider_config_keyless_for_local_endpoints() {
        // Local providers like Ollama don't need an API key.
        let cfg = ProviderConfig::keyless("llama3", "http://localhost:11434");
        assert_eq!(cfg.api_key, None);
        assert_eq!(cfg.model, "llama3");
        assert_eq!(cfg.base_url, "http://localhost:11434");
    }

    #[test]
    fn provider_config_try_from_missing_env_var() {
        // Use a name that is extremely unlikely to be set.
        let provider = swage_config::ProviderEndpointConfig {
            adapter: None,
            display_name: None,
            protocol: swage_config::Protocol::Anthropic,
            api_key_secret_ref: None,
            api_key_env: Some("TEVIK_TEST_KEY_DEFINITELY_NOT_SET_XYZ".into()),
            base_url: None,
            command: None,
            state_dir: None,
            program_setup: false,
            worker_staleness_threshold_ms: None,
            plaintext_credentials: Default::default(),
            api: None,
        };
        let model = swage_config::ModelEndpointConfig {
            provider_id: "anthropic".into(),
            model_id: "claude".into(),
            aliases: Vec::new(),
            context_window: None,
            generation_preset: None,
            default_effort: None,
            capabilities: swage_config::ModelCapabilitiesConfig::default(),
            listed: Default::default(),
            checked: Default::default(),
            missing_from_listing: false,
            offered: true,
            from_listing: false,
            served_api: None,
        };

        // Safety: unsafe needed in edition 2024 for env mutation; only in tests.
        unsafe { std::env::remove_var("TEVIK_TEST_KEY_DEFINITELY_NOT_SET_XYZ") };

        let result = ProviderConfig::try_from((&provider, &model));
        assert!(result.is_err());
        assert!(matches!(
            result.unwrap_err(),
            ProviderError::KeyUnavailable { .. }
        ));
    }

    #[test]
    fn provider_config_try_from_resolves_env_var() {
        let provider = swage_config::ProviderEndpointConfig {
            adapter: None,
            display_name: None,
            protocol: swage_config::Protocol::Anthropic,
            api_key_secret_ref: None,
            api_key_env: Some("TEVIK_TEST_API_KEY_XYZ".into()),
            base_url: Some("http://127.0.0.1:11434/v1".into()),
            command: None,
            state_dir: None,
            program_setup: false,
            worker_staleness_threshold_ms: None,
            plaintext_credentials: Default::default(),
            api: None,
        };
        let model = swage_config::ModelEndpointConfig {
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet".into(),
            aliases: Vec::new(),
            context_window: None,
            generation_preset: None,
            default_effort: None,
            capabilities: swage_config::ModelCapabilitiesConfig::default(),
            listed: Default::default(),
            checked: Default::default(),
            missing_from_listing: false,
            offered: true,
            from_listing: false,
            served_api: None,
        };

        // Safety: unsafe needed in edition 2024 for env mutation; only in tests.
        unsafe { std::env::set_var("TEVIK_TEST_API_KEY_XYZ", "test-key-value") };

        let cfg = ProviderConfig::try_from((&provider, &model)).unwrap();
        assert_eq!(cfg.api_key.as_deref(), Some("test-key-value"));
        assert_eq!(cfg.model, "claude-sonnet");
        assert_eq!(cfg.base_url, "http://127.0.0.1:11434/v1");
        assert!(!cfg.asks_for_short_replies);

        // A missing Base URL is the address a turn's requests go to, and the
        // model is asked for short replies as its catalogue answer says.
        let openai = swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAiResponses,
            base_url: None,
            ..provider.clone()
        };
        let gpt = swage_config::ModelEndpointConfig {
            model_id: "gpt-5".into(),
            ..model.clone()
        };
        let cfg = ProviderConfig::try_from((&openai, &gpt)).unwrap();
        assert_eq!(cfg.base_url, openai.request_base_url());
        assert_eq!(
            cfg.asks_for_short_replies,
            gpt.asks_for_short_replies(&openai).answer
        );
        assert!(cfg.asks_for_short_replies);

        unsafe { std::env::remove_var("TEVIK_TEST_API_KEY_XYZ") };
    }

    #[tokio::test]
    async fn unsupported_provider_fails_closed() {
        let provider = UnsupportedLlmProvider::new("provider/model configuration is invalid");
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

        let error = provider.complete(request).await.unwrap_err();

        assert_eq!(provider.model_id(), "unavailable");
        assert!(matches!(
            error,
            ProviderError::InvalidConfig { message }
                if message == "provider/model configuration is invalid"
        ));
    }

    // -----------------------------------------------------------------------
    // New four-method trait tests
    // -----------------------------------------------------------------------

    #[test]
    fn mock_model_id_returns_configured_model() {
        let provider = MockProvider;
        assert_eq!(provider.model_id(), "mock-model");
    }

    #[tokio::test]
    async fn mock_complete_returns_completion_response() {
        use swage_core::{CompletionRequest, FinishReason};

        let provider = MockProvider;
        let request = CompletionRequest {
            effort: None,
            messages: vec![ChatMessage::new(Role::User, "hello")],
            model: None,
            max_tokens: Some(100),
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        };
        let response = provider.complete(request).await.unwrap();
        assert_eq!(response.content, "mock response");
        assert_eq!(response.usage, Some(TokenUsage::new(10, 5)));
        assert_eq!(response.finish_reason, FinishReason::Stop);
    }

    #[tokio::test]
    async fn mock_complete_with_tools_returns_tool_calls() {
        use swage_core::{FinishReason, ToolCompletionRequest};

        let provider = MockProvider;
        let request = ToolCompletionRequest {
            messages: vec![ChatMessage::new(Role::User, "use a tool")],
            model: None,
            max_tokens: Some(100),
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![serde_json::json!({
                "name": "test_tool",
                "description": "A test tool"
            })],
        };
        let response = provider.complete_with_tools(request).await.unwrap();
        assert_eq!(response.finish_reason, FinishReason::ToolUse);
        assert_eq!(response.tool_calls.len(), 1);
        assert_eq!(response.tool_calls[0].name, "test_tool");
    }

    #[tokio::test]
    async fn mock_stream_emits_deltas_then_done() {
        use swage_core::CompletionRequest;

        let provider = MockProvider;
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
        let chunks: Vec<StreamChunk> = provider.stream(request).collect().await;

        let deltas: Vec<&str> = chunks
            .iter()
            .filter_map(|c| {
                if let StreamChunk::Delta { content } = c {
                    Some(content.as_str())
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(deltas, ["chunk1", "chunk2", "chunk3"]);
        assert!(
            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
            "last chunk should be Done"
        );
    }

    /// The trait must be object-safe — verify it can be used as `dyn LlmProvider`.
    #[tokio::test]
    async fn trait_is_object_safe() {
        use swage_core::CompletionRequest;

        let provider: Box<dyn LlmProvider> = Box::new(MockProvider);
        assert_eq!(provider.model_id(), "mock-model");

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
        let response = provider.complete(request).await.unwrap();
        assert_eq!(response.content, "mock response");
    }
}
