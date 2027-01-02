//! Retry decorator for LLM providers.
//!
//! Wraps any `LlmProvider` with automatic retry using exponential backoff
//! and jitter. A rejected request can be corrected once when the provider
//! states a restriction. Only transient failures retry the same request.

use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, StreamExt, future::BoxFuture};
use swage_core::{
    CompletionRequest, CompletionResponse, EffortCapability, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};

use swage_core::{ProviderAttemptDestination, ProviderAttemptOutcome, ProviderAttemptRecord};

use crate::attribution::{AttemptId, opening_attempt};
use crate::is_context_length_refusal;
use crate::provider::{
    CallObservation, CallReport, LlmProvider, contains_user_visible_content, is_reply,
    may_forward_before_attempt_commits, spawn_stream_forwarder,
};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Why a refused request is worth sending again, changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Correction {
    /// The refusal named what to leave out. Whatever the changed request
    /// fails on is something else, and is what the caller is told.
    Stated,
    /// The refusal may have been of how the request was laid out. Where the
    /// changed request is refused as well, the caller is told of the first.
    Guessed,
}

tokio::task_local! {
    static CORRECTED: Arc<OnceLock<Correction>>;
    // Only the attempts of the call that was refused, and their snapshots,
    // use the alternative. Other calls to the same model continue to use the
    // normal request until the alternative has brought an answer.
    static TRYING: bool;
}

pub(crate) fn trying_correction() -> bool {
    TRYING.try_with(|trying| *trying).unwrap_or(false)
}

/// Captured before spawning the sender. Where a retry layer listens, an
/// adapter tells it of the correction and fails with the refusal, and that
/// layer sends the changed request as an attempt of its own. A bare adapter
/// makes the corrected request itself.
pub(crate) fn correction_reporter() -> Option<impl FnOnce(Correction)> {
    let corrected = CORRECTED.try_with(Arc::clone).ok()?;
    Some(move |correction| {
        let _ = corrected.set(correction);
    })
}

/// Go on from the `refusal` of a request for a whole reply that a
/// `correction` may put right. `resend` makes the changed request, which a
/// bare adapter sends here.
pub(crate) async fn resend_whole<T>(
    correction: Correction,
    refusal: ProviderError,
    key: Option<&str>,
    report: &CallReport<'_>,
    resend: impl Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    if let Some(corrected) = correction_reporter() {
        corrected(correction);
        return Err(refusal);
    }
    let refused = |error: &ProviderError, resending| {
        report(CallObservation::Refused {
            message: crate::provider::without_key(&error.to_string(), key),
            resending,
        });
    };
    refused(&refusal, true);
    match TRYING.scope(true, resend).await {
        Err(error) if correction == Correction::Guessed && rejects_layout(&error) => {
            refused(&error, false);
            Err(refusal)
        }
        outcome => outcome,
    }
}

/// A bare adapter has no attempt recorder to resend a corrected request.
/// Tell its reader that the first ended on `refusal`, then the new request,
/// before forwarding the second stream.
pub(crate) async fn resend_stream(
    correction: Correction,
    provider: &dyn LlmProvider,
    request: CompletionRequest,
    tx: tokio::sync::mpsc::UnboundedSender<StreamChunk>,
    refusal: StreamChunk,
) {
    let refused = |chunk: &StreamChunk, resending: Option<swage_core::RequestDeparture>| {
        let message = match chunk {
            StreamChunk::Error { message } | StreamChunk::ProviderAnomaly { message } => {
                message.clone()
            }
            StreamChunk::ProviderFailure(error) => error.to_string(),
            _ => return true,
        };
        tx.send(StreamChunk::ProviderRequestRefused { message, resending })
            .is_ok()
    };
    // Nothing told from here on is of the first request. The reader may stop
    // before it hears more of the next one, so it is given its departure now.
    let departure = swage_core::RequestDeparture::default();
    if !refused(&refusal, Some(departure.clone()))
        || tx
            .send(StreamChunk::ProviderRequestSent {
                request: TRYING
                    .sync_scope(true, || provider.provider_request_snapshot(&request, true)),
                destination: provider.provider_request_destination(&request, true),
            })
            .is_err()
    {
        return;
    }
    let mut stream = crate::departure::departing_through(&departure, || {
        TRYING.sync_scope(true, || provider.stream(request))
    });
    let mut output_started = false;
    while let Some(chunk) = stream.next().await {
        output_started |= contains_user_visible_content(&chunk);
        if !output_started && correction == Correction::Guessed && ends_on_a_rejection(&chunk) {
            if refused(&chunk, None) {
                let _ = tx.send(refusal);
            }
            return;
        }
        if tx.send(chunk).is_err() {
            return;
        }
    }
}

/// Retry configuration for `RetryProvider`.
#[derive(Debug, Clone)]
pub struct RetryConfig {
    /// Maximum number of retry attempts (not counting the initial attempt).
    pub max_retries: u32,
    /// Base delay before the first retry; doubles with each subsequent attempt.
    pub initial_backoff: Duration,
    /// Upper bound on the computed backoff delay before jitter is applied.
    pub max_backoff: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_retries: 3,
            initial_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(60),
        }
    }
}

// ---------------------------------------------------------------------------
// RetryProvider
// ---------------------------------------------------------------------------

/// `LlmProvider` decorator that retries transient failures with exponential
/// backoff and full jitter.
///
/// Permanent errors (`Auth`, `InvalidConfig`, etc.) are returned immediately
/// without retrying. `RateLimited` errors honour the provider's `retry_after`
/// hint — the decorator always waits at least that long before retrying.
///
/// For streaming, errors are retried only until an inner chunk has been
/// forwarded. Once output starts, chunks are delivered incrementally and any
/// later error terminates the stream rather than replaying the request.
pub struct RetryProvider {
    inner: Arc<dyn LlmProvider>,
    config: RetryConfig,
}

impl RetryProvider {
    /// Wrap a provider with the given retry configuration.
    ///
    /// Accepts any concrete `LlmProvider` implementation. The provider is
    /// type-erased internally so `RetryProvider` can be stored as
    /// `Arc<dyn LlmProvider>` or placed inside other decorators without
    /// propagating the concrete type through the call chain.
    pub fn new(inner: impl LlmProvider + 'static, config: RetryConfig) -> Self {
        Self {
            inner: Arc::new(inner),
            config,
        }
    }

    /// Wrap a provider with the default retry configuration (3 retries, 1 s
    /// initial backoff, 60 s max backoff).
    pub fn with_defaults(inner: impl LlmProvider + 'static) -> Self {
        Self::new(inner, RetryConfig::default())
    }

    /// Wrap an already-boxed, type-erased provider.
    ///
    /// Used by the chain builder when composing decorators (e.g.
    /// `CircuitBreakerProvider` → `RetryProvider`) without exposing concrete
    /// type parameters through the entire stack.
    pub fn new_erased(inner: Box<dyn LlmProvider>, config: RetryConfig) -> Self {
        Self {
            inner: Arc::from(inner),
            config,
        }
    }

    /// Shared backoff core: `initial × 2^attempt`, capped at `max_backoff`, with
    /// full jitter applied.
    ///
    /// Returns a value in `[0, min(initial × 2^attempt, max_backoff)]`.
    fn jittered_backoff(config: &RetryConfig, attempt: u32) -> Duration {
        // Exponential window: initial * 2^attempt, capped at max_backoff.
        let base = config
            .initial_backoff
            .saturating_mul(2u32.saturating_pow(attempt));
        let capped = base.min(config.max_backoff);

        // Full jitter: pick a uniform random fraction of the window.
        let jitter: f64 = rand::random();
        capped.mul_f64(jitter)
    }

    /// Compute the sleep duration for the given attempt number.
    ///
    /// Uses full-jitter exponential backoff:
    ///   `delay = uniform(0, min(initial * 2^attempt, max_backoff))`
    ///
    /// The result is floored at `retry_after` extracted from a `RateLimited`
    /// error, ensuring the provider's hint is always respected.
    fn compute_backoff(&self, attempt: u32, error: &ProviderError) -> Duration {
        let retry_after = if let ProviderError::RateLimited { retry_after, .. }
        | ProviderError::Overloaded { retry_after, .. } = error
        {
            *retry_after
        } else {
            None
        };

        // Honour the provider's retry-after hint — always wait at least that long.
        Self::jittered_backoff(&self.config, attempt).max(retry_after.unwrap_or(Duration::ZERO))
    }
}

/// The output limit the inner provider fills in for the model a request
/// names, when the request sets none of its own. A refused attempt of such a
/// request after which this has changed taught the provider the model's
/// limit — an undocumented model's refusal states it — so the request it
/// would send now differs from the refused one, and is sent at once as a new
/// attempt, outside the transient-retry budget and without backoff.
fn provider_output_limit(inner: &dyn LlmProvider, model: Option<&str>) -> Option<u32> {
    inner.output_limit(model.unwrap_or_else(|| inner.model_id()))
}

/// A server error or a free-form stream failure can still be a definitive
/// refusal of this input. The same decision governs retries and route health.
pub(crate) fn transient(error: &ProviderError) -> bool {
    error.is_retriable() && !is_context_length_refusal(&error.to_string())
}

pub(crate) fn stream_length_refusal(chunk: &StreamChunk) -> bool {
    match chunk {
        StreamChunk::ProviderFailure(error) => is_context_length_refusal(&error.to_string()),
        StreamChunk::Error { message } | StreamChunk::ProviderAnomaly { message } => {
            is_context_length_refusal(message)
        }
        _ => false,
    }
}

/// A different request can correct a validation failure. It cannot
/// repair a credential, or get round a call stopped by a wrapper.
fn can_correct(error: &ProviderError) -> bool {
    !matches!(
        error,
        ProviderError::Auth { .. }
            | ProviderError::KeyUnavailable { .. }
            | ProviderError::KeyRefusedBefore { .. }
            | ProviderError::ClientUnavailable { .. }
            | ProviderError::CallStopped { .. }
            | ProviderError::Redirect { .. }
    )
}

/// A template can reject the joined messages through a server error or
/// inside a successful reply. Only interpret these diagnostics while trying
/// a guessed layout. A busy server still merits a retry of the joined request.
fn rejects_layout(error: &ProviderError) -> bool {
    if is_context_length_refusal(&error.to_string()) {
        return false;
    }
    crate::http::rejects_the_request(error)
        || match error {
            ProviderError::InvalidResponse(message) => layout_diagnostic(message, false),
            _ => crate::http::server_error_body(error)
                .is_some_and(|body| layout_diagnostic(body, false)),
        }
}

pub(crate) fn layout_diagnostic(message: &str, validation: bool) -> bool {
    layout_candidate(&crate::context_length::diagnostic(message), validation)
}

pub(crate) fn layout_candidate(error: &serde_json::Value, validation: bool) -> bool {
    if crate::context_length::refused(error)
        || matches!(error["code"].as_u64(), Some(401 | 403 | 404 | 429 | 529))
    {
        return false;
    }
    let message = error["message"]
        .as_str()
        .or_else(|| error["detail"].as_str())
        .or_else(|| error.as_str())
        .unwrap_or_default();
    let text = message.to_ascii_lowercase();
    // Other size and validation errors can rule out a layout change
    // without justifying compaction (for example, an overlong tool name).
    if text.contains("context length")
        || text.contains("context window")
        || text.contains("context size")
        || text.contains("too long")
        || text.contains("too many tokens")
        || text.contains("request too large")
    {
        return false;
    }
    validation
        || text.contains("template")
        || text.contains("system message")
        || text
            .split(|c: char| !c.is_ascii_alphabetic())
            .any(|word| matches!(word, "role" | "roles"))
}

fn ends_on_a_rejection(chunk: &StreamChunk) -> bool {
    match chunk {
        StreamChunk::ProviderFailure(error) => rejects_layout(error),
        StreamChunk::Error { message } => layout_diagnostic(message, false),
        _ => false,
    }
}

/// How one call's request has been changed by the refusals it met. Each kind
/// of change is made once per call: a second is an ordinary failure.
struct Changes<E> {
    learned_limit: bool,
    corrected: bool,
    /// The next attempt is made as the correction has it. It stays so after
    /// a failure that says nothing of the correction, such as a busy server.
    trying: bool,
    /// The refusal the caller is told of should a guess be refused as well.
    first_refusal: Option<E>,
}

impl<E> Changes<E> {
    fn none() -> Self {
        Self {
            learned_limit: false,
            corrected: false,
            trying: false,
            first_refusal: None,
        }
    }

    /// `None` where the request is to be sent again at once, changed after
    /// `refusal`, which is otherwise handed back as an ordinary failure.
    fn resend(&mut self, refusal: E, limit_changed: bool, found: Option<Correction>) -> Option<E> {
        // A stated limit is what was wrong. The same request at that limit
        // comes before a guess at its layout.
        if limit_changed && !self.learned_limit {
            self.learned_limit = true;
            return None;
        }
        match found {
            Some(correction) if !self.corrected => {
                self.corrected = true;
                self.trying = true;
                if correction == Correction::Guessed {
                    self.first_refusal = Some(refusal);
                }
                None
            }
            _ => Some(refusal),
        }
    }

    /// Two refusals end the call even when the first came back as a
    /// normally retriable server error.
    fn refused_guess(&mut self, rejected: impl FnOnce() -> bool) -> Option<E> {
        if self.first_refusal.is_some() && rejected() {
            self.first_refusal.take()
        } else {
            None
        }
    }

    fn count(&self) -> u32 {
        u32::from(self.learned_limit) + u32::from(self.corrected)
    }
}

impl RetryProvider {
    /// Send a request for a whole reply, retrying on transient failures and
    /// sending it again at once where a refusal has changed it.
    async fn whole<'a, T>(
        &self,
        model: Option<&str>,
        max_tokens: Option<u32>,
        send: impl Fn() -> BoxFuture<'a, Result<T, ProviderError>>,
    ) -> Result<T, ProviderError> {
        let mut attempt = 0u32;
        let mut changes = Changes::none();
        loop {
            let limit_before = provider_output_limit(self.inner.as_ref(), model);
            let corrected = Arc::new(OnceLock::new());
            let mut failure = match CORRECTED
                .scope(corrected.clone(), TRYING.scope(changes.trying, send()))
                .await
            {
                Ok(response) => return Ok(response),
                Err(error) => error,
            };
            if is_context_length_refusal(&failure.to_string()) {
                return Err(failure);
            }
            if can_correct(&failure) {
                let limit_changed = max_tokens.is_none()
                    && provider_output_limit(self.inner.as_ref(), model) != limit_before;
                match changes.resend(failure, limit_changed, corrected.get().copied()) {
                    None => continue,
                    Some(ordinary) => failure = ordinary,
                }
            }
            if let Some(first) = changes.refused_guess(|| rejects_layout(&failure)) {
                return Err(first);
            }
            if !failure.is_retriable() || attempt >= self.config.max_retries {
                return Err(failure);
            }
            tokio::time::sleep(self.compute_backoff(attempt, &failure)).await;
            attempt += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// LlmProvider implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl LlmProvider for RetryProvider {
    fn model_id(&self) -> &str {
        self.inner.model_id()
    }

    fn configured_provider_id(&self) -> Option<&str> {
        self.inner.configured_provider_id()
    }

    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        self.inner.provider_request_snapshot(request, stream)
    }

    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        self.inner.provider_request_destination(request, stream)
    }

    fn sends_requests(&self, request: &CompletionRequest) -> bool {
        self.inner.sends_requests(request)
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        self.inner.effort_capability(model)
    }

    fn output_limit(&self, model: &str) -> Option<u32> {
        self.inner.output_limit(model)
    }

    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        // An advisory read: on failure the caller falls back to its own
        // estimate, so retry ceremony would only delay that fallback.
        self.inner.count_tokens(request).await
    }

    /// Send a completion request, retrying on transient failures.
    ///
    /// Token usage from failed attempts is not accumulated — only the
    /// successful response's usage is returned to the caller.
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
        let (model, max_tokens) = (request.model.clone(), request.max_tokens);
        self.whole(model.as_deref(), max_tokens, || {
            self.inner.complete_reporting(request.clone(), report)
        })
        .await
    }

    /// Send a tool-completion request, retrying on transient failures.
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
        let (model, max_tokens) = (request.model.clone(), request.max_tokens);
        self.whole(model.as_deref(), max_tokens, || {
            self.inner
                .complete_with_tools_reporting(request.clone(), report)
        })
        .await
    }

    /// Start a streaming completion, retrying errors that precede all output.
    ///
    /// Content and live progress chunks are forwarded as they arrive. Usage
    /// and completion are held until the attempt commits, so accounting from a
    /// discarded attempt cannot escape. After the first content chunk is
    /// forwarded, a later error is terminal and the request is not replayed.
    /// Dropping the returned stream cancels an active attempt or retry wait.
    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let inner = Arc::clone(&self.inner);
        let config = self.config.clone();
        let provider = inner.model_id().to_string();
        spawn_stream_forwarder(move |tx| async move {
            // A provider that sends nothing answers with its reason, which no
            // retry changes.
            let sends = inner.sends_requests(&request);
            let mut attempt = 0u32;
            let mut active_retry: Option<u32> = None;
            let mut changes = Changes::none();

            loop {
                if tx.is_closed() {
                    return;
                }
                let limit_before = provider_output_limit(inner.as_ref(), request.model.as_deref());
                let trying = changes.trying;
                let snapshot =
                    TRYING.sync_scope(trying, || inner.provider_request_snapshot(&request, true));
                let mut attempt_record = ProviderAttemptRecord {
                    provider: snapshot["provider"]
                        .as_str()
                        .unwrap_or("generic")
                        .to_owned(),
                    provider_id: inner.configured_provider_id().map(str::to_owned),
                    contributed_output: false,
                    contributed_reply: false,
                    reply_undecided: false,
                    model_id: snapshot["body"]["model"]
                        .as_str()
                        .or(request.model.as_deref())
                        .unwrap_or_else(|| inner.model_id())
                        .to_owned(),
                    route_id: "direct".into(),
                    destination: inner.provider_request_destination(&request, true),
                    request: Some(snapshot),
                    id: format!("{:032x}", rand::random::<u128>()),
                    round: 0,
                    attempt: attempt + changes.count() + 1,
                    started_at_ms: now_ms(),
                    ended_at_ms: None,
                    outcome: ProviderAttemptOutcome::Outstanding,
                    usage: None,
                    error: None,
                };
                if tx
                    .send(StreamChunk::ProviderAttempt(attempt_record.clone()))
                    .is_err()
                {
                    return;
                }
                if tx.is_closed() {
                    return;
                }
                // Everything beneath, down to what stands around the
                // request, reads this attempt's name as its record has it.
                let corrected = Arc::new(OnceLock::new());
                let mut stream = opening_attempt(AttemptId(attempt_record.id.clone()), || {
                    CORRECTED.sync_scope(corrected.clone(), || {
                        TRYING.sync_scope(trying, || inner.stream(request.clone()))
                    })
                });
                let mut usage = crate::CallUsage::default();
                let mut output_started = false;
                let mut pending_chunks = Vec::new();
                let mut failure = None;
                // Whether this attempt's request left, until the adapter
                // says it never reached its endpoint.
                let mut left = sends;
                // The reply text this attempt has told the caller it holds.
                let mut held_text = swage_core::ReportedHeldText::default();

                while let Some(chunk) = tokio::select! {
                    () = tx.closed() => return,
                    chunk = stream.next() => chunk,
                } {
                    match &chunk {
                        StreamChunk::Usage(increment) => {
                            usage.add_increment(increment);
                            attempt_record.usage = usage.totals();
                            if tx
                                .send(StreamChunk::ProviderAttempt(attempt_record.clone()))
                                .is_err()
                            {
                                return;
                            }
                        }
                        StreamChunk::ProviderResponseWitness(witness)
                            if attempt_record.ended_at_ms.is_none() =>
                        {
                            let mut changed = false;
                            if let Some(totals) = &witness.usage {
                                usage.report_totals(totals);
                                let reported = usage.totals();
                                changed = reported != attempt_record.usage;
                                attempt_record.usage = reported;
                            }
                            if let Some(model) =
                                witness.model.as_deref().filter(|model| !model.is_empty())
                                && attempt_record.model_id != model
                            {
                                attempt_record.model_id = model.to_owned();
                                changed = true;
                            }
                            if changed
                                && tx
                                    .send(StreamChunk::ProviderAttempt(attempt_record.clone()))
                                    .is_err()
                            {
                                return;
                            }
                        }
                        StreamChunk::ProviderFailure(error) => {
                            settle_attempt(&tx, &mut attempt_record, left, Some(error.to_string()));
                        }
                        StreamChunk::ProviderClientUnavailable { message } => {
                            settle_attempt(&tx, &mut attempt_record, false, Some(message.clone()));
                        }
                        // A request its caller withdrew in flight was
                        // interrupted, as the caller records it, whichever
                        // of the two settles it first.
                        StreamChunk::ProviderCallStopped {
                            message,
                            sent: true,
                        } if crate::withdrawal::current()
                            .is_some_and(|withdrawn| withdrawn.is_cancelled()) =>
                        {
                            settle_attempt_as(
                                &tx,
                                &mut attempt_record,
                                ProviderAttemptOutcome::Interrupted,
                                Some(message.clone()),
                            );
                        }
                        StreamChunk::ProviderCallStopped { message, sent } => {
                            settle_attempt(&tx, &mut attempt_record, *sent, Some(message.clone()));
                        }
                        StreamChunk::ProviderRequestNotSent => left = false,
                        StreamChunk::Error { message }
                        | StreamChunk::ProviderRedirected { message }
                        | StreamChunk::ProviderAnomaly { message } => {
                            settle_attempt(&tx, &mut attempt_record, left, Some(message.clone()));
                        }
                        StreamChunk::Done { .. } => {
                            settle_attempt(&tx, &mut attempt_record, sends, None)
                        }
                        _ => {}
                    }
                    match chunk {
                        // The adapter's account of what this attempt sent
                        // replaces the snapshot the record opened with.
                        StreamChunk::ProviderRequestSent {
                            request,
                            destination,
                        } => {
                            if attempt_record.ended_at_ms.is_none() {
                                if let Some(model) = request["body"]["model"]
                                    .as_str()
                                    .or_else(|| request["model_id"].as_str())
                                {
                                    attempt_record.model_id = model.to_owned();
                                }
                                attempt_record.request = Some(request);
                                attempt_record.destination =
                                    destination.or(attempt_record.destination);
                                if tx
                                    .send(StreamChunk::ProviderAttempt(attempt_record.clone()))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                        StreamChunk::Error { .. }
                        | StreamChunk::ProviderAnomaly { .. }
                        | StreamChunk::ProviderFailure(_)
                            if !output_started =>
                        {
                            failure = Some(chunk);
                            break;
                        }
                        StreamChunk::ProviderClientUnavailable { .. }
                        | StreamChunk::ProviderRedirected { .. }
                        | StreamChunk::ProviderCallStopped { .. } => {
                            failure = Some(chunk);
                            break;
                        }
                        // Folded into the attempt's record.
                        StreamChunk::ProviderRequestNotSent => {}
                        StreamChunk::ProviderAnomaly { .. }
                        | StreamChunk::Error { .. }
                        | StreamChunk::ProviderFailure(_) => {
                            let _ = tx.send(chunk);
                            return;
                        }
                        chunk => {
                            held_text.follow(&chunk);
                            let commits = !output_started && contains_user_visible_content(&chunk);
                            let replies = !attempt_record.contributed_reply && is_reply(&chunk);
                            if commits || replies {
                                attempt_record.contributed_output = true;
                                attempt_record.contributed_reply |= replies;
                                if tx
                                    .send(StreamChunk::ProviderAttempt(attempt_record.clone()))
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            if output_started {
                                if tx.send(chunk).is_err() {
                                    return;
                                }
                            } else if commits {
                                output_started = true;
                                if let Some(retry_attempt) = active_retry.take()
                                    && tx
                                        .send(StreamChunk::ProviderRetrySettled {
                                            attempt: retry_attempt,
                                            max_retries: config.max_retries,
                                            provider: provider.clone(),
                                            success: true,
                                        })
                                        .is_err()
                                {
                                    return;
                                }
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

                let Some(terminal) = failure else {
                    settle_attempt(&tx, &mut attempt_record, left, None);
                    if let Some(retry_attempt) = active_retry.take()
                        && tx
                            .send(StreamChunk::ProviderRetrySettled {
                                attempt: retry_attempt,
                                max_retries: config.max_retries,
                                provider: provider.clone(),
                                success: true,
                            })
                            .is_err()
                    {
                        return;
                    }
                    for pending_chunk in pending_chunks {
                        if tx.send(pending_chunk).is_err() {
                            return;
                        }
                    }
                    return;
                };

                // The attempt failed, so what it held is not the reply's:
                // the caller is told before anything follows the failure.
                if let Some(let_go) = held_text.let_go()
                    && tx.send(let_go).is_err()
                {
                    return;
                }

                let too_long = stream_length_refusal(&terminal);
                let terminal = if !too_long
                    && matches!(
                        terminal,
                        StreamChunk::Error { .. }
                            | StreamChunk::ProviderFailure(ProviderError::HttpError { .. })
                    ) {
                    let limit_changed = request.max_tokens.is_none()
                        && provider_output_limit(inner.as_ref(), request.model.as_deref())
                            != limit_before;
                    match changes.resend(terminal, limit_changed, corrected.get().copied()) {
                        None => continue,
                        Some(ordinary) => ordinary,
                    }
                } else {
                    terminal
                };

                // Every attempt keeps its actual error in the record. Only
                // this one decides normal retries and what is shown.
                let first = changes.refused_guess(|| !too_long && ends_on_a_rejection(&terminal));
                let permanent = too_long
                    || first.is_some()
                    || match &terminal {
                        StreamChunk::ProviderFailure(error) => !error.is_retriable(),
                        StreamChunk::ProviderClientUnavailable { .. }
                        | StreamChunk::ProviderRedirected { .. }
                        | StreamChunk::ProviderCallStopped { .. } => true,
                        _ => false,
                    };
                if attempt >= config.max_retries || !sends || permanent {
                    if let Some(retry_attempt) = active_retry.take()
                        && tx
                            .send(StreamChunk::ProviderRetrySettled {
                                attempt: retry_attempt,
                                max_retries: config.max_retries,
                                provider: provider.clone(),
                                success: false,
                            })
                            .is_err()
                    {
                        return;
                    }
                    let _ = tx.send(first.unwrap_or(terminal));
                    return;
                }

                attempt += 1;
                active_retry = Some(attempt);
                let delay = RetryProvider::jittered_backoff(&config, attempt - 1);
                if tx
                    .send(StreamChunk::ProviderRetryStarted {
                        attempt,
                        max_retries: config.max_retries,
                        provider: provider.clone(),
                        wait_ms: delay.as_millis().min(u128::from(u64::MAX)) as u64,
                    })
                    .is_err()
                {
                    return;
                }
                tokio::select! {
                    () = tx.closed() => return,
                    () = tokio::time::sleep(delay) => {}
                }
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

fn settle_attempt(
    tx: &tokio::sync::mpsc::UnboundedSender<StreamChunk>,
    record: &mut ProviderAttemptRecord,
    sent: bool,
    error: Option<String>,
) {
    let outcome = if !sent {
        ProviderAttemptOutcome::NotSent
    } else if error.is_some() {
        ProviderAttemptOutcome::Failed
    } else {
        ProviderAttemptOutcome::Succeeded
    };
    settle_attempt_as(tx, record, outcome, error);
}

/// Settle `record` on `outcome`, once.
fn settle_attempt_as(
    tx: &tokio::sync::mpsc::UnboundedSender<StreamChunk>,
    record: &mut ProviderAttemptRecord,
    outcome: ProviderAttemptOutcome,
    error: Option<String>,
) {
    if record.ended_at_ms.is_some() {
        return;
    }
    record.ended_at_ms = Some(now_ms());
    record.outcome = outcome;
    record.error = error;
    let _ = tx.send(StreamChunk::ProviderAttempt(record.clone()));
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use std::task::{Context, Poll};

    use async_trait::async_trait;
    use futures::{SinkExt, StreamExt};
    use swage_core::{FinishReason, ProviderResponseWitness, TokenUsage};

    use super::*;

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
        chunks: Mutex<Option<futures::channel::mpsc::UnboundedReceiver<StreamChunk>>>,
        dropped: Arc<AtomicBool>,
    }

    impl ControlledProvider {
        fn new() -> (
            Self,
            futures::channel::mpsc::UnboundedSender<StreamChunk>,
            Arc<AtomicBool>,
        ) {
            let (tx, rx) = futures::channel::mpsc::unbounded();
            let dropped = Arc::new(AtomicBool::new(false));
            (
                Self {
                    chunks: Mutex::new(Some(rx)),
                    dropped: Arc::clone(&dropped),
                },
                tx,
                dropped,
            )
        }
    }

    #[async_trait]
    impl LlmProvider for ControlledProvider {
        fn model_id(&self) -> &str {
            "controlled"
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

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// A retry config with zero backoff durations so tests don't sleep.
    fn zero_backoff() -> RetryConfig {
        RetryConfig {
            max_retries: 3,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        }
    }

    struct ErrorEndpoint {
        base_url: String,
        calls: Arc<std::sync::atomic::AtomicUsize>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for ErrorEndpoint {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl ErrorEndpoint {
        async fn start(statuses: Vec<u16>, body: &'static str) -> Self {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let received_calls = Arc::clone(&calls);
            let task = tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = Vec::new();
                    let mut buffer = [0; 4096];
                    loop {
                        let read = socket.read(&mut buffer).await.unwrap();
                        assert_ne!(read, 0, "request must finish before the client disconnects");
                        request.extend_from_slice(&buffer[..read]);
                        if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                        {
                            let headers = std::str::from_utf8(&request[..end]).unwrap();
                            let content_length = headers
                                .lines()
                                .filter_map(|line| line.split_once(':'))
                                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                                .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
                            if request.len() >= end + 4 + content_length {
                                break;
                            }
                        }
                    }
                    let call = received_calls.fetch_add(1, Ordering::SeqCst);
                    let status = statuses[call.min(statuses.len() - 1)];
                    let content_type = if body.starts_with("data:") || body.starts_with("event:") {
                        "text/event-stream"
                    } else {
                        "application/json"
                    };
                    let response = format!(
                        "HTTP/1.1 {status} Rejected\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    socket.write_all(response.as_bytes()).await.unwrap();
                    socket.shutdown().await.unwrap();
                }
            });
            Self {
                base_url,
                calls,
                task,
            }
        }
    }

    fn http_provider(adapter: &str, base_url: &str) -> Box<dyn LlmProvider> {
        let config = crate::ProviderConfig::new("test-key", "unserved-model", base_url)
            .with_provider_id(format!("office: backup {adapter}"));
        match adapter {
            "openai" => Box::new(crate::openai::OpenAiProvider::from_config(config)),
            "responses" => Box::new(crate::responses::ResponsesProvider::from_config(config)),
            "anthropic" => Box::new(crate::anthropic::AnthropicProvider::from_config(config)),
            "google" => Box::new(crate::google::GoogleProvider::from_config(config)),
            _ => panic!("unknown test adapter: {adapter}"),
        }
    }

    // Attempt records, and when each attempt's request left, are asserted
    // through the gateway's stored turn. These tests pin retry control,
    // progress and content independently of that trail.
    fn progress_and_output(
        stream: Pin<Box<dyn Stream<Item = StreamChunk> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        Box::pin(stream.filter(|chunk| {
            futures::future::ready(!matches!(
                chunk,
                StreamChunk::ProviderAttempt(_) | StreamChunk::ProviderRequestHeld(_)
            ))
        }))
    }

    async fn http_error_chunks(adapter: &str, endpoint: &ErrorEndpoint) -> Vec<StreamChunk> {
        let retry =
            RetryProvider::new_erased(http_provider(adapter, &endpoint.base_url), zero_backoff());
        tokio::time::timeout(
            Duration::from_secs(5),
            progress_and_output(retry.stream(completion_req())).collect(),
        )
        .await
        .expect("the local HTTP rejection must terminate the stream")
    }

    async fn assert_permanent_http_rejections(adapter: &str) {
        let body = r#"{"error":{"code":"model_not_found","type":"not_found_error","message":"Unknown model; HTTP error 503: do not retry"}}"#;
        for status in (400..500).filter(|status| !matches!(status, 401 | 408 | 409 | 429)) {
            let endpoint = ErrorEndpoint::start(vec![status], body).await;
            let chunks = http_error_chunks(adapter, &endpoint).await;
            assert_eq!(
                endpoint.calls.load(Ordering::SeqCst),
                1,
                "{adapter}: HTTP {status} must make exactly one request: {chunks:?}"
            );
            assert_eq!(
                chunks,
                vec![StreamChunk::ProviderFailure(ProviderError::HttpError {
                    status,
                    body: body.into(),
                })],
                "{adapter}: permanent rejection must preserve the error without retry events"
            );
        }
    }

    #[tokio::test]
    async fn a_provider_that_sends_nothing_is_recorded_as_not_sent_and_not_retried() {
        let reason = "provider 'remote' refuses to send its credential in plaintext";
        let retry = RetryProvider::new(
            crate::UnsupportedLlmProvider::for_model(reason, "remote-model"),
            zero_backoff(),
        );
        let chunks: Vec<StreamChunk> = tokio::time::timeout(
            Duration::from_secs(5),
            retry.stream(completion_req()).collect(),
        )
        .await
        .expect("the refusal must terminate the stream");

        let attempts: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::ProviderAttempt(record) => Some(record),
                _ => None,
            })
            .collect();
        let settled = attempts.last().expect("the attempt is recorded");
        assert!(
            attempts.iter().all(|record| record.id == settled.id),
            "a refusal must not be retried: {attempts:?}"
        );
        assert_eq!(settled.outcome, ProviderAttemptOutcome::NotSent);
        assert_eq!(settled.error.as_deref(), Some(reason));
        assert_eq!(
            chunks.last(),
            Some(&StreamChunk::Error {
                message: reason.to_owned()
            })
        );
    }

    /// Serves its stream from a task of its own, as an adapter does, and
    /// answers with the attempt that task finds it is serving.
    struct NamesItsAttempt;

    #[async_trait]
    impl LlmProvider for NamesItsAttempt {
        fn model_id(&self) -> &str {
            "naming"
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("streaming-only")
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("streaming-only")
        }

        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            crate::provider::spawn_stream_forwarder(|tx| async move {
                let attempt = crate::attribution::current_attempt();
                let _ = tx.send(StreamChunk::Delta {
                    content: attempt.map(|attempt| attempt.0).unwrap_or_default(),
                });
                let _ = tx.send(StreamChunk::Done {
                    finish_reason: None,
                });
            })
        }
    }

    #[tokio::test]
    async fn what_serves_a_stream_attempt_reads_the_name_its_record_has() {
        let retry = RetryProvider::new(NamesItsAttempt, zero_backoff());
        let chunks: Vec<StreamChunk> = retry.stream(completion_req()).collect().await;

        let recorded = chunks
            .iter()
            .find_map(|chunk| match chunk {
                StreamChunk::ProviderAttempt(record) => Some(record.id.clone()),
                _ => None,
            })
            .expect("the attempt is recorded");
        let read = chunks
            .iter()
            .find_map(|chunk| match chunk {
                StreamChunk::Delta { content } => Some(content.clone()),
                _ => None,
            })
            .expect("the provider answered");
        assert_eq!(read, recorded, "{chunks:?}");
    }

    #[tokio::test]
    async fn unavailable_client_settles_once_as_not_sent_across_routes() {
        let (primary, mut primary_chunks, _) = ControlledProvider::new();
        let (fallback, _fallback_chunks, _) = ControlledProvider::new();
        let message = ProviderError::ClientUnavailable {
            provider: "primary".into(),
            message: "no CA certificates".into(),
        }
        .to_string();
        primary_chunks
            .send(StreamChunk::ProviderClientUnavailable {
                message: message.clone(),
            })
            .await
            .unwrap();

        let provider = crate::failover::FailoverProvider::with_defaults(vec![
            Arc::new(RetryProvider::new(primary, zero_backoff())),
            Arc::new(RetryProvider::new(fallback, zero_backoff())),
        ]);
        let chunks: Vec<_> = tokio::time::timeout(
            Duration::from_secs(5),
            provider.stream(completion_req()).collect(),
        )
        .await
        .expect("a local client failure must terminate the stream");

        let [
            StreamChunk::ProviderAttempt(open),
            StreamChunk::ProviderAttempt(settled),
            StreamChunk::ProviderClientUnavailable { message: terminal },
        ] = chunks.as_slice()
        else {
            panic!("expected a single attempt and the original error, got {chunks:?}");
        };
        assert_eq!(open.outcome, ProviderAttemptOutcome::Outstanding);
        assert_eq!(open.id, settled.id);
        assert_eq!(settled.outcome, ProviderAttemptOutcome::NotSent);
        assert_eq!(settled.error.as_deref(), Some(message.as_str()));
        assert_eq!(terminal, &message);
    }

    #[tokio::test]
    async fn stream_permanent_http_rejections_openai() {
        assert_permanent_http_rejections("openai").await;
    }

    #[tokio::test]
    async fn stream_permanent_http_rejections_responses() {
        assert_permanent_http_rejections("responses").await;
    }

    #[tokio::test]
    async fn stream_permanent_http_rejections_anthropic() {
        assert_permanent_http_rejections("anthropic").await;
    }

    #[tokio::test]
    async fn stream_permanent_http_rejections_google() {
        assert_permanent_http_rejections("google").await;
    }

    #[tokio::test]
    async fn stream_authentication_rejection_is_permanent() {
        for (status, body) in [
            (401, r#"{"error":{"message":"HTTP error 503: try again"}}"#),
            (
                400,
                r#"{"error":{"details":[{"reason":"API_KEY_INVALID"}]}}"#,
            ),
        ] {
            for adapter in ["openai", "responses", "anthropic", "google"] {
                let endpoint = ErrorEndpoint::start(vec![status], body).await;
                let chunks = http_error_chunks(adapter, &endpoint).await;
                assert_eq!(
                    endpoint.calls.load(Ordering::SeqCst),
                    1,
                    "{adapter}: authentication failure must stop after one request: {chunks:?}"
                );
                assert_eq!(
                    chunks,
                    vec![StreamChunk::ProviderFailure(ProviderError::Auth {
                        model: None,
                        provider: format!("office: backup {adapter}"),
                    })],
                    "the error names the configured route, not the response body"
                );
            }
        }
    }

    #[tokio::test]
    async fn streamed_key_errors_stop_once_and_leave_the_breaker_closed() {
        use crate::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerProvider};
        for (adapter, frame) in [
            (
                "anthropic",
                "data: {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\"}}\n\n",
            ),
            (
                "responses",
                "data: {\"error\":{\"code\":\"invalid_api_key\"}}\n\n",
            ),
            (
                "openai",
                "data: {\"error\":{\"code\":401,\"message\":\"test-key\"}}\n\n",
            ),
            (
                "openai",
                "data: {\"error\":{\"code\":\"invalid_api_key\"},\"choices\":[{}]}\n\n",
            ),
            (
                "responses",
                "event: error\ndata: {\"code\":\"invalid_api_key\",\"message\":\"test-key\"}\n\n",
            ),
            (
                "responses",
                "data: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":\"401\"},\"usage\":{\"input_tokens\":12,\"output_tokens\":0}}}\n\n",
            ),
            (
                "anthropic",
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"test-key\"}}\n\n",
            ),
            (
                "google",
                "data: {\"error\":{\"status\":\"UNAUTHENTICATED\",\"message\":\"test-key\"}}\n\n",
            ),
            (
                "google",
                "data: {\"error\":{\"code\":403,\"details\":[{\"reason\":\"API_KEY_SERVICE_BLOCKED\"}]}}\n\n",
            ),
        ] {
            let endpoint = ErrorEndpoint::start(vec![200], frame).await;
            let breaker = CircuitBreakerProvider::new(
                http_provider(adapter, &endpoint.base_url),
                CircuitBreakerConfig::new(1, Duration::from_secs(60)).unwrap(),
            );
            let retry = RetryProvider::new_erased(Box::new(breaker), zero_backoff());
            // A second, independent turn can still reach this provider.
            for expected in 1..=2 {
                let chunks: Vec<_> = retry.stream(completion_req()).collect().await;
                assert_eq!(
                    endpoint.calls.load(Ordering::SeqCst),
                    expected,
                    "{adapter}: {chunks:?}"
                );
                assert!(
                    matches!(chunks.last(), Some(StreamChunk::ProviderFailure(ProviderError::Auth { provider, .. })) if provider == &format!("office: backup {adapter}")),
                    "{chunks:?}"
                );
                assert!(
                    !chunks
                        .iter()
                        .any(|chunk| matches!(chunk, StreamChunk::ProviderRetryStarted { .. }))
                );
                if frame.contains("input_tokens") {
                    assert!(chunks.iter().any(|chunk| matches!(chunk, StreamChunk::ProviderAttempt(attempt) if attempt.usage.as_ref().and_then(|u| u.input_tokens) == Some(12))));
                }
            }
        }
    }

    #[tokio::test]
    async fn streamed_key_errors_without_an_envelope_stop_every_adapter() {
        for adapter in ["google", "openai", "responses", "anthropic"] {
            for frame in [
                "data: {\"type\":\"authentication_error\",\"message\":\"invalid login\"}\n\n",
                "data: {\"details\":[{\"reason\":\"API_KEY_INVALID\"}]}\n\n",
            ] {
                let endpoint = ErrorEndpoint::start(vec![200], frame).await;
                let chunks = http_error_chunks(adapter, &endpoint).await;
                assert!(
                    matches!(
                        chunks.last(),
                        Some(StreamChunk::ProviderFailure(ProviderError::Auth { .. }))
                    ),
                    "{adapter}: {chunks:?}"
                );
                assert_eq!(endpoint.calls.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[tokio::test]
    async fn restricted_keys_are_refused_in_completions_and_streams() {
        let feature = r#"{"error":{"status":"INVALID_ARGUMENT","message":"This API key cannot use summaries"}}"#;
        assert!(!crate::http::key_refused(403, feature));
        let body = r#"{"error":{"code":403,"message":"test-key","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_SERVICE_BLOCKED"}]}}"#;
        for adapter in ["google", "openai", "responses", "anthropic"] {
            let endpoint = ErrorEndpoint::start(vec![403], body).await;
            let chunks = http_error_chunks(adapter, &endpoint).await;
            assert!(
                matches!(
                    chunks.as_slice(),
                    [StreamChunk::ProviderFailure(ProviderError::Auth { .. })]
                ),
                "{chunks:?}"
            );
            assert_eq!(endpoint.calls.load(Ordering::SeqCst), 1);
            for status in [200, 403] {
                let endpoint = ErrorEndpoint::start(vec![status], body).await;
                let retry = RetryProvider::new_erased(
                    http_provider(adapter, &endpoint.base_url),
                    zero_backoff(),
                );
                assert!(matches!(
                    retry.complete(completion_req()).await,
                    Err(ProviderError::Auth { .. })
                ));
                assert_eq!(endpoint.calls.load(Ordering::SeqCst), 1);
            }
        }
    }

    #[tokio::test]
    async fn context_refusals_in_successful_http_replies_reach_the_caller_once() {
        for (adapter, body) in [
            (
                "anthropic",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 50000 tokens > 40000 maximum"}}"#,
            ),
            (
                "google",
                r#"{"error":{"code":400,"message":"The input token count (41000) exceeds the maximum number of tokens allowed (40960).","status":"INVALID_ARGUMENT"}}"#,
            ),
            (
                "responses",
                r#"{"error":{"code":"context_length_exceeded","message":"Invalid request"}}"#,
            ),
        ] {
            let endpoint = ErrorEndpoint::start(vec![200], body).await;
            let retry = RetryProvider::new_erased(
                http_provider(adapter, &endpoint.base_url),
                zero_backoff(),
            );
            let error = retry.complete(completion_req()).await.unwrap_err();
            assert!(
                is_context_length_refusal(&error.to_string()),
                "{adapter}: {error}"
            );
            assert_eq!(endpoint.calls.load(Ordering::SeqCst), 1);
        }

        let frame = "data: {\"type\":\"response.failed\",\"response\":{\"status\":\"failed\",\"error\":{\"code\":\"context_length_exceeded\",\"message\":\"Invalid request\"}}}\n\n";
        let endpoint = ErrorEndpoint::start(vec![200], frame).await;
        let chunks = http_error_chunks("responses", &endpoint).await;
        assert!(
            matches!(chunks.last(), Some(StreamChunk::Error { message }) if is_context_length_refusal(message)),
            "{chunks:?}"
        );
        assert_eq!(endpoint.calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stream_unrecognised_errors_keep_retrying() {
        for message in [
            "connection reset by peer",
            "body mentions HTTP error 400: unknown model",
            "HTTP error 400: unknown model",
            "provider example refused the key it was sent, or wants one and was sent none",
            "HTTP error 4000: malformed status",
            "HTTP error 400 : malformed separator",
            "HTTP error xyz: malformed status",
        ] {
            let provider = SequencedStreamProvider {
                call_count: Arc::new(Mutex::new(0)),
                attempts: Mutex::new(vec![
                    vec![StreamChunk::Error {
                        message: message.into()
                    }];
                    4
                ]),
            };
            let calls = Arc::clone(&provider.call_count);
            let retry = RetryProvider::new(provider, zero_backoff());
            let chunks: Vec<_> = retry.stream(completion_req()).collect().await;
            assert_eq!(
                *calls.lock().unwrap(),
                4,
                "unrecognised error must retain retries: {message}: {chunks:?}"
            );
            assert_eq!(
                chunks
                    .iter()
                    .filter(|chunk| matches!(chunk, StreamChunk::ProviderRetryStarted { .. }))
                    .count(),
                3
            );
            assert!(
                matches!(chunks.last(), Some(StreamChunk::Error { message: error }) if error == message)
            );
        }
    }

    #[tokio::test]
    async fn stream_transient_http_rejections_keep_retrying() {
        // A permanent-looking code and embedded status must not override the HTTP status.
        let body =
            r#"{"error":{"code":"model_not_found","message":"HTTP error 400: unknown model"}}"#;
        for adapter in ["openai", "responses", "anthropic", "google"] {
            for status in [408, 409, 429, 500, 501, 502, 503, 504, 529, 599] {
                let endpoint = ErrorEndpoint::start(vec![status], body).await;
                let chunks = http_error_chunks(adapter, &endpoint).await;
                assert_eq!(
                    endpoint.calls.load(Ordering::SeqCst),
                    4,
                    "{adapter}: HTTP {status} must retain all three retries: {chunks:?}"
                );
                assert_eq!(
                    chunks
                        .iter()
                        .filter(|chunk| matches!(chunk, StreamChunk::ProviderRetryStarted { .. }))
                        .count(),
                    3
                );
                let Some(StreamChunk::Error { message }) = chunks.last() else {
                    panic!("{adapter}: HTTP {status} must produce a terminal error");
                };
                match status {
                    429 => assert_eq!(
                        message,
                        &format!("rate limited by provider office: backup {adapter}")
                    ),
                    529 => assert_eq!(
                        message,
                        &format!("provider office: backup {adapter} overloaded: {body}")
                    ),
                    _ => {}
                }
            }
        }
    }

    #[tokio::test]
    async fn stream_permanent_http_error_settles_prior_retry() {
        let body = r#"{"error":{"code":"model_not_found"}}"#;
        for adapter in ["openai", "responses", "anthropic", "google"] {
            let endpoint = ErrorEndpoint::start(vec![503, 400], body).await;
            let chunks = http_error_chunks(adapter, &endpoint).await;
            assert_eq!(
                endpoint.calls.load(Ordering::SeqCst),
                2,
                "{adapter}: the permanent second rejection must stop further requests: {chunks:?}"
            );
            assert!(
                matches!(chunks.as_slice(), [
                StreamChunk::ProviderRetryStarted { attempt: 1, .. },
                StreamChunk::ProviderRetrySettled { attempt: 1, success: false, .. },
                StreamChunk::ProviderFailure(ProviderError::HttpError { status: 400, body: actual }),
            ] if actual == body),
                "{adapter}: settle the active retry before forwarding its terminal error: {chunks:?}"
            );
        }
    }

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

    fn ok_completion() -> CompletionResponse {
        CompletionResponse {
            content: "success".into(),
            usage: Some(TokenUsage::new(10, 5)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        }
    }

    // -----------------------------------------------------------------------
    // FailN — mock provider that fails exactly N times then succeeds.
    // -----------------------------------------------------------------------

    struct FailN {
        /// Total calls made across all methods.
        call_count: Arc<Mutex<u32>>,
        fail_count: u32,
        error: ProviderError,
        before_retry_snapshot: Option<Box<dyn Fn() + Send + Sync>>,
    }

    impl FailN {
        fn new(fail_count: u32, error: ProviderError) -> Self {
            Self {
                call_count: Arc::new(Mutex::new(0)),
                fail_count,
                error,
                before_retry_snapshot: None,
            }
        }
    }

    #[async_trait]
    impl LlmProvider for FailN {
        fn model_id(&self) -> &str {
            "mock"
        }

        fn provider_request_snapshot(&self, _: &CompletionRequest, _: bool) -> serde_json::Value {
            if *self.call_count.lock().unwrap() > 0
                && let Some(pause) = &self.before_retry_snapshot
            {
                pause();
            }
            serde_json::json!({})
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            let mut n = self.call_count.lock().unwrap();
            *n += 1;
            if *n <= self.fail_count {
                Err(self.error.clone())
            } else {
                Ok(ok_completion())
            }
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            let mut n = self.call_count.lock().unwrap();
            *n += 1;
            if *n <= self.fail_count {
                Err(self.error.clone())
            } else {
                Ok(ToolCompletionResponse {
                    content: "success".into(),
                    usage: Some(TokenUsage::new(10, 5)),
                    finish_reason: FinishReason::Stop,
                    cost: None,
                    tool_calls: vec![],
                    model: None,
                    upstream: None,
                })
            }
        }

        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            let mut n = self.call_count.lock().unwrap();
            *n += 1;
            if *n <= self.fail_count {
                Box::pin(futures::stream::iter(vec![StreamChunk::Error {
                    message: "transient stream error".into(),
                }]))
            } else {
                Box::pin(futures::stream::iter(vec![
                    StreamChunk::Delta {
                        content: "hello".into(),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ]))
            }
        }
    }

    // -----------------------------------------------------------------------
    // AlwaysFail — mock that never succeeds, used to test exhaustion paths.
    // -----------------------------------------------------------------------

    struct AlwaysFail {
        call_count: Arc<Mutex<u32>>,
        error: ProviderError,
    }

    struct SequencedStreamProvider {
        call_count: Arc<Mutex<u32>>,
        attempts: Mutex<Vec<Vec<StreamChunk>>>,
    }

    #[async_trait]
    impl LlmProvider for SequencedStreamProvider {
        fn model_id(&self) -> &str {
            "sequenced-stream"
        }

        fn provider_request_destination(
            &self,
            _: &CompletionRequest,
            _: bool,
        ) -> Option<ProviderAttemptDestination> {
            Some(ProviderAttemptDestination {
                url: "https://provider.example/v1/sequenced".into(),
            })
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

    impl AlwaysFail {
        fn new(error: ProviderError) -> Self {
            Self {
                call_count: Arc::new(Mutex::new(0)),
                error,
            }
        }
    }

    #[async_trait]
    impl LlmProvider for AlwaysFail {
        fn model_id(&self) -> &str {
            "mock"
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            *self.call_count.lock().unwrap() += 1;
            Err(self.error.clone())
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            *self.call_count.lock().unwrap() += 1;
            Err(self.error.clone())
        }

        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            *self.call_count.lock().unwrap() += 1;
            Box::pin(futures::stream::iter(vec![StreamChunk::Error {
                message: "persistent error".into(),
            }]))
        }
    }

    // -----------------------------------------------------------------------
    // RetryConfig tests
    // -----------------------------------------------------------------------

    #[test]
    fn retry_config_default_values() {
        let config = RetryConfig::default();
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.initial_backoff, Duration::from_secs(1));
        assert_eq!(config.max_backoff, Duration::from_secs(60));
    }

    // -----------------------------------------------------------------------
    // complete() — success and retry paths
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn complete_succeeds_on_first_attempt() {
        let retry = RetryProvider::with_defaults(FailN::new(
            0,
            ProviderError::Network {
                provider: "mock".into(),
                message: "err".into(),
            },
        ));
        let result = retry.complete(completion_req()).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().content, "success");
    }

    #[tokio::test]
    async fn complete_retries_twice_and_succeeds() {
        // Fails on calls 1 and 2, succeeds on call 3 — caller gets valid response.
        let provider = FailN::new(
            2,
            ProviderError::Network {
                provider: "mock".into(),
                message: "timeout".into(),
            },
        );
        let retry = RetryProvider::new(provider, zero_backoff());
        let result = retry.complete(completion_req()).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().content, "success");
    }

    #[tokio::test]
    async fn complete_permanent_error_returned_without_retry() {
        // Auth errors are permanent — the decorator must not retry.
        let inner = AlwaysFail::new(ProviderError::Auth {
            model: None,
            provider: "mock".into(),
        });
        // Borrow the call_count Arc before moving `inner` into RetryProvider.
        let call_count = Arc::clone(&inner.call_count);
        let retry = RetryProvider::new(inner, zero_backoff());

        let result = retry.complete(completion_req()).await;

        assert!(matches!(result.unwrap_err(), ProviderError::Auth { .. }));
        // Exactly one call — no retries for permanent errors.
        assert_eq!(*call_count.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn complete_exhausts_retries_and_returns_final_error() {
        // 4 total calls (initial + 3 retries) all fail — final error is returned.
        let retry = RetryProvider::new(
            AlwaysFail::new(ProviderError::Network {
                provider: "mock".into(),
                message: "persistent".into(),
            }),
            zero_backoff(),
        );
        let result = retry.complete(completion_req()).await;
        assert!(matches!(result.unwrap_err(), ProviderError::Network { .. }));
    }

    // -----------------------------------------------------------------------
    // retry_after — RateLimited hint must be honoured
    // -----------------------------------------------------------------------

    #[tokio::test(start_paused = true)]
    async fn overload_exhaustion_preserves_category_and_retry_after() {
        let hint = Duration::from_secs(5);
        let retry = RetryProvider::new(
            FailN::new(
                10,
                crate::http::map_http_error(
                    "test-provider",
                    529,
                    "capacity exhausted".into(),
                    Some(5),
                ),
            ),
            RetryConfig {
                max_retries: 2,
                initial_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            },
        );
        let started = tokio::time::Instant::now();
        let error = retry.complete(completion_req()).await.unwrap_err();
        assert!(
            matches!(error, ProviderError::Overloaded { retry_after: Some(value), .. } if value == hint),
            "exhaustion must keep overload distinct: {error}"
        );
        assert!(
            started.elapsed() >= hint * 2,
            "overload must retain its retry-after floor"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn complete_waits_at_least_retry_after_on_rate_limit() {
        // Zero initial_backoff so jitter contributes nothing; only retry_after remains.
        let retry_after_hint = Duration::from_secs(5);

        let retry = RetryProvider::new(
            FailN::new(
                1,
                ProviderError::RateLimited {
                    provider: "mock".into(),
                    retry_after: Some(retry_after_hint),
                },
            ),
            RetryConfig {
                max_retries: 3,
                initial_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            },
        );

        let start = tokio::time::Instant::now();
        let result = retry.complete(completion_req()).await;
        let elapsed = start.elapsed();

        assert!(result.is_ok(), "expected success after retry");
        // With zero base backoff, the only delay is the retry_after floor.
        assert!(
            elapsed >= retry_after_hint,
            "expected delay >= retry_after ({retry_after_hint:?}), got {elapsed:?}"
        );
    }

    // -----------------------------------------------------------------------
    // complete_with_tools() tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn complete_with_tools_retries_and_succeeds() {
        let retry = RetryProvider::new(
            FailN::new(
                2,
                ProviderError::Timeout {
                    provider: "mock".into(),
                    duration: Duration::from_secs(30),
                },
            ),
            zero_backoff(),
        );
        let result = retry.complete_with_tools(tool_req()).await;
        assert!(result.is_ok());
        assert_eq!(result.unwrap().content, "success");
    }

    #[tokio::test]
    async fn complete_with_tools_permanent_error_no_retry() {
        let inner = AlwaysFail::new(ProviderError::InvalidConfig {
            message: "bad config".into(),
        });
        let call_count = Arc::clone(&inner.call_count);
        let retry = RetryProvider::new(inner, zero_backoff());

        let result = retry.complete_with_tools(tool_req()).await;

        assert!(matches!(
            result.unwrap_err(),
            ProviderError::InvalidConfig { .. }
        ));
        assert_eq!(*call_count.lock().unwrap(), 1);
    }

    // -----------------------------------------------------------------------
    // stream() tests
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn stream_succeeds_on_first_attempt() {
        let retry = RetryProvider::with_defaults(FailN::new(
            0,
            ProviderError::StreamError("unused".into()),
        ));
        let chunks: Vec<StreamChunk> = retry.stream(completion_req()).collect().await;

        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Delta { .. }))
        );
        assert!(matches!(chunks.last(), Some(StreamChunk::Done { .. })));
    }

    #[tokio::test]
    async fn stream_forwards_first_chunk_before_inner_stream_finishes() {
        let (inner, mut inner_tx, _) = ControlledProvider::new();
        let retry = RetryProvider::new(inner, zero_backoff());
        let mut stream = progress_and_output(retry.stream(completion_req()));

        inner_tx
            .send(StreamChunk::Delta {
                content: "first".into(),
            })
            .await
            .unwrap();

        let first = tokio::time::timeout(Duration::from_millis(100), stream.next())
            .await
            .expect("first chunk must arrive while the inner stream remains open");
        assert!(matches!(
            first,
            Some(StreamChunk::Delta { content }) if content == "first"
        ));
    }

    #[tokio::test]
    async fn stream_retries_twice_and_returns_successful_chunks() {
        // First two stream attempts return an error chunk; third succeeds.
        // Caller must see retry progress plus the successful attempt's chunks.
        let retry = RetryProvider::new(
            FailN::new(2, ProviderError::StreamError("transient".into())),
            zero_backoff(),
        );
        let chunks: Vec<StreamChunk> = retry.stream(completion_req()).collect().await;

        assert!(
            chunks
                .iter()
                .all(|c| !matches!(c, StreamChunk::Error { .. })),
            "no error chunks expected: {chunks:?}"
        );
        assert_eq!(
            chunks
                .iter()
                .filter(|c| matches!(c, StreamChunk::ProviderRetryStarted { .. }))
                .count(),
            2,
        );
        assert_eq!(
            chunks
                .iter()
                .filter(|c| {
                    matches!(c, StreamChunk::ProviderRetrySettled { success: true, .. })
                })
                .count(),
            1,
        );
        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Delta { content } if content == "hello"))
        );
        assert!(matches!(chunks.last(), Some(StreamChunk::Done { .. })));
    }

    /// An attempt's record carries the cache counts the provider reported
    /// with its tokens, summed over the usage it reported in parts.
    #[tokio::test]
    async fn an_attempts_record_keeps_the_cache_counts_reported_with_its_usage() {
        let retry = RetryProvider::new(
            SequencedStreamProvider {
                call_count: Arc::new(Mutex::new(0)),
                attempts: Mutex::new(vec![vec![
                    StreamChunk::Usage(TokenUsage::new(1000, 0).with_cache(
                        Some(800),
                        Some(150),
                        Some(50),
                    )),
                    StreamChunk::Delta {
                        content: "answer".into(),
                    },
                    StreamChunk::ProviderResponseWitness(ProviderResponseWitness {
                        model: Some("serving-model".into()),
                        ..Default::default()
                    }),
                    StreamChunk::Usage(TokenUsage::new(0, 20)),
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ]]),
            },
            RetryConfig {
                max_retries: 0,
                initial_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            },
        );

        let chunks: Vec<_> = retry.stream(completion_req()).collect().await;

        let settled = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::ProviderAttempt(record) => Some(record),
                _ => None,
            })
            .next_back()
            .expect("the attempt is recorded");
        assert_eq!(settled.model_id, "serving-model");
        let usage = settled.usage.as_ref().expect("the attempt reported usage");
        assert_eq!(
            (usage.input_tokens, usage.output_tokens),
            (Some(1000), Some(20))
        );
        assert_eq!(usage.cache_read_input_tokens, Some(800));
        assert_eq!(usage.cache_write_input_tokens, Some(150));
        assert_eq!(usage.cache_write_long_input_tokens, Some(50));
    }

    /// Reasoning reaches the person and commits the attempt, but it is not
    /// yet a reply to what the request carried.
    #[tokio::test]
    async fn an_attempts_record_tells_reasoning_alone_from_a_reply() {
        let reasoning = StreamChunk::Reasoning {
            content: "Let me see.".into(),
            details: None,
        };
        let reply = StreamChunk::Delta {
            content: "answer".into(),
        };
        for (chunks, replied) in [
            (vec![reasoning.clone()], false),
            (vec![reasoning, reply], true),
        ] {
            let retry = RetryProvider::new(
                SequencedStreamProvider {
                    call_count: Arc::new(Mutex::new(0)),
                    attempts: Mutex::new(vec![
                        chunks
                            .into_iter()
                            .chain([StreamChunk::Error {
                                message: "overloaded".into(),
                            }])
                            .collect(),
                    ]),
                },
                RetryConfig {
                    max_retries: 0,
                    initial_backoff: Duration::ZERO,
                    max_backoff: Duration::ZERO,
                },
            );
            let chunks: Vec<_> = retry.stream(completion_req()).collect().await;
            let settled = chunks
                .iter()
                .filter_map(|chunk| match chunk {
                    StreamChunk::ProviderAttempt(record) => Some(record),
                    _ => None,
                })
                .next_back()
                .expect("the attempt is recorded");
            assert!(settled.contributed_output);
            assert_eq!(settled.contributed_reply, replied);
        }
    }

    #[tokio::test]
    async fn stream_retries_after_pre_content_accounting_chunk() {
        let call_count = Arc::new(Mutex::new(0));
        let retry = RetryProvider::new(
            SequencedStreamProvider {
                call_count: Arc::clone(&call_count),
                attempts: Mutex::new(vec![
                    vec![
                        StreamChunk::ProviderResponseWitness(ProviderResponseWitness {
                            http_status: 200,
                            request_id: Some("discarded-attempt".into()),
                            ..ProviderResponseWitness::default()
                        }),
                        StreamChunk::Usage(TokenUsage::new(100, 50)),
                        StreamChunk::ProviderAnomaly {
                            message: "first attempt failed".into(),
                        },
                    ],
                    vec![
                        StreamChunk::ProviderResponseWitness(ProviderResponseWitness {
                            http_status: 200,
                            request_id: Some("successful-attempt".into()),
                            ..ProviderResponseWitness::default()
                        }),
                        StreamChunk::Delta {
                            content: "success".into(),
                        },
                        StreamChunk::Usage(TokenUsage::new(10, 5)),
                        StreamChunk::Done {
                            finish_reason: None,
                        },
                    ],
                ]),
            },
            RetryConfig {
                max_retries: 1,
                initial_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            },
        );

        let chunks: Vec<_> = retry.stream(completion_req()).collect().await;

        assert_eq!(*call_count.lock().unwrap(), 2);
        assert!(
            chunks.iter().any(
                |chunk| matches!(chunk, StreamChunk::Delta { content } if content == "success")
            )
        );
        let usage: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::Usage(usage) => Some(usage),
                _ => None,
            })
            .collect();
        assert_eq!(usage.len(), 1, "discarded attempts must not report usage");
        assert_eq!(usage[0].input_tokens, Some(10));
        assert_eq!(usage[0].output_tokens, Some(5));
        let request_ids: Vec<_> = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::ProviderResponseWitness(witness) => witness.request_id.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(request_ids, ["discarded-attempt", "successful-attempt"]);
    }

    #[tokio::test]
    async fn stream_retries_after_empty_delta_then_anomaly() {
        let call_count = Arc::new(Mutex::new(0));
        let retry = RetryProvider::new(
            SequencedStreamProvider {
                call_count: Arc::clone(&call_count),
                attempts: Mutex::new(vec![
                    vec![
                        StreamChunk::Delta {
                            content: String::new(),
                        },
                        StreamChunk::ProviderAnomaly {
                            message: "empty response".into(),
                        },
                    ],
                    vec![
                        StreamChunk::Delta {
                            content: "recovered".into(),
                        },
                        StreamChunk::Done {
                            finish_reason: None,
                        },
                    ],
                ]),
            },
            RetryConfig {
                max_retries: 1,
                initial_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            },
        );

        let chunks: Vec<_> = retry.stream(completion_req()).collect().await;

        assert_eq!(*call_count.lock().unwrap(), 2);
        assert!(chunks.iter().any(
            |chunk| matches!(chunk, StreamChunk::Delta { content } if content == "recovered")
        ));
    }

    /// Held reply text reaches the caller before its attempt commits and
    /// commits nothing: the attempt that failed holding it is tried again,
    /// and the caller is told the text went with it before the wait starts.
    #[tokio::test]
    async fn stream_takes_back_the_held_text_of_an_attempt_it_retries() {
        let call_count = Arc::new(Mutex::new(0));
        let retry = RetryProvider::new(
            SequencedStreamProvider {
                call_count: Arc::clone(&call_count),
                attempts: Mutex::new(vec![
                    vec![
                        StreamChunk::HeldReplyText {
                            content: "<thi".into(),
                        },
                        StreamChunk::Error {
                            message: "connection reset".into(),
                        },
                    ],
                    vec![
                        StreamChunk::Delta {
                            content: "recovered".into(),
                        },
                        StreamChunk::Done {
                            finish_reason: None,
                        },
                    ],
                ]),
            },
            zero_backoff(),
        );

        let chunks: Vec<_> = retry.stream(completion_req()).collect().await;

        assert_eq!(*call_count.lock().unwrap(), 2);
        let reply: Vec<_> = chunks
            .iter()
            .filter(|chunk| {
                matches!(
                    chunk,
                    StreamChunk::HeldReplyText { .. }
                        | StreamChunk::Delta { .. }
                        | StreamChunk::ProviderRetryStarted { .. }
                )
            })
            .collect();
        assert!(
            matches!(
                reply.as_slice(),
                [
                    StreamChunk::HeldReplyText { content: held },
                    StreamChunk::HeldReplyText { content: let_go },
                    StreamChunk::ProviderRetryStarted { .. },
                    StreamChunk::Delta { content: reply },
                ] if held == "<thi" && let_go.is_empty() && reply == "recovered"
            ),
            "{reply:?}"
        );
    }

    #[tokio::test]
    async fn stream_keeps_no_whitespace_from_an_attempt_it_retries() {
        let call_count = Arc::new(Mutex::new(0));
        let retry = RetryProvider::new(
            SequencedStreamProvider {
                call_count: Arc::clone(&call_count),
                attempts: Mutex::new(vec![
                    vec![
                        StreamChunk::Delta {
                            content: "\n  ".into(),
                        },
                        StreamChunk::Error {
                            message: "connection reset".into(),
                        },
                    ],
                    vec![
                        StreamChunk::Delta {
                            content: "  ".into(),
                        },
                        StreamChunk::Delta {
                            content: "recovered".into(),
                        },
                        StreamChunk::Done {
                            finish_reason: None,
                        },
                    ],
                ]),
            },
            zero_backoff(),
        );

        let chunks: Vec<_> = retry.stream(completion_req()).collect().await;

        assert_eq!(*call_count.lock().unwrap(), 2);
        let reply: String = chunks
            .iter()
            .filter_map(|chunk| match chunk {
                StreamChunk::Delta { content } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(reply, "  recovered");
    }

    #[tokio::test]
    async fn stream_returns_error_chunk_after_retries_exhausted() {
        // All attempts fail — after max_retries, an error chunk is emitted.
        let retry = RetryProvider::new(
            AlwaysFail::new(ProviderError::StreamError("persistent".into())),
            zero_backoff(),
        );
        let chunks: Vec<StreamChunk> = retry.stream(completion_req()).collect().await;

        assert!(
            chunks
                .iter()
                .any(|c| matches!(c, StreamChunk::Error { .. })),
            "expected an error chunk when retries are exhausted"
        );
        assert!(
            chunks
                .iter()
                .any(|c| { matches!(c, StreamChunk::ProviderRetrySettled { success: false, .. }) }),
            "expected retry failure to settle before final error"
        );
    }

    #[tokio::test]
    async fn stream_forwards_post_output_error_without_retrying() {
        let (inner, mut inner_tx, _) = ControlledProvider::new();
        let retry = RetryProvider::new(inner, zero_backoff());
        let mut stream = progress_and_output(retry.stream(completion_req()));

        inner_tx
            .send(StreamChunk::Delta {
                content: "partial".into(),
            })
            .await
            .unwrap();
        inner_tx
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
    }

    #[tokio::test]
    async fn stream_does_not_retry_after_non_delta_content() {
        let content_chunks = [
            StreamChunk::Reasoning {
                content: "working".into(),
                details: None,
            },
            StreamChunk::ToolUseAt {
                index: 1,
                earlier: vec![(0, "lookup".into())],
                call: swage_core::ToolCall {
                    call_id: "second".into(),
                    name: "lookup".into(),
                    arguments: serde_json::json!({"query":"second"}),
                },
            },
            StreamChunk::ToolUse {
                call_id: "call-1".into(),
                name: "lookup".into(),
                arguments: serde_json::json!({"query": "status"}),
            },
        ];

        for content_chunk in content_chunks {
            let call_count = Arc::new(Mutex::new(0));
            let retry = RetryProvider::new(
                SequencedStreamProvider {
                    call_count: Arc::clone(&call_count),
                    attempts: Mutex::new(vec![
                        vec![
                            content_chunk.clone(),
                            StreamChunk::Error {
                                message: "interrupted".into(),
                            },
                        ],
                        vec![StreamChunk::Delta {
                            content: "duplicate".into(),
                        }],
                    ]),
                },
                zero_backoff(),
            );

            let chunks: Vec<_> = retry.stream(completion_req()).collect().await;

            assert_eq!(
                *call_count.lock().unwrap(),
                1,
                "content must commit the first attempt: {content_chunk:?}"
            );
            assert!(chunks.contains(&content_chunk));
            assert!(matches!(
                chunks.last(),
                Some(StreamChunk::Error { message }) if message == "interrupted"
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_receiver_during_backoff_prevents_retry() {
        let inner = FailN::new(2, ProviderError::StreamError("transient".into()));
        let call_count = Arc::clone(&inner.call_count);
        let retry = RetryProvider::new(
            inner,
            RetryConfig {
                max_retries: 1,
                initial_backoff: Duration::from_secs(60),
                max_backoff: Duration::from_secs(60),
            },
        );
        let mut stream = progress_and_output(retry.stream(completion_req()));

        assert!(matches!(
            stream.next().await,
            Some(StreamChunk::ProviderRetryStarted { attempt: 1, .. })
        ));
        assert_eq!(*call_count.lock().unwrap(), 1);
        drop(stream);

        tokio::time::advance(Duration::from_secs(61)).await;
        tokio::task::yield_now().await;

        assert_eq!(
            *call_count.lock().unwrap(),
            1,
            "abandoning the stream during backoff must cancel the retry"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_stream_after_admitting_a_retry_prevents_the_request() {
        let mut inner = FailN::new(1, ProviderError::StreamError("transient".into()));
        let calls = inner.call_count.clone();
        let (reached, waiting) = tokio::sync::oneshot::channel();
        let reached = Mutex::new(Some(reached));
        let (resume, released) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        inner.before_retry_snapshot = Some(Box::new(move || {
            reached.lock().unwrap().take().unwrap().send(()).unwrap();
            released
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }));
        let retry = RetryProvider::new(inner, zero_backoff());
        let mut stream = retry.stream(completion_req());
        assert!(matches!(
            stream.next().await,
            Some(StreamChunk::ProviderAttempt(_))
        ));
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        drop(stream);
        resume.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(*calls.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn dropping_receiver_drops_active_inner_stream() {
        let (inner, mut inner_tx, dropped) = ControlledProvider::new();
        let retry = RetryProvider::new(inner, zero_backoff());
        let mut stream = progress_and_output(retry.stream(completion_req()));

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
        .expect("receiver closure must drop the active inner stream");
    }

    struct CountingProbe;

    #[async_trait]
    impl LlmProvider for CountingProbe {
        fn model_id(&self) -> &str {
            "counting-probe"
        }

        fn provider_request_snapshot(
            &self,
            _: &CompletionRequest,
            stream: bool,
        ) -> serde_json::Value {
            serde_json::json!({"provider": "probe", "stream": stream})
        }

        fn provider_request_destination(
            &self,
            _: &CompletionRequest,
            _: bool,
        ) -> Option<ProviderAttemptDestination> {
            Some(ProviderAttemptDestination {
                url: "https://probe.example/v1".into(),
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

    #[derive(Default)]
    struct VetoWhileLearning(std::sync::atomic::AtomicU32);

    impl VetoWhileLearning {
        fn stopped(&self) -> ProviderError {
            self.0.fetch_add(1, Ordering::SeqCst);
            ProviderError::CallStopped {
                provider: "test".into(),
                reason: "vetoed".into(),
                sent: false,
                address_refused: false,
            }
        }
    }

    #[async_trait]
    impl LlmProvider for VetoWhileLearning {
        fn model_id(&self) -> &str {
            "test"
        }
        fn output_limit(&self, _: &str) -> Option<u32> {
            Some(8192 - self.0.load(Ordering::SeqCst))
        }
        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            Err(self.stopped())
        }
        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            Err(self.stopped())
        }
        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            Box::pin(futures::stream::iter([crate::http::failure_chunk(
                self.stopped(),
            )]))
        }
    }

    #[tokio::test]
    async fn a_newly_learned_limit_never_replays_a_vetoed_request() {
        let provider = RetryProvider::with_defaults(VetoWhileLearning::default());
        assert!(matches!(
            provider.complete(count_req()).await,
            Err(ProviderError::CallStopped { sent: false, .. })
        ));
        assert_eq!(provider.output_limit("test"), Some(8191));

        let request = ToolCompletionRequest {
            messages: vec![],
            tool_definitions: vec![],
            stop_sequences: None,
            model: None,
            temperature: None,
            max_tokens: None,
            metadata: None,
        };
        assert!(matches!(
            provider.complete_with_tools(request).await,
            Err(ProviderError::CallStopped { sent: false, .. })
        ));
        assert_eq!(provider.output_limit("test"), Some(8190));

        let chunks: Vec<_> = provider.stream(count_req()).collect().await;
        assert!(matches!(chunks.as_slice(),
            [StreamChunk::ProviderAttempt(_), StreamChunk::ProviderAttempt(record), StreamChunk::ProviderCallStopped { sent: false, .. }]
            if record.outcome == ProviderAttemptOutcome::NotSent));
        assert_eq!(provider.output_limit("test"), Some(8189));
    }

    fn count_req() -> CompletionRequest {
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

    // A defaulted trait method is invisible to a wrapper, so delegation is
    // asserted explicitly: an unforwarded count would report None here.
    #[tokio::test]
    async fn count_tokens_delegates_to_the_wrapped_provider() {
        let provider = RetryProvider::with_defaults(CountingProbe);
        assert_eq!(provider.count_tokens(&count_req()).await.unwrap(), Some(42));
    }

    #[test]
    fn effort_capability_delegates_to_the_wrapped_provider() {
        let provider = RetryProvider::with_defaults(CountingProbe);
        assert!(provider.effort_capability("any").is_some());
    }

    #[test]
    fn output_limit_delegates_to_the_wrapped_provider() {
        let provider = RetryProvider::with_defaults(CountingProbe);
        assert_eq!(provider.output_limit("any"), Some(4321));
    }

    #[test]
    fn provider_request_snapshot_delegates_to_the_wrapped_provider() {
        let provider = RetryProvider::with_defaults(CountingProbe);
        assert_eq!(
            provider.provider_request_snapshot(&count_req(), true),
            serde_json::json!({"provider": "probe", "stream": true})
        );
    }

    #[test]
    fn provider_request_destination_delegates_to_the_wrapped_provider() {
        let provider = RetryProvider::with_defaults(CountingProbe);
        assert_eq!(
            provider
                .provider_request_destination(&count_req(), true)
                .map(|d| d.url)
                .as_deref(),
            Some("https://probe.example/v1")
        );
    }

    /// An attempt's record states the destination the wrapped provider gives
    /// for the request, from the record that opens the attempt to the one
    /// that settles it.
    #[tokio::test]
    async fn an_attempt_record_states_the_wrapped_providers_destination() {
        let retry = RetryProvider::new(
            SequencedStreamProvider {
                call_count: Arc::new(Mutex::new(0)),
                attempts: Mutex::new(vec![vec![StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                }]]),
            },
            zero_backoff(),
        );

        let destinations: Vec<Option<String>> = retry
            .stream(count_req())
            .filter_map(|chunk| {
                futures::future::ready(match chunk {
                    StreamChunk::ProviderAttempt(record) => Some(record.destination.map(|d| d.url)),
                    _ => None,
                })
            })
            .collect()
            .await;

        assert_eq!(
            destinations,
            vec![Some("https://provider.example/v1/sequenced".to_owned()); 2]
        );
    }

    /// Stops each stream as its caller withdrew it while it was in flight.
    struct WithdrawnInFlight;

    #[async_trait]
    impl LlmProvider for WithdrawnInFlight {
        fn model_id(&self) -> &str {
            "test"
        }
        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("only streamed")
        }
        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("only streamed")
        }
        fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            Box::pin(futures::stream::iter([crate::http::failure_chunk(
                ProviderError::CallStopped {
                    provider: "test".into(),
                    reason: "whoever asked for the call stopped it while it was in flight".into(),
                    sent: true,
                    address_refused: false,
                },
            )]))
        }
    }

    /// A request its caller withdrew in flight is recorded as interrupted,
    /// as the caller records it, and not as a failed attempt; the same stop
    /// with nobody withdrawing it is a failure.
    #[tokio::test]
    async fn a_request_withdrawn_in_flight_is_recorded_as_interrupted() {
        for (withdrawn, outcome) in [
            (true, ProviderAttemptOutcome::Interrupted),
            (false, ProviderAttemptOutcome::Failed),
        ] {
            let provider = RetryProvider::with_defaults(WithdrawnInFlight);
            let token = tokio_util::sync::CancellationToken::new();
            let stream = crate::withdrawal::withdrawn_with(&token, || provider.stream(count_req()));
            if withdrawn {
                token.cancel();
            }
            let chunks: Vec<_> = stream.collect().await;
            let settled: Vec<_> = chunks
                .iter()
                .filter_map(|chunk| match chunk {
                    StreamChunk::ProviderAttempt(record) if record.ended_at_ms.is_some() => {
                        Some(record.outcome)
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(settled, [outcome], "withdrawn: {withdrawn}: {chunks:?}");
        }
    }
}
