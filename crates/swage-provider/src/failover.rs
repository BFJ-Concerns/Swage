//! Failover decorator for LLM providers.
//!
//! Routes requests through an ordered list of providers. If the primary fails
//! with a transient error, the request falls through to the next provider.
//! Failed providers enter a cooldown period before being tried again.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use swage_core::{
    CompletionRequest, CompletionResponse, EffortCapability, ProviderAttemptDestination,
    ProviderError, StreamChunk, ToolCompletionRequest, ToolCompletionResponse,
};
use tokio::time::Instant;

use crate::provider::{
    CallReport, LlmProvider, chain_route_id, contains_user_visible_content,
    may_forward_before_attempt_commits, provider_for_model, spawn_stream_forwarder,
};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Failover configuration for `FailoverProvider`.
#[derive(Debug, Clone)]
pub struct FailoverConfig {
    /// How long a failed provider stays out of the rotation before being retried.
    pub cooldown_duration: Duration,
}

impl Default for FailoverConfig {
    fn default() -> Self {
        Self {
            cooldown_duration: Duration::from_secs(60),
        }
    }
}

// ---------------------------------------------------------------------------
// Internal state
// ---------------------------------------------------------------------------

/// Per-provider cooldown entry: `Some(since)` when in cooldown, `None` when available.
type CooldownMap = Arc<Mutex<Vec<Option<Instant>>>>;

// ---------------------------------------------------------------------------
// FailoverProvider
// ---------------------------------------------------------------------------

/// `LlmProvider` decorator that routes through an ordered list of providers,
/// marking each one that fails transiently as "in cooldown" and trying the
/// next one in sequence.
///
/// ### Routing order
///
/// On each request, providers are tried in two passes:
/// 1. Non-cooled providers, in their original order.
/// 2. Providers still in cooldown, ordered from earliest start (most likely
///    recovered) to latest.
///
/// A request naming a configured model bypasses both passes: only the first
/// provider configured for that model is tried, so a failure surfaces instead
/// of being answered by a different model.
///
/// ### Cooldown lifecycle
///
/// A provider enters cooldown when it returns a transient error. Once
/// `cooldown_duration` elapses, it re-enters the normal rotation. If it
/// succeeds after returning from cooldown, the entry is cleared and it resumes
/// its original position.
///
/// ### Permanent errors
///
/// Permanent errors (e.g. Auth, InvalidConfig) are returned immediately
/// without trying other providers, and do not affect cooldown state.
///
/// ### Concurrency safety
///
/// Cooldown state is protected by a `Mutex` shared across all clones of the
/// Arc, so concurrent requests see a consistent view without data races.
pub struct FailoverProvider {
    providers: Vec<Arc<dyn LlmProvider>>,
    cooldowns: CooldownMap,
    config: FailoverConfig,
}

impl FailoverProvider {
    /// Construct a `FailoverProvider` from an ordered list of providers and a
    /// configuration.
    ///
    /// Providers are tried in the given order, subject to cooldown state.
    pub fn new(providers: Vec<Arc<dyn LlmProvider>>, config: FailoverConfig) -> Self {
        let n = providers.len();
        Self {
            providers,
            cooldowns: Arc::new(Mutex::new(vec![None; n])),
            config,
        }
    }

    /// Construct with the default configuration (60 s cooldown).
    pub fn with_defaults(providers: Vec<Arc<dyn LlmProvider>>) -> Self {
        Self::new(providers, FailoverConfig::default())
    }

    /// Compute the order in which providers should be tried for this request.
    ///
    /// Returns provider indices in the following order:
    /// - Non-cooled providers, preserving original insertion order.
    /// - Cooled providers, sorted by earliest cooldown start (most likely recovered).
    fn compute_try_order(&self, requested_model: Option<&str>) -> Vec<usize> {
        let now = Instant::now();
        let cooldowns = self
            .cooldowns
            .lock()
            .expect("failover cooldown lock should not be poisoned");
        let n = self.providers.len();

        let mut available: Vec<usize> = Vec::new();
        let mut still_cooled: Vec<(Instant, usize)> = Vec::new();

        for i in 0..n {
            match cooldowns[i] {
                None => available.push(i),
                Some(since) => {
                    if now.duration_since(since) >= self.config.cooldown_duration {
                        // Cooldown expired — eligible again.
                        available.push(i);
                    } else {
                        still_cooled.push((since, i));
                    }
                }
            }
        }

        // Earliest start = longest in cooldown = most likely recovered.
        still_cooled.sort_by_key(|(since, _)| *since);

        let mut order = available;
        order.extend(still_cooled.into_iter().map(|(_, i)| i));
        route_to_requested_model(&self.providers, order, requested_model)
    }

    /// Put provider `idx` into cooldown.
    fn set_cooldown(&self, idx: usize) {
        self.cooldowns
            .lock()
            .expect("failover cooldown lock should not be poisoned")[idx] = Some(Instant::now());
    }

    /// Clear the cooldown for provider `idx` (called on success).
    fn clear_cooldown(&self, idx: usize) {
        self.cooldowns
            .lock()
            .expect("failover cooldown lock should not be poisoned")[idx] = None;
    }
}

/// In a chain that can change destinations, resolve the original intent for
/// the adapter that will send this attempt. A pinned request keeps its
/// catalogue resolution, including any model-specific wire parameters.
fn request_for_attempt(
    request: &CompletionRequest,
    provider: &dyn LlmProvider,
    may_fail_over: bool,
) -> CompletionRequest {
    let mut request = request.clone();
    if may_fail_over && let Some(effort) = &request.effort {
        let model = request
            .model
            .as_deref()
            .unwrap_or_else(|| provider.model_id());
        let capability = provider
            .effort_capability(model)
            .unwrap_or(EffortCapability::None);
        request.effort = Some(swage_core::resolve_effort(effort.requested, &capability));
    }
    request
}

// ---------------------------------------------------------------------------
// LlmProvider implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl LlmProvider for FailoverProvider {
    /// Returns the first provider's model identifier as the canonical model for
    /// this failover group. The actual model used on any given request may
    /// differ when failover occurs.
    fn model_id(&self) -> &str {
        self.providers
            .first()
            .map(|p| p.as_ref().model_id())
            .unwrap_or("")
    }

    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        let order = self.compute_try_order(request.model.as_deref());
        order.first().map_or_else(
            || {
                serde_json::json!({
                    "provider": "generic",
                    "model_id": self.model_id(),
                    "stream": stream,
                    "body": request,
                })
            },
            |&idx| {
                let provider = self.providers[idx].as_ref();
                let request = request_for_attempt(request, provider, order.len() > 1);
                provider.provider_request_snapshot(&request, stream)
            },
        )
    }

    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        let order = self.compute_try_order(request.model.as_deref());
        let &first = order.first()?;
        let provider = self.providers[first].as_ref();
        let request = request_for_attempt(request, provider, order.len() > 1);
        provider.provider_request_destination(&request, stream)
    }

    fn sends_requests(&self, request: &CompletionRequest) -> bool {
        // As for the destination: the provider a request would try first.
        let order = self.compute_try_order(request.model.as_deref());
        order.first().is_none_or(|&idx| {
            let provider = self.providers[idx].as_ref();
            provider.sends_requests(&request_for_attempt(request, provider, order.len() > 1))
        })
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        // The capability at the head of the current order. Each attempt
        // resolves effort again when the request can move between providers.
        let order = self.compute_try_order(Some(model));
        order
            .first()
            .and_then(|&idx| self.providers[idx].effort_capability(model))
    }

    fn output_limit(&self, model: &str) -> Option<u32> {
        // As for the effort capability: the provider a completion would try
        // first is the one whose limit the request will reach.
        let order = self.compute_try_order(Some(model));
        order
            .first()
            .and_then(|&idx| self.providers[idx].output_limit(model))
    }

    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        // Count at the provider a completion would try first, so the figure
        // comes from the tokenizer that will read the prompt. No failover
        // for an advisory read — the caller's estimate is the fallback.
        let order = self.compute_try_order(request.model.as_deref());
        match order.first() {
            Some(&idx) => {
                let provider = self.providers[idx].as_ref();
                let request = request_for_attempt(request, provider, order.len() > 1);
                provider.count_tokens(&request).await
            }
            None => Ok(None),
        }
    }

    /// Route the completion through the provider chain, failing over on transient
    /// errors.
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
        let order = self.compute_try_order(request.model.as_deref());

        if order.is_empty() {
            return Err(ProviderError::InvalidConfig {
                message: "failover provider list is empty".into(),
            });
        }

        let mut last_error: Option<ProviderError> = None;

        let may_fail_over = order.len() > 1;
        for idx in order {
            let provider = self.providers[idx].as_ref();
            let attempt = request_for_attempt(&request, provider, may_fail_over);
            match provider.complete_reporting(attempt, report).await {
                Ok(response) => {
                    // Success — clear any prior cooldown and return.
                    self.clear_cooldown(idx);
                    return Ok(response);
                }
                Err(err) if err.is_retriable() => {
                    // Transient failure — put provider in cooldown and continue.
                    self.set_cooldown(idx);
                    last_error = Some(err);
                }
                Err(err) => {
                    // Permanent failure — return immediately without trying others.
                    return Err(err);
                }
            }
        }

        // All providers failed or were exhausted.
        Err(last_error.unwrap_or_else(|| ProviderError::InvalidConfig {
            message: "all failover providers failed".into(),
        }))
    }

    /// Route the tool-completion through the provider chain, failing over on
    /// transient errors.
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
        let order = self.compute_try_order(request.model.as_deref());

        if order.is_empty() {
            return Err(ProviderError::InvalidConfig {
                message: "failover provider list is empty".into(),
            });
        }

        let mut last_error: Option<ProviderError> = None;

        for idx in order {
            match self.providers[idx]
                .complete_with_tools_reporting(request.clone(), report)
                .await
            {
                Ok(response) => {
                    self.clear_cooldown(idx);
                    return Ok(response);
                }
                Err(err) if err.is_retriable() => {
                    self.set_cooldown(idx);
                    last_error = Some(err);
                }
                Err(err) => {
                    return Err(err);
                }
            }
        }

        Err(last_error.unwrap_or_else(|| ProviderError::InvalidConfig {
            message: "all failover providers failed".into(),
        }))
    }

    /// Route the streaming completion through the provider chain.
    ///
    /// Content and live progress chunks are forwarded as they arrive. Usage
    /// and completion are held until the attempt commits, so accounting from
    /// a discarded provider cannot escape. An error before content causes
    /// failover; after content starts, an error is forwarded terminally.
    /// The first provider is not started until the returned stream is polled.
    /// Dropping it cancels the active provider stream immediately.
    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let providers = self.providers.clone();
        let cooldowns = Arc::clone(&self.cooldowns);
        let config = self.config.clone();
        spawn_stream_forwarder(move |tx| async move {
            let order = {
                let now = Instant::now();
                let locked = cooldowns
                    .lock()
                    .expect("failover cooldown lock should not be poisoned");
                let n = providers.len();

                let mut available: Vec<usize> = Vec::new();
                let mut still_cooled: Vec<(Instant, usize)> = Vec::new();

                for i in 0..n {
                    match locked[i] {
                        None => available.push(i),
                        Some(since) => {
                            if now.duration_since(since) >= config.cooldown_duration {
                                available.push(i);
                            } else {
                                still_cooled.push((since, i));
                            }
                        }
                    }
                }

                still_cooled.sort_by_key(|(since, _)| *since);
                let mut o = available;
                o.extend(still_cooled.into_iter().map(|(_, i)| i));
                route_to_requested_model(&providers, o, request.model.as_deref())
            };

            if order.is_empty() {
                if tx
                    .send(StreamChunk::Error {
                        message: "failover provider list is empty".into(),
                    })
                    .is_err()
                {
                    return;
                }
                return;
            }

            let mut last_error_msg: Option<(String, bool)> = None;

            let may_fail_over = order.len() > 1;
            for idx in order {
                if tx.is_closed() {
                    return;
                }
                let provider = providers[idx].as_ref();
                let attempt = request_for_attempt(&request, provider, may_fail_over);
                let mut stream = provider.stream(attempt);
                let mut output_started = false;
                let mut pending_chunks = Vec::new();
                let mut retryable_error = None;
                // The reply text this provider has told the caller it holds.
                let mut held_text = swage_core::ReportedHeldText::default();

                while let Some(chunk) = tokio::select! {
                    () = tx.closed() => return,
                    chunk = stream.next() => chunk,
                } {
                    match chunk {
                        StreamChunk::ProviderAttempt(mut record) => {
                            // Use the configured slot, not the current try order:
                            // cooldowns must not rename a provider's route.
                            record.route_id = chain_route_id(idx, &record.route_id);
                            if tx.send(StreamChunk::ProviderAttempt(record)).is_err() {
                                return;
                            }
                        }
                        StreamChunk::ProviderClientUnavailable { .. }
                        | StreamChunk::ProviderRedirected { .. }
                        | StreamChunk::ProviderCallStopped { .. } => {
                            let _ = tx.send(chunk);
                            return;
                        }
                        StreamChunk::Error { message } if !output_started => {
                            retryable_error = Some((message, false));
                            break;
                        }
                        StreamChunk::ProviderAnomaly { message } if !output_started => {
                            retryable_error = Some((message, true));
                            break;
                        }
                        StreamChunk::ProviderAnomaly { message } => {
                            cooldowns
                                .lock()
                                .expect("failover cooldown lock should not be poisoned")[idx] =
                                Some(Instant::now());
                            if tx.send(StreamChunk::ProviderAnomaly { message }).is_err() {
                                return;
                            }
                            return;
                        }
                        StreamChunk::Error { message } => {
                            cooldowns
                                .lock()
                                .expect("failover cooldown lock should not be poisoned")[idx] =
                                Some(Instant::now());
                            if tx.send(StreamChunk::Error { message }).is_err() {
                                return;
                            }
                            return;
                        }
                        chunk => {
                            held_text.follow(&chunk);
                            if output_started {
                                if tx.send(chunk).is_err() {
                                    return;
                                }
                            } else if contains_user_visible_content(&chunk) {
                                output_started = true;
                                for pending_chunk in pending_chunks.drain(..) {
                                    if tx.send(pending_chunk).is_err() {
                                        return;
                                    }
                                }
                                if tx.send(chunk).is_err() {
                                    return;
                                }
                            } else if may_forward_before_attempt_commits(&chunk) {
                                if tx.send(chunk).is_err() {
                                    return;
                                }
                            } else {
                                pending_chunks.push(chunk);
                            }
                        }
                    }
                }

                if output_started {
                    cooldowns
                        .lock()
                        .expect("failover cooldown lock should not be poisoned")[idx] = None;
                    return;
                }

                let Some((message, is_anomaly)) = retryable_error else {
                    for pending_chunk in pending_chunks {
                        if tx.send(pending_chunk).is_err() {
                            return;
                        }
                    }
                    cooldowns
                        .lock()
                        .expect("failover cooldown lock should not be poisoned")[idx] = None;
                    return;
                };

                // This provider failed before any output, so what it held is
                // not the reply's: the caller is told before the next is tried.
                if let Some(let_go) = held_text.let_go()
                    && tx.send(let_go).is_err()
                {
                    return;
                }

                // Treat pre-output response errors as transient for failover purposes.
                cooldowns
                    .lock()
                    .expect("failover cooldown lock should not be poisoned")[idx] =
                    Some(Instant::now());
                last_error_msg = Some((message, is_anomaly));
            }

            let terminal = match last_error_msg {
                Some((message, true)) => StreamChunk::ProviderAnomaly { message },
                Some((message, false)) => StreamChunk::Error { message },
                None => StreamChunk::Error {
                    message: "all failover providers failed".into(),
                },
            };
            let _receiver_closed = tx.send(terminal).is_err();
        })
    }
}

/// Narrow the try order to the requested model's own provider.
///
/// A request that names a model is served only by the first provider
/// configured for that model: falling through to a provider configured for a
/// different model would answer with a model the caller did not select. Only
/// a request that names no configured model keeps the full failover order.
fn route_to_requested_model(
    providers: &[Arc<dyn LlmProvider>],
    order: Vec<usize>,
    requested_model: Option<&str>,
) -> Vec<usize> {
    let Some(requested_model) = requested_model else {
        return order;
    };

    match provider_for_model(providers, requested_model) {
        Some(idx) => vec![idx],
        None => order,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
    };
    use std::task::{Context, Poll};

    use async_trait::async_trait;
    use futures::{SinkExt, StreamExt};
    use swage_core::{FinishReason, TokenUsage};
    use tokio::time::advance;

    use super::*;
    use crate::retry::{RetryConfig, RetryProvider};

    struct ControlledStream {
        chunks: futures::channel::mpsc::UnboundedReceiver<StreamChunk>,
        dropped: Arc<AtomicBool>,
    }

    impl Stream for ControlledStream {
        type Item = StreamChunk;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Pin::new(&mut self.chunks).poll_next(cx)
        }
    }

    impl Drop for ControlledStream {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    struct ControlledProvider {
        name: &'static str,
        chunks: StdMutex<Option<futures::channel::mpsc::UnboundedReceiver<StreamChunk>>>,
        dropped: Arc<AtomicBool>,
    }

    impl ControlledProvider {
        fn new(
            name: &'static str,
        ) -> (
            Arc<Self>,
            futures::channel::mpsc::UnboundedSender<StreamChunk>,
            Arc<AtomicBool>,
        ) {
            let (tx, rx) = futures::channel::mpsc::unbounded();
            let dropped = Arc::new(AtomicBool::new(false));
            (
                Arc::new(Self {
                    name,
                    chunks: StdMutex::new(Some(rx)),
                    dropped: Arc::clone(&dropped),
                }),
                tx,
                dropped,
            )
        }
    }

    #[async_trait]
    impl LlmProvider for ControlledProvider {
        fn model_id(&self) -> &str {
            self.name
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("controlled provider is streaming-only")
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("controlled provider is streaming-only")
        }

        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            Box::pin(ControlledStream {
                chunks: self
                    .chunks
                    .lock()
                    .unwrap()
                    .take()
                    .expect("controlled stream requested more than once"),
                dropped: Arc::clone(&self.dropped),
            })
        }
    }

    struct SequencedStreamProvider {
        name: &'static str,
        call_count: Arc<StdMutex<u32>>,
        attempts: StdMutex<Vec<Vec<StreamChunk>>>,
    }

    #[async_trait]
    impl LlmProvider for SequencedStreamProvider {
        fn model_id(&self) -> &str {
            self.name
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("sequenced stream provider is streaming-only")
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("sequenced stream provider is streaming-only")
        }

        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            *self.call_count.lock().unwrap() += 1;
            Box::pin(futures::stream::iter(
                self.attempts.lock().unwrap().remove(0),
            ))
        }
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    fn completion_req() -> CompletionRequest {
        CompletionRequest {
            effort: None,
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    fn tool_req() -> ToolCompletionRequest {
        ToolCompletionRequest {
            messages: vec![],
            model: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    fn ok_completion(content: &str) -> CompletionResponse {
        CompletionResponse {
            content: content.into(),
            input_tokens: 10,
            output_tokens: 5,
            usage_reported: true,
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
        }
    }

    // -----------------------------------------------------------------------
    // MockProvider — configurable sequence of results.
    // -----------------------------------------------------------------------

    /// A provider that returns results from a pre-configured queue.
    /// Panics if the queue is exhausted before a result is needed — this
    /// catches tests that make unexpected extra calls.
    struct SequencedProvider {
        name: &'static str,
        call_count: Arc<StdMutex<u32>>,
        results: StdMutex<Vec<Result<CompletionResponse, ProviderError>>>,
    }

    impl SequencedProvider {
        fn new(
            name: &'static str,
            results: Vec<Result<CompletionResponse, ProviderError>>,
        ) -> Arc<Self> {
            Arc::new(Self {
                name,
                call_count: Arc::new(StdMutex::new(0)),
                results: StdMutex::new(results),
            })
        }
    }

    #[async_trait]
    impl LlmProvider for SequencedProvider {
        fn model_id(&self) -> &str {
            self.name
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            *self.call_count.lock().unwrap() += 1;
            self.results.lock().unwrap().remove(0)
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            *self.call_count.lock().unwrap() += 1;
            self.results
                .lock()
                .unwrap()
                .remove(0)
                .map(|r| ToolCompletionResponse {
                    content: r.content,
                    input_tokens: r.input_tokens,
                    output_tokens: r.output_tokens,
                    usage_reported: true,
                    finish_reason: r.finish_reason,
                    cost: r.cost,
                    tool_calls: vec![],
                    model: None,
                })
        }

        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            *self.call_count.lock().unwrap() += 1;
            let result = self.results.lock().unwrap().remove(0);
            match result {
                Ok(r) => Box::pin(futures::stream::iter(vec![
                    StreamChunk::Delta { content: r.content },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ])),
                Err(_) => Box::pin(futures::stream::iter(vec![StreamChunk::Error {
                    message: "stream error".into(),
                }])),
            }
        }
    }

    // -----------------------------------------------------------------------
    // FailoverConfig tests
    // -----------------------------------------------------------------------

    #[test]
    fn failover_config_default_values() {
        let config = FailoverConfig::default();
        assert_eq!(config.cooldown_duration, Duration::from_secs(60));
    }

    // -----------------------------------------------------------------------
    // complete() — basic routing
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn complete_uses_first_provider_on_success() {
        let p1 = SequencedProvider::new("p1", vec![Ok(ok_completion("from-p1"))]);
        let p2 = SequencedProvider::new("p2", vec![]);
        let p1_calls = Arc::clone(&p1.call_count);
        let p2_calls = Arc::clone(&p2.call_count);

        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        let result = failover.complete(completion_req()).await.unwrap();

        assert_eq!(result.content, "from-p1");
        assert_eq!(*p1_calls.lock().unwrap(), 1);
        assert_eq!(*p2_calls.lock().unwrap(), 0, "p2 must not be called");
    }

    #[tokio::test]
    async fn complete_prefers_requested_model_when_available() {
        let p1 = SequencedProvider::new("primary-model", vec![Ok(ok_completion("primary"))]);
        let p2 = SequencedProvider::new("selected-model", vec![Ok(ok_completion("selected"))]);
        let p1_calls = Arc::clone(&p1.call_count);
        let p2_calls = Arc::clone(&p2.call_count);

        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        let mut request = completion_req();
        request.model = Some("selected-model".to_string());
        let result = failover.complete(request).await.unwrap();

        assert_eq!(result.content, "selected");
        assert_eq!(*p1_calls.lock().unwrap(), 0);
        assert_eq!(*p2_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn complete_does_not_fall_through_from_requested_model() {
        let p1 = SequencedProvider::new(
            "selected-model",
            vec![Err(ProviderError::Network {
                provider: "p1".into(),
                message: "down".into(),
            })],
        );
        let p2 = SequencedProvider::new("other-model", vec![Ok(ok_completion("other"))]);
        let p1_calls = Arc::clone(&p1.call_count);
        let p2_calls = Arc::clone(&p2.call_count);

        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        let mut request = completion_req();
        request.model = Some("selected-model".to_string());
        let result = failover.complete(request).await;

        assert!(matches!(result, Err(ProviderError::Network { .. })));
        assert_eq!(*p1_calls.lock().unwrap(), 1);
        assert_eq!(
            *p2_calls.lock().unwrap(),
            0,
            "another model must not answer"
        );
    }

    #[tokio::test]
    async fn complete_falls_through_to_next_on_transient_failure() {
        // p1 fails transiently, p2 succeeds — caller gets p2's response.
        let p1 = SequencedProvider::new(
            "p1",
            vec![Err(ProviderError::Network {
                provider: "p1".into(),
                message: "down".into(),
            })],
        );
        let p2 = SequencedProvider::new("p2", vec![Ok(ok_completion("from-p2"))]);
        let p1_calls = Arc::clone(&p1.call_count);
        let p2_calls = Arc::clone(&p2.call_count);

        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        let result = failover.complete(completion_req()).await.unwrap();

        assert_eq!(result.content, "from-p2");
        assert_eq!(*p1_calls.lock().unwrap(), 1);
        assert_eq!(*p2_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn complete_falls_through_all_three_to_last_provider() {
        // First two fail transiently; third receives and handles the request.
        let p1 = SequencedProvider::new(
            "p1",
            vec![Err(ProviderError::Timeout {
                provider: "p1".into(),
                duration: Duration::from_secs(5),
            })],
        );
        let p2 = SequencedProvider::new(
            "p2",
            vec![Err(ProviderError::Network {
                provider: "p2".into(),
                message: "err".into(),
            })],
        );
        let p3 = SequencedProvider::new("p3", vec![Ok(ok_completion("from-p3"))]);
        let p3_calls = Arc::clone(&p3.call_count);

        let failover = FailoverProvider::with_defaults(vec![p1, p2, p3]);
        let result = failover.complete(completion_req()).await.unwrap();

        assert_eq!(result.content, "from-p3");
        assert_eq!(*p3_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn complete_returns_permanent_error_without_failover() {
        // Auth errors must not trigger failover — returned immediately.
        let p1 = SequencedProvider::new(
            "p1",
            vec![Err(ProviderError::Auth {
                provider: "p1".into(),
            })],
        );
        let p2 = SequencedProvider::new("p2", vec![]);
        let p2_calls = Arc::clone(&p2.call_count);

        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        let result = failover.complete(completion_req()).await;

        assert!(matches!(result.unwrap_err(), ProviderError::Auth { .. }));
        assert_eq!(
            *p2_calls.lock().unwrap(),
            0,
            "p2 must not be called on permanent error"
        );
    }

    #[tokio::test]
    async fn complete_returns_last_error_when_all_providers_fail() {
        let p1 = SequencedProvider::new(
            "p1",
            vec![Err(ProviderError::Network {
                provider: "p1".into(),
                message: "err1".into(),
            })],
        );
        let p2 = SequencedProvider::new(
            "p2",
            vec![Err(ProviderError::Network {
                provider: "p2".into(),
                message: "err2".into(),
            })],
        );

        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        let err = failover.complete(completion_req()).await.unwrap_err();

        // Last error came from p2.
        assert!(matches!(err, ProviderError::Network { .. }));
        if let ProviderError::Network { provider, .. } = err {
            assert_eq!(provider, "p2");
        }
    }

    // -----------------------------------------------------------------------
    // Cooldown — entry and expiry
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn failed_provider_skipped_during_cooldown() {
        // p1 fails → enters cooldown. Second request skips p1 and goes to p2.
        let p1 = SequencedProvider::new(
            "p1",
            vec![
                Err(ProviderError::Network {
                    provider: "p1".into(),
                    message: "err".into(),
                }),
                // p1 should NOT be called on the second request (still in cooldown).
            ],
        );
        let p2 = SequencedProvider::new(
            "p2",
            vec![
                Ok(ok_completion("second-from-p2")),
                Ok(ok_completion("third-from-p2")),
            ],
        );
        let p1_calls = Arc::clone(&p1.call_count);
        let p2_calls = Arc::clone(&p2.call_count);

        let failover = FailoverProvider::new(
            vec![p1, p2],
            FailoverConfig {
                cooldown_duration: Duration::from_secs(60),
            },
        );

        // First request fails on p1, succeeds on p2.
        let r1 = failover.complete(completion_req()).await.unwrap();
        assert_eq!(r1.content, "second-from-p2");

        // Second request — p1 is in cooldown, goes directly to p2.
        let r2 = failover.complete(completion_req()).await.unwrap();
        assert_eq!(r2.content, "third-from-p2");

        // p1 was only called once (on the first request).
        assert_eq!(*p1_calls.lock().unwrap(), 1);
        assert_eq!(*p2_calls.lock().unwrap(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn cooled_down_provider_resumes_after_expiry() {
        let cooldown = Duration::from_secs(5);

        // p1 fails on call 1, then succeeds on call 2 (after cooldown expires).
        let p1 = SequencedProvider::new(
            "p1",
            vec![
                Err(ProviderError::Network {
                    provider: "p1".into(),
                    message: "err".into(),
                }),
                Ok(ok_completion("p1-recovered")),
            ],
        );
        let p2 = SequencedProvider::new("p2", vec![Ok(ok_completion("p2-temporary"))]);
        let p1_calls = Arc::clone(&p1.call_count);

        let failover = FailoverProvider::new(
            vec![p1, p2],
            FailoverConfig {
                cooldown_duration: cooldown,
            },
        );

        // Request 1: p1 fails → p2 handles.
        failover.complete(completion_req()).await.unwrap();

        // Advance past the cooldown window.
        advance(cooldown + Duration::from_millis(1)).await;

        // Request 2: p1's cooldown is expired, it should be tried first again.
        let result = failover.complete(completion_req()).await.unwrap();
        assert_eq!(result.content, "p1-recovered");
        assert_eq!(
            *p1_calls.lock().unwrap(),
            2,
            "p1 should have been called twice"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn all_cooled_uses_earliest_start_first() {
        let cooldown = Duration::from_secs(10);

        // p1 fails at t=0, p2 fails at t=1s — both enter cooldown.
        // When we request at t=2s (both still cooled), p1 (earliest start) goes first.
        let p1 = SequencedProvider::new(
            "p1",
            vec![
                Err(ProviderError::Network {
                    provider: "p1".into(),
                    message: "err".into(),
                }),
                Ok(ok_completion("p1-probed")),
            ],
        );
        let p2 = SequencedProvider::new(
            "p2",
            vec![
                Err(ProviderError::Network {
                    provider: "p2".into(),
                    message: "err".into(),
                }),
                // p2 should not be called after p1 succeeds.
            ],
        );
        let p1_calls = Arc::clone(&p1.call_count);
        let p2_calls = Arc::clone(&p2.call_count);

        let failover = FailoverProvider::new(
            vec![p1, p2],
            FailoverConfig {
                cooldown_duration: cooldown,
            },
        );

        // t=0: first request — p1 fails, p2 gets it (but also fails).
        let _ = failover.complete(completion_req()).await;
        // At this point p1 cooled at t=0, p2 cooled at t=0 too (same tick)
        // We want p1 to have been cooled first — let's advance slightly between requests.
        // Actually both fail in the same request, so they both get Instant::now() at nearly the same time.
        // The ordering is: p1 tried first → fails → p2 tried → fails.
        // p1 cooled_since < p2 cooled_since (slightly).
        // So p1 should be probed first when all are in cooldown.

        // Now all are in cooldown. Next request should probe p1 first.
        let result = failover.complete(completion_req()).await.unwrap();
        assert_eq!(result.content, "p1-probed");
        // p1 was called twice (once failed, once succeeded).
        assert_eq!(*p1_calls.lock().unwrap(), 2);
        // p2 was called once (on first request's failover path).
        assert_eq!(*p2_calls.lock().unwrap(), 1);
    }

    // -----------------------------------------------------------------------
    // complete_with_tools() — failover path
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn complete_with_tools_falls_through_on_transient_failure() {
        let p1 = SequencedProvider::new(
            "p1",
            vec![Err(ProviderError::Timeout {
                provider: "p1".into(),
                duration: Duration::from_secs(5),
            })],
        );
        let p2 = SequencedProvider::new("p2", vec![Ok(ok_completion("p2-tools"))]);
        let p2_calls = Arc::clone(&p2.call_count);

        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        let result = failover.complete_with_tools(tool_req()).await.unwrap();

        assert_eq!(result.content, "p2-tools");
        assert_eq!(*p2_calls.lock().unwrap(), 1);
    }

    // -----------------------------------------------------------------------
    // stream() — failover on stream error
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn stream_falls_through_to_next_on_stream_error() {
        // p1's stream emits an error; p2's stream succeeds.
        let p1 = SequencedProvider::new("p1", vec![Err(ProviderError::StreamError("oops".into()))]);
        let p2 = SequencedProvider::new("p2", vec![Ok(ok_completion("p2-stream"))]);
        let p2_calls = Arc::clone(&p2.call_count);

        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        let chunks: Vec<StreamChunk> = failover.stream(completion_req()).collect().await;

        // No error chunk in result.
        assert!(
            chunks
                .iter()
                .all(|c| !matches!(c, StreamChunk::Error { .. })),
            "expected no error chunks: {chunks:?}"
        );
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Delta { content } if content == "p2-stream"))
        );
        assert_eq!(*p2_calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn stream_forwards_first_chunk_before_provider_finishes() {
        let (provider, mut inner_tx, _) = ControlledProvider::new("p1");
        let failover = FailoverProvider::with_defaults(vec![provider]);
        let mut stream = failover.stream(completion_req());

        inner_tx
            .send(StreamChunk::Delta {
                content: "first".into(),
            })
            .await
            .unwrap();

        let first = tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .expect("first chunk must arrive while the provider stream remains open");
        assert!(matches!(
            first,
            Some(StreamChunk::Delta { content }) if content == "first"
        ));
    }

    #[tokio::test]
    async fn stream_returns_error_when_all_providers_fail() {
        let p1 = SequencedProvider::new("p1", vec![Err(ProviderError::StreamError("err1".into()))]);
        let p2 = SequencedProvider::new("p2", vec![Err(ProviderError::StreamError("err2".into()))]);

        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        let chunks: Vec<StreamChunk> = failover.stream(completion_req()).collect().await;

        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error { .. })),
            "expected an error chunk when all providers fail"
        );
    }

    #[tokio::test]
    async fn stream_fails_over_on_provider_anomaly_before_output() {
        let primary_calls = Arc::new(StdMutex::new(0));
        let primary = SequencedStreamProvider {
            name: "p1",
            call_count: Arc::clone(&primary_calls),
            attempts: StdMutex::new(vec![vec![StreamChunk::ProviderAnomaly {
                message: "empty provider stream".into(),
            }]]),
        };
        let secondary_calls = Arc::new(StdMutex::new(0));
        let secondary = SequencedStreamProvider {
            name: "p2",
            call_count: Arc::clone(&secondary_calls),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::Delta {
                    content: "recovered".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ]]),
        };
        let failover =
            FailoverProvider::with_defaults(vec![Arc::new(primary), Arc::new(secondary)]);

        let chunks: Vec<_> = failover.stream(completion_req()).collect().await;

        assert_eq!(*primary_calls.lock().unwrap(), 1);
        assert_eq!(*secondary_calls.lock().unwrap(), 1);
        assert!(chunks.iter().any(
            |chunk| matches!(chunk, StreamChunk::Delta { content } if content == "recovered")
        ));
        assert!(
            chunks
                .iter()
                .all(|chunk| !matches!(chunk, StreamChunk::ProviderAnomaly { .. }))
        );
        assert!(failover.cooldowns.lock().unwrap()[0].is_some());
    }

    #[tokio::test]
    async fn stream_fails_over_after_empty_delta_then_anomaly() {
        let secondary_calls = Arc::new(StdMutex::new(0));
        let primary = SequencedStreamProvider {
            name: "p1",
            call_count: Arc::new(StdMutex::new(0)),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::Delta {
                    content: String::new(),
                },
                StreamChunk::ProviderAnomaly {
                    message: "empty response".into(),
                },
            ]]),
        };
        let secondary = SequencedStreamProvider {
            name: "p2",
            call_count: Arc::clone(&secondary_calls),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::Delta {
                    content: "recovered".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]]),
        };
        let failover =
            FailoverProvider::with_defaults(vec![Arc::new(primary), Arc::new(secondary)]);

        let chunks: Vec<_> = failover.stream(completion_req()).collect().await;

        assert_eq!(*secondary_calls.lock().unwrap(), 1);
        assert!(chunks.iter().any(
            |chunk| matches!(chunk, StreamChunk::Delta { content } if content == "recovered")
        ));
    }

    /// Held reply text reaches the caller without committing its provider:
    /// one that fails holding it is failed over, and the caller is told
    /// the text went with it before the next provider's output arrives.
    #[tokio::test]
    async fn stream_takes_back_the_held_text_of_a_provider_it_fails_over() {
        let primary = SequencedStreamProvider {
            name: "p1",
            call_count: Arc::new(StdMutex::new(0)),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::HeldReplyText {
                    content: "<thi".into(),
                },
                StreamChunk::Error {
                    message: "connection reset".into(),
                },
            ]]),
        };
        let secondary = SequencedStreamProvider {
            name: "p2",
            call_count: Arc::new(StdMutex::new(0)),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::Reasoning {
                    content: "weighing".into(),
                    details: None,
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]]),
        };
        let failover =
            FailoverProvider::with_defaults(vec![Arc::new(primary), Arc::new(secondary)]);

        let chunks: Vec<_> = failover.stream(completion_req()).collect().await;

        let reply: Vec<_> = chunks
            .iter()
            .filter(|chunk| {
                matches!(
                    chunk,
                    StreamChunk::HeldReplyText { .. } | StreamChunk::Reasoning { .. }
                )
            })
            .collect();
        assert!(
            matches!(
                reply.as_slice(),
                [
                    StreamChunk::HeldReplyText { content: held },
                    StreamChunk::HeldReplyText { content: let_go },
                    StreamChunk::Reasoning { .. },
                ] if held == "<thi" && let_go.is_empty()
            ),
            "{reply:?}"
        );
    }

    #[tokio::test]
    async fn stream_keeps_no_whitespace_from_a_provider_it_fails_over() {
        let primary = SequencedStreamProvider {
            name: "p1",
            call_count: Arc::new(StdMutex::new(0)),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::Delta {
                    content: "\n  ".into(),
                },
                StreamChunk::Error {
                    message: "connection reset".into(),
                },
            ]]),
        };
        let secondary = SequencedStreamProvider {
            name: "p2",
            call_count: Arc::new(StdMutex::new(0)),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::Delta {
                    content: "recovered".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]]),
        };
        let failover =
            FailoverProvider::with_defaults(vec![Arc::new(primary), Arc::new(secondary)]);

        let chunks: Vec<_> = failover.stream(completion_req()).collect().await;

        let reply: String = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::Delta { content } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reply, "recovered");
    }

    #[tokio::test]
    async fn stream_preserves_provider_anomaly_after_output_without_failover() {
        let primary = SequencedStreamProvider {
            name: "p1",
            call_count: Arc::new(StdMutex::new(0)),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::Delta {
                    content: "partial".into(),
                },
                StreamChunk::ProviderAnomaly {
                    message: "stream ended early".into(),
                },
            ]]),
        };
        let secondary_calls = Arc::new(StdMutex::new(0));
        let secondary = SequencedStreamProvider {
            name: "p2",
            call_count: Arc::clone(&secondary_calls),
            attempts: StdMutex::new(vec![vec![StreamChunk::Delta {
                content: "duplicate".into(),
            }]]),
        };
        let failover =
            FailoverProvider::with_defaults(vec![Arc::new(primary), Arc::new(secondary)]);

        let chunks: Vec<_> = failover.stream(completion_req()).collect().await;

        assert_eq!(*secondary_calls.lock().unwrap(), 0);
        assert!(matches!(
            chunks.last(),
            Some(StreamChunk::ProviderAnomaly { message }) if message == "stream ended early"
        ));
        assert!(failover.cooldowns.lock().unwrap()[0].is_some());
    }

    #[tokio::test]
    async fn stream_preserves_provider_anomaly_when_every_provider_fails() {
        let providers: Vec<Arc<dyn LlmProvider>> = ["p1", "p2"]
            .into_iter()
            .map(|name| {
                Arc::new(SequencedStreamProvider {
                    name,
                    call_count: Arc::new(StdMutex::new(0)),
                    attempts: StdMutex::new(vec![vec![StreamChunk::ProviderAnomaly {
                        message: format!("{name} empty"),
                    }]]),
                }) as Arc<dyn LlmProvider>
            })
            .collect();
        let failover = FailoverProvider::with_defaults(providers);

        let chunks: Vec<_> = failover.stream(completion_req()).collect().await;

        assert_eq!(chunks.len(), 1);
        assert!(matches!(
            &chunks[0],
            StreamChunk::ProviderAnomaly { message } if message == "p2 empty"
        ));
        assert!(
            failover
                .cooldowns
                .lock()
                .unwrap()
                .iter()
                .all(Option::is_some)
        );
    }

    #[tokio::test]
    async fn stream_forwards_post_output_error_without_failover() {
        let (primary, mut primary_tx, _) = ControlledProvider::new("p1");
        let secondary = SequencedProvider::new("p2", vec![Ok(ok_completion("duplicate"))]);
        let secondary_calls = Arc::clone(&secondary.call_count);
        let failover = FailoverProvider::with_defaults(vec![primary, secondary]);
        let mut stream = failover.stream(completion_req());

        primary_tx
            .send(StreamChunk::Delta {
                content: "partial".into(),
            })
            .await
            .unwrap();
        primary_tx
            .send(StreamChunk::Error {
                message: "interrupted".into(),
            })
            .await
            .unwrap();

        assert!(matches!(
            stream.next().await,
            Some(StreamChunk::Delta { content }) if content == "partial"
        ));
        assert!(matches!(
            stream.next().await,
            Some(StreamChunk::Error { message }) if message == "interrupted"
        ));
        assert!(stream.next().await.is_none());
        assert_eq!(*secondary_calls.lock().unwrap(), 0);
        assert!(
            failover.cooldowns.lock().unwrap()[0].is_some(),
            "the failed provider must still enter cooldown"
        );
    }

    #[tokio::test]
    async fn stream_does_not_fail_over_after_non_delta_content() {
        let content_chunks = [
            StreamChunk::Reasoning {
                content: "working".into(),
                details: None,
            },
            StreamChunk::ToolUse {
                call_id: "call-1".into(),
                name: "lookup".into(),
                arguments: serde_json::json!({"query": "status"}),
            },
        ];

        for content_chunk in content_chunks {
            let primary = SequencedStreamProvider {
                name: "p1",
                call_count: Arc::new(StdMutex::new(0)),
                attempts: StdMutex::new(vec![vec![
                    content_chunk.clone(),
                    StreamChunk::Error {
                        message: "interrupted".into(),
                    },
                ]]),
            };
            let secondary_calls = Arc::new(StdMutex::new(0));
            let secondary = SequencedStreamProvider {
                name: "p2",
                call_count: Arc::clone(&secondary_calls),
                attempts: StdMutex::new(vec![vec![StreamChunk::Delta {
                    content: "duplicate".into(),
                }]]),
            };
            let failover =
                FailoverProvider::with_defaults(vec![Arc::new(primary), Arc::new(secondary)]);

            let chunks: Vec<_> = failover.stream(completion_req()).collect().await;

            assert_eq!(
                *secondary_calls.lock().unwrap(),
                0,
                "content must commit the primary attempt: {content_chunk:?}"
            );
            assert!(chunks.contains(&content_chunk));
            assert!(matches!(
                chunks.last(),
                Some(StreamChunk::Error { message }) if message == "interrupted"
            ));
        }
    }

    #[tokio::test]
    async fn stream_reports_retry_before_failover_content_without_discarded_usage() {
        let primary_calls = Arc::new(StdMutex::new(0));
        let primary = SequencedStreamProvider {
            name: "p1",
            call_count: Arc::clone(&primary_calls),
            attempts: StdMutex::new(vec![
                vec![
                    StreamChunk::Usage(TokenUsage {
                        input_tokens: 100,
                        output_tokens: 50,
                    }),
                    StreamChunk::Error {
                        message: "p1 down".into(),
                    },
                ],
                vec![
                    StreamChunk::Usage(TokenUsage {
                        input_tokens: 200,
                        output_tokens: 75,
                    }),
                    StreamChunk::Error {
                        message: "p1 still down".into(),
                    },
                ],
            ]),
        };
        let (secondary, mut secondary_tx, _) = ControlledProvider::new("p2");
        let retry_config = RetryConfig {
            max_retries: 1,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        };
        let secondary: Arc<dyn LlmProvider> = secondary;
        let failover = FailoverProvider::with_defaults(vec![
            Arc::new(RetryProvider::new(primary, retry_config.clone())),
            Arc::new(RetryProvider::new(secondary, retry_config)),
        ]);
        let mut stream = failover.stream(completion_req());

        let progress = tokio::time::timeout(Duration::from_millis(100), async {
            loop {
                let chunk = stream.next().await;
                if !matches!(chunk, Some(StreamChunk::ProviderAttempt(_))) {
                    break chunk;
                }
            }
        })
        .await
        .expect("retry progress must arrive while failover content is still unavailable")
        .expect("retry progress chunk");
        assert!(matches!(
            progress,
            StreamChunk::ProviderRetryStarted { ref provider, .. } if provider == "p1"
        ));

        secondary_tx
            .send(StreamChunk::Delta {
                content: "hello from p2".into(),
            })
            .await
            .unwrap();
        secondary_tx
            .send(StreamChunk::Usage(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
            }))
            .await
            .unwrap();
        secondary_tx
            .send(StreamChunk::Done {
                finish_reason: None,
            })
            .await
            .unwrap();
        drop(secondary_tx);

        let mut chunks = vec![progress];
        chunks.extend(stream.collect::<Vec<_>>().await);

        assert_eq!(*primary_calls.lock().unwrap(), 2);
        let first_content = chunks
            .iter()
            .position(contains_user_visible_content)
            .expect("secondary content must reach the caller");
        let first_progress = chunks
            .iter()
            .position(|chunk| matches!(chunk, StreamChunk::ProviderRetryStarted { .. }))
            .expect("primary retry progress must reach the caller");
        assert!(
            first_progress < first_content,
            "progress must precede content"
        );
        let usage: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::Usage(usage) => Some(usage),
                _ => None,
            })
            .collect();
        assert_eq!(usage.len(), 1, "discarded attempts must not report usage");
        assert_eq!(usage[0].input_tokens, 10);
        assert_eq!(usage[0].output_tokens, 5);
    }

    #[tokio::test]
    async fn stream_discards_pre_content_usage_from_failed_provider() {
        let primary = SequencedStreamProvider {
            name: "p1",
            call_count: Arc::new(StdMutex::new(0)),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::Usage(TokenUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                }),
                StreamChunk::Error {
                    message: "p1 down".into(),
                },
            ]]),
        };
        let secondary = SequencedStreamProvider {
            name: "p2",
            call_count: Arc::new(StdMutex::new(0)),
            attempts: StdMutex::new(vec![vec![
                StreamChunk::Delta {
                    content: "hello from p2".into(),
                },
                StreamChunk::Usage(TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                }),
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]]),
        };
        let failover =
            FailoverProvider::with_defaults(vec![Arc::new(primary), Arc::new(secondary)]);

        let chunks: Vec<_> = failover.stream(completion_req()).collect().await;

        assert!(chunks.iter().any(
            |chunk| matches!(chunk, StreamChunk::Delta { content } if content == "hello from p2")
        ));
        let usage: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::Usage(usage) => Some(usage),
                _ => None,
            })
            .collect();
        assert_eq!(usage.len(), 1, "failed provider usage must be discarded");
        assert_eq!(usage[0].input_tokens, 10);
        assert_eq!(usage[0].output_tokens, 5);
    }

    #[tokio::test]
    async fn dropping_receiver_drops_active_provider_stream() {
        let (provider, mut inner_tx, dropped) = ControlledProvider::new("p1");
        let failover = FailoverProvider::with_defaults(vec![provider]);
        let mut stream = failover.stream(completion_req());

        inner_tx
            .send(StreamChunk::Delta {
                content: "first".into(),
            })
            .await
            .unwrap();
        assert!(stream.next().await.is_some());
        drop(stream);

        tokio::time::timeout(Duration::from_millis(100), async {
            while !dropped.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("receiver closure must drop the active provider stream");
    }

    #[tokio::test]
    async fn dropping_unpolled_stream_does_not_start_provider() {
        let provider = SequencedProvider::new("p1", vec![Ok(ok_completion("unused"))]);
        let call_count = Arc::clone(&provider.call_count);
        let failover = FailoverProvider::with_defaults(vec![provider]);

        let stream = failover.stream(completion_req());
        drop(stream);
        tokio::task::yield_now().await;

        assert_eq!(
            *call_count.lock().unwrap(),
            0,
            "an unpolled stream must not start a provider attempt"
        );
    }

    // -----------------------------------------------------------------------
    // Concurrency safety
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn concurrent_requests_do_not_corrupt_state() {
        // All requests should route cleanly to p2 (p1 always fails transiently).
        // Spawning many concurrent tasks verifies no Mutex panic or state corruption.
        let failover = Arc::new(FailoverProvider::new(
            vec![
                SequencedProvider::new("p1", {
                    // Pre-load enough failures for concurrent requests.
                    (0..20)
                        .map(|_| {
                            Err(ProviderError::Network {
                                provider: "p1".into(),
                                message: "down".into(),
                            })
                        })
                        .collect()
                }),
                SequencedProvider::new("p2", {
                    (0..20)
                        .map(|i| Ok(ok_completion(&format!("r{i}"))))
                        .collect()
                }),
            ],
            FailoverConfig {
                cooldown_duration: Duration::from_secs(60),
            },
        ));

        let handles: Vec<_> = (0..10)
            .map(|_| {
                let f = Arc::clone(&failover);
                tokio::spawn(async move { f.complete(completion_req()).await })
            })
            .collect();

        for handle in handles {
            let result = handle.await.expect("task panicked");
            assert!(result.is_ok(), "expected success: {result:?}");
        }
    }

    // -----------------------------------------------------------------------
    // model_id
    // -----------------------------------------------------------------------

    #[test]
    fn model_id_returns_first_provider_model() {
        let p1 = SequencedProvider::new("primary-model", vec![]);
        let p2 = SequencedProvider::new("secondary-model", vec![]);
        let failover = FailoverProvider::with_defaults(vec![p1, p2]);
        assert_eq!(failover.model_id(), "primary-model");
    }

    #[test]
    fn model_id_empty_providers_returns_empty_string() {
        let failover = FailoverProvider::with_defaults(vec![]);
        assert_eq!(failover.model_id(), "");
    }

    struct EffortProbe {
        model: &'static str,
        capability: Option<EffortCapability>,
        fails: bool,
        requests: StdMutex<Vec<CompletionRequest>>,
    }

    #[async_trait]
    impl LlmProvider for EffortProbe {
        fn model_id(&self) -> &str {
            self.model
        }

        fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
            assert_eq!(model, self.model);
            self.capability.clone()
        }

        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            self.requests.lock().unwrap().push(request);
            if self.fails {
                Err(ProviderError::RateLimited {
                    provider: self.model.into(),
                    retry_after: None,
                })
            } else {
                Ok(ok_completion(self.model))
            }
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("tool completion has no effort field")
        }

        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            self.requests.lock().unwrap().push(request);
            let chunks = if self.fails {
                vec![StreamChunk::Error {
                    message: "primary failed".into(),
                }]
            } else {
                vec![
                    StreamChunk::Delta {
                        content: self.model.into(),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ]
            };
            Box::pin(futures::stream::iter(chunks))
        }
    }

    #[tokio::test]
    async fn each_attempt_resolves_effort_for_its_serving_provider() {
        use swage_core::{Effort, EffortControl};

        for stream in [false, true] {
            let primary = Arc::new(EffortProbe {
                model: "primary",
                capability: Some(EffortCapability::Levels {
                    levels: vec![Effort::Low],
                    can_disable: false,
                }),
                fails: true,
                requests: StdMutex::default(),
            });
            let secondary = Arc::new(EffortProbe {
                model: "secondary",
                capability: Some(EffortCapability::Switch),
                fails: false,
                requests: StdMutex::default(),
            });
            let failover =
                FailoverProvider::with_defaults(vec![primary.clone(), secondary.clone()]);
            let mut request = completion_req();
            let original = swage_core::resolve_effort(Effort::High, &EffortCapability::None);
            request.effort = Some(original.clone());

            if stream {
                let chunks: Vec<_> = failover.stream(request.clone()).collect().await;
                assert!(chunks.iter().any(|chunk| matches!(chunk, StreamChunk::Delta { content } if content == "secondary")));
            } else {
                assert_eq!(
                    failover.complete(request.clone()).await.unwrap().content,
                    "secondary"
                );
            }
            let controls = |provider: &EffortProbe| {
                provider
                    .requests
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|request| request.effort.clone().unwrap().control)
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                controls(&primary),
                [EffortControl::Level { level: Effort::Low }]
            );
            assert_eq!(controls(&secondary), [EffortControl::Enabled]);

            // Cooldown can change the first destination on a later request.
            let snapshot = failover.provider_request_snapshot(&request, stream);
            assert_eq!(
                snapshot["body"]["effort"]["control"],
                serde_json::json!({"kind":"enabled"})
            );
            request.model = Some("secondary".into());
            failover.complete(request).await.unwrap();
            assert_eq!(secondary.requests.lock().unwrap()[1].effort, Some(original));
        }
    }

    struct CountingProbe(&'static str);

    #[async_trait]
    impl LlmProvider for CountingProbe {
        fn model_id(&self) -> &str {
            self.0
        }

        fn provider_request_snapshot(
            &self,
            _: &CompletionRequest,
            stream: bool,
        ) -> serde_json::Value {
            serde_json::json!({"provider": self.0, "stream": stream})
        }

        fn provider_request_destination(
            &self,
            _: &CompletionRequest,
            _: bool,
        ) -> Option<ProviderAttemptDestination> {
            Some(ProviderAttemptDestination {
                url: format!("https://{}.example/v1", self.0),
            })
        }

        fn effort_capability(&self, _: &str) -> Option<EffortCapability> {
            Some(EffortCapability::Levels {
                levels: vec![swage_core::Effort::Low],
                can_disable: false,
            })
        }

        fn output_limit(&self, _: &str) -> Option<u32> {
            Some(4321)
        }

        async fn count_tokens(&self, _: &CompletionRequest) -> Result<Option<u64>, ProviderError> {
            Ok(Some(42))
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("count-only probe")
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("count-only probe")
        }

        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            unreachable!("count-only probe")
        }
    }

    // A defaulted trait method is invisible to a wrapper, so delegation is
    // asserted explicitly: an unforwarded count would report None here.
    #[tokio::test]
    async fn count_tokens_delegates_to_the_first_provider_in_try_order() {
        let failover = FailoverProvider::new(
            vec![Arc::new(CountingProbe("probe"))],
            FailoverConfig::default(),
        );
        assert_eq!(
            failover.count_tokens(&completion_req()).await.unwrap(),
            Some(42)
        );
    }

    #[test]
    fn effort_capability_delegates_to_the_first_provider_in_try_order() {
        let failover = FailoverProvider::new(
            vec![Arc::new(CountingProbe("probe"))],
            FailoverConfig::default(),
        );
        assert!(failover.effort_capability("probe").is_some());
    }

    #[test]
    fn output_limit_delegates_to_the_first_provider_in_try_order() {
        let failover = FailoverProvider::new(
            vec![Arc::new(CountingProbe("probe"))],
            FailoverConfig::default(),
        );
        assert_eq!(failover.output_limit("probe"), Some(4321));
    }

    #[test]
    fn provider_request_snapshot_delegates_to_the_first_provider_in_try_order() {
        let failover = FailoverProvider::new(
            vec![Arc::new(CountingProbe("probe"))],
            FailoverConfig::default(),
        );
        assert_eq!(
            failover.provider_request_snapshot(&completion_req(), true),
            serde_json::json!({"provider": "probe", "stream": true})
        );
    }

    #[test]
    fn provider_request_snapshot_uses_the_available_provider_when_primary_is_cooled() {
        let failover = FailoverProvider::new(
            vec![
                Arc::new(CountingProbe("probe")),
                Arc::new(CountingProbe("secondary")),
            ],
            FailoverConfig::default(),
        );
        failover.set_cooldown(0);

        assert_eq!(
            failover.provider_request_snapshot(&completion_req(), true),
            serde_json::json!({"provider": "secondary", "stream": true})
        );
    }

    #[test]
    fn provider_request_destination_is_that_of_the_provider_the_snapshot_describes() {
        let failover = FailoverProvider::new(
            vec![
                Arc::new(CountingProbe("probe")),
                Arc::new(CountingProbe("secondary")),
            ],
            FailoverConfig::default(),
        );
        let destination = |failover: &FailoverProvider| {
            failover
                .provider_request_destination(&completion_req(), true)
                .map(|d| d.url)
        };
        assert_eq!(
            destination(&failover).as_deref(),
            Some("https://probe.example/v1")
        );

        failover.set_cooldown(0);

        assert_eq!(
            destination(&failover).as_deref(),
            Some("https://secondary.example/v1")
        );
    }
}
