//! Circuit breaker decorator for LLM providers.
//!
//! Prevents repeated calls to a failing backend. When transient failures
//! exceed a configured threshold, the circuit opens and subsequent requests
//! fail immediately — giving the backend time to recover without being
//! hammered by retries.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use swage_core::{
    CompletionRequest, CompletionResponse, EffortCapability, ProviderAttemptDestination,
    ProviderError, StreamChunk, ToolCompletionRequest, ToolCompletionResponse,
};

use crate::provider::{CallReport, LlmProvider};

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Configuration for a `CircuitBreakerProvider`.
#[derive(Debug, Clone)]
pub struct CircuitBreakerConfig {
    /// Consecutive transient failures before the circuit opens.
    pub failure_threshold: u32,
    /// How long the circuit stays Open before attempting a probe request.
    pub recovery_timeout: Duration,
}

impl CircuitBreakerConfig {
    /// Construct a validated config.
    ///
    /// Returns `Err` when `failure_threshold` is 0 — which would open the circuit
    /// after every single failure — or when `recovery_timeout` is zero — which
    /// disables the recovery window entirely.
    pub fn new(failure_threshold: u32, recovery_timeout: Duration) -> Result<Self, ProviderError> {
        let config = Self {
            failure_threshold,
            recovery_timeout,
        };
        config.validate()?;
        Ok(config)
    }

    /// Check for degenerate field values, returning a descriptive error if any are found.
    ///
    /// Useful when configs are deserialized from external sources rather than
    /// constructed via [`CircuitBreakerConfig::new`].
    pub fn validate(&self) -> Result<(), ProviderError> {
        if self.failure_threshold == 0 {
            return Err(ProviderError::InvalidConfig {
                message: "failure_threshold must be >= 1; 0 opens the circuit on every failure"
                    .into(),
            });
        }
        if self.recovery_timeout == Duration::ZERO {
            return Err(ProviderError::InvalidConfig {
                message: "recovery_timeout must be > zero; Duration::ZERO disables recovery".into(),
            });
        }
        Ok(())
    }
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 5,
            recovery_timeout: Duration::from_secs(30),
        }
    }
}

// ---------------------------------------------------------------------------
// State machine
// ---------------------------------------------------------------------------

/// Internal state of the circuit breaker.
///
/// Transitions:
/// - Closed → Open:    consecutive transient failures reach `failure_threshold`
/// - Open → HalfOpen:  `recovery_timeout` elapses; the next request probes
/// - HalfOpen → Closed: probe request succeeds
/// - HalfOpen → Open:   probe request fails (transient error)
enum CircuitState {
    /// Normal operation — requests pass through to the backend.
    Closed { consecutive_failures: u32 },
    /// Failing fast — requests are rejected without contacting the backend.
    Open { opened_at: Instant },
    /// One probe request is in-flight. Additional requests are rejected.
    HalfOpen { opened_at: Instant },
}

struct CircuitBreakerInner {
    state: CircuitState,
    config: CircuitBreakerConfig,
    /// Counts the times the breaker has opened from closed: a request the
    /// closed breaker let through belongs to the closed period it was
    /// admitted in, and says nothing of a later one.
    period: u64,
}

impl CircuitBreakerInner {
    fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            state: CircuitState::Closed {
                consecutive_failures: 0,
            },
            config,
            period: 0,
        }
    }

    /// Whether an outcome of the request admitted as `admitted` — the
    /// recovery probe of the opening at that instant, or a request the
    /// closed breaker let through in its period — speaks for the breaker's
    /// state now. A request admitted before the breaker opened says nothing
    /// of the backend's recovery, nor of a closed period after it, and a
    /// probe nothing once its opening has passed.
    fn concerns(&self, admitted: Admission) -> bool {
        match (&self.state, admitted) {
            (CircuitState::Closed { .. }, Admission::Closed { period }) => period == self.period,
            (CircuitState::HalfOpen { opened_at }, Admission::Probe { opened_at: probe }) => {
                *opened_at == probe
            }
            _ => false,
        }
    }

    /// Record a successful outcome of the request admitted as `probe`.
    ///
    /// Closes the breaker with a reset failure counter.
    fn record_success(&mut self, admitted: Admission) {
        if !self.concerns(admitted) {
            return;
        }
        self.state = CircuitState::Closed {
            consecutive_failures: 0,
        };
    }

    /// Record a failed outcome of the request admitted as `probe`.
    ///
    /// Only transient errors affect circuit state — permanent errors pass
    /// through without changing the breaker.
    fn record_failure(&mut self, admitted: Admission, error: &ProviderError) {
        if !error.is_retriable() || !self.concerns(admitted) {
            return;
        }
        match &self.state {
            CircuitState::Closed {
                consecutive_failures,
            } => {
                let new_count = consecutive_failures + 1;
                if new_count >= self.config.failure_threshold {
                    self.state = CircuitState::Open {
                        opened_at: Instant::now(),
                    };
                    self.period += 1;
                } else {
                    self.state = CircuitState::Closed {
                        consecutive_failures: new_count,
                    };
                }
            }
            CircuitState::HalfOpen { .. } => {
                // Probe failed — re-open and restart the recovery countdown.
                self.state = CircuitState::Open {
                    opened_at: Instant::now(),
                };
            }
            // Open: shouldn't happen since Open requests never reach the backend.
            CircuitState::Open { .. } => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Provider
// ---------------------------------------------------------------------------

/// LlmProvider decorator that prevents calls to a failing backend.
///
/// Wraps any `LlmProvider` with a three-state circuit breaker:
/// - **Closed** — requests pass through normally.
/// - **Open** — requests fail immediately with a retriable error so outer
///   retry or failover layers can route the request elsewhere.
/// - **HalfOpen** — one probe request is allowed through after the recovery
///   timeout. Success closes the circuit; failure re-opens it.
///
/// State is held behind `Arc<Mutex<...>>` so the provider can be shared
/// across async tasks.
pub struct CircuitBreakerProvider {
    inner: Box<dyn LlmProvider>,
    state: Arc<Mutex<CircuitBreakerInner>>,
}

impl CircuitBreakerProvider {
    /// Wrap a provider with the given circuit-breaker configuration.
    ///
    /// # Panics
    ///
    /// Panics if `config` has degenerate values — see [`CircuitBreakerConfig::validate`].
    /// These are programmer errors: a zero threshold or zero timeout indicate a
    /// misconfigured setup that should be caught at startup, not during request handling.
    pub fn new(inner: Box<dyn LlmProvider>, config: CircuitBreakerConfig) -> Self {
        config
            .validate()
            .expect("invalid CircuitBreakerConfig — check failure_threshold and recovery_timeout");
        Self {
            inner,
            state: Arc::new(Mutex::new(CircuitBreakerInner::new(config))),
        }
    }
}

/// One request the breaker let through, whose outcome it records. A probe
/// left inconclusive, including by a caller that drops it, re-opens the
/// breaker for the next request to probe.
struct Probe {
    state: Arc<Mutex<CircuitBreakerInner>>,
    admitted: Admission,
}

/// How the breaker let a request through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    /// Closed, in the closed period counted as `period`.
    Closed { period: u64 },
    /// As the recovery probe of the opening at `opened_at`.
    Probe { opened_at: Instant },
}

impl Probe {
    fn succeeded(&self) {
        self.state
            .lock()
            .expect("circuit-breaker state lock should not be poisoned")
            .record_success(self.admitted);
    }

    fn failed(&self, error: &ProviderError) {
        self.state
            .lock()
            .expect("circuit-breaker state lock should not be poisoned")
            .record_failure(self.admitted, error);
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let Admission::Probe { opened_at } = self.admitted else {
            return;
        };
        let mut inner = self
            .state
            .lock()
            .expect("circuit-breaker state lock should not be poisoned");
        if matches!(inner.state, CircuitState::HalfOpen { opened_at: same } if same == opened_at) {
            inner.state = CircuitState::Open { opened_at };
        }
    }
}

impl CircuitBreakerProvider {
    fn admit(&self) -> Option<Probe> {
        let mut inner = self
            .state
            .lock()
            .expect("circuit-breaker state lock should not be poisoned");
        let admitted = match inner.state {
            CircuitState::Closed { .. } => Admission::Closed {
                period: inner.period,
            },
            CircuitState::Open { opened_at }
                if opened_at.elapsed() >= inner.config.recovery_timeout =>
            {
                inner.state = CircuitState::HalfOpen { opened_at };
                Admission::Probe { opened_at }
            }
            _ => return None,
        };
        Some(Probe {
            state: Arc::clone(&self.state),
            admitted,
        })
    }
}

/// Error returned when the circuit is Open.
///
/// Classified as retriable (`Network`) so outer retry and failover decorators
/// can route the request to a different backend rather than surfacing the
/// error directly to the caller.
fn circuit_open_error() -> ProviderError {
    ProviderError::Network {
        provider: "circuit-breaker".into(),
        message: "circuit is open — backend is not accepting requests".into(),
    }
}

#[async_trait]
impl LlmProvider for CircuitBreakerProvider {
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
        // Advisory read, deliberately outside the breaker: it neither trips
        // the circuit nor is blocked by it, and a failure simply returns the
        // caller to its own estimate.
        self.inner.count_tokens(request).await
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
        let Some(probe) = self.admit() else {
            return Err(circuit_open_error());
        };
        let outcome = self.inner.complete_reporting(request, report).await;
        match &outcome {
            Ok(_) => probe.succeeded(),
            Err(error) => probe.failed(error),
        }
        outcome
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
        let Some(probe) = self.admit() else {
            return Err(circuit_open_error());
        };
        let outcome = self
            .inner
            .complete_with_tools_reporting(request, report)
            .await;
        match &outcome {
            Ok(_) => probe.succeeded(),
            Err(error) => probe.failed(error),
        }
        outcome
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        // Circuit state is checked at request time — already-in-flight streams
        // continue if the circuit opens mid-stream.
        let Some(probe) = self.admit() else {
            return Box::pin(futures::stream::once(async {
                StreamChunk::Error {
                    message: "circuit is open — backend is not accepting requests".into(),
                }
            }));
        };
        let stream = self.inner.stream(request);

        Box::pin(futures::stream::unfold(
            (stream, Some(probe)),
            |(mut stream, mut unsettled)| async move {
                match stream.next().await {
                    Some(chunk) => {
                        if let Some(probe) = &unsettled {
                            match &chunk {
                                // A permanent rejection, such as a 401,
                                // says nothing of the backend's health, as
                                // `record_failure` has it.
                                StreamChunk::Error { message }
                                    if crate::retry::is_permanent_stream_error(message) =>
                                {
                                    drop(unsettled.take());
                                }
                                StreamChunk::Error { message } => {
                                    probe.failed(&ProviderError::StreamError(message.clone()));
                                    drop(unsettled.take());
                                }
                                StreamChunk::ProviderClientUnavailable { .. }
                                | StreamChunk::ProviderRedirected { .. }
                                | StreamChunk::ProviderCallStopped { .. } => {
                                    drop(unsettled.take());
                                }
                                StreamChunk::ProviderAnomaly { message } => {
                                    probe.failed(&ProviderError::ProviderAnomaly(message.clone()));
                                    drop(unsettled.take());
                                }
                                StreamChunk::Done { .. } => {
                                    probe.succeeded();
                                    drop(unsettled.take());
                                }
                                StreamChunk::Delta { .. }
                                | StreamChunk::HeldReplyText { .. }
                                | StreamChunk::Reasoning { .. }
                                | StreamChunk::NativeReasoning(_)
                                | StreamChunk::Upstream(_)
                                | StreamChunk::Usage(_)
                                | StreamChunk::ProviderResponseWitness(_)
                                | StreamChunk::ProviderRetryStarted { .. }
                                | StreamChunk::ProviderRetrySettled { .. }
                                | StreamChunk::ProviderAttempt(_)
                                | StreamChunk::ProviderRequestSent { .. }
                                | StreamChunk::ProviderRequestNotSent
                                | StreamChunk::ProviderRequestRefused { .. }
                                | StreamChunk::ProviderRequestHeld(_)
                                | StreamChunk::ToolPreparing { .. }
                                | StreamChunk::ToolUse { .. } => {}
                            }
                        }
                        Some((chunk, (stream, unsettled)))
                    }
                    None => {
                        if let Some(probe) = &unsettled {
                            probe.succeeded();
                        }
                        None
                    }
                }
            },
        ))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use futures::Stream;
    use swage_core::{
        CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk,
        ToolCompletionRequest, ToolCompletionResponse,
    };

    use super::*;
    use crate::provider::LlmProvider;

    // -----------------------------------------------------------------------
    // Mock provider
    // -----------------------------------------------------------------------

    /// Configurable mock that consumes a queue of responses on each complete() call.
    struct MockProvider {
        model: String,
        responses: Arc<Mutex<VecDeque<Result<CompletionResponse, ProviderError>>>>,
        call_count: Arc<AtomicUsize>,
    }

    impl MockProvider {
        fn new(responses: Vec<Result<CompletionResponse, ProviderError>>) -> Self {
            Self {
                model: "mock-model".into(),
                responses: Arc::new(Mutex::new(responses.into())),
                call_count: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl LlmProvider for MockProvider {
        fn model_id(&self) -> &str {
            &self.model
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Ok(ok_response()))
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unimplemented!("not needed for circuit breaker tests")
        }

        fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            Box::pin(futures::stream::empty())
        }
    }

    struct MockStreamProvider {
        model: String,
        streams: Arc<Mutex<VecDeque<Vec<StreamChunk>>>>,
        stream_call_count: Arc<AtomicUsize>,
    }

    impl MockStreamProvider {
        fn new(streams: Vec<Vec<StreamChunk>>) -> Self {
            Self {
                model: "mock-stream-model".into(),
                streams: Arc::new(Mutex::new(streams.into())),
                stream_call_count: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    #[async_trait]
    impl LlmProvider for MockStreamProvider {
        fn model_id(&self) -> &str {
            &self.model
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unimplemented!("not needed for circuit breaker stream tests")
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unimplemented!("not needed for circuit breaker stream tests")
        }

        fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            self.stream_call_count.fetch_add(1, Ordering::SeqCst);
            let chunks = self.streams.lock().unwrap().pop_front().unwrap_or_default();
            Box::pin(futures::stream::iter(chunks))
        }
    }

    // -----------------------------------------------------------------------
    // Fixtures
    // -----------------------------------------------------------------------

    fn ok_response() -> CompletionResponse {
        CompletionResponse {
            content: "ok".into(),
            usage: Some(swage_core::TokenUsage::new(1, 1)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        }
    }

    fn transient_error() -> ProviderError {
        // Network is retriable — the kind of error that trips the circuit.
        ProviderError::Network {
            provider: "test".into(),
            message: "connection refused".into(),
        }
    }

    fn permanent_error() -> ProviderError {
        // Auth is not retriable — must never trip the circuit.
        ProviderError::Auth {
            provider: "test".into(),
        }
    }

    fn test_request() -> CompletionRequest {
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

    fn tight_config(threshold: u32) -> CircuitBreakerConfig {
        CircuitBreakerConfig {
            failure_threshold: threshold,
            recovery_timeout: Duration::from_millis(1),
        }
    }

    // -----------------------------------------------------------------------
    // Tests: Closed state
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn closed_state_passes_requests_through() {
        let mock = MockProvider::new(vec![Ok(ok_response())]);
        let call_count = mock.call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), CircuitBreakerConfig::default());

        assert!(breaker.complete(test_request()).await.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn success_resets_failure_counter() {
        // Two failures below threshold, then a success — the counter resets,
        // so it takes another three failures to trip the circuit (not one).
        let threshold = 3u32;
        let mock = MockProvider::new(vec![
            Err(transient_error()), // failure 1
            Err(transient_error()), // failure 2 (below threshold, still Closed)
            Ok(ok_response()),      // success — counter resets
            Err(transient_error()), // failure 1 (fresh counter)
            Err(transient_error()), // failure 2
            Err(transient_error()), // failure 3 — trips circuit
            Ok(ok_response()),      // never reached
        ]);
        let call_count = mock.call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), tight_config(threshold));
        let req = test_request();

        // Two failures and a reset.
        let _ = breaker.complete(req.clone()).await;
        let _ = breaker.complete(req.clone()).await;
        assert!(breaker.complete(req.clone()).await.is_ok());

        // Another three failures to trip the freshly-reset circuit.
        for _ in 0..3 {
            let _ = breaker.complete(req.clone()).await;
        }

        // Circuit is now Open — next call does not reach backend.
        let err = breaker.complete(req.clone()).await.unwrap_err();
        assert!(err.is_retriable(), "circuit-open error must be retriable");
        // Six backend calls: 2 + 1 + 3. The 7th (circuit-open) never reaches backend.
        assert_eq!(call_count.load(Ordering::SeqCst), 6);
    }

    // -----------------------------------------------------------------------
    // Tests: Closed → Open transition
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn consecutive_transient_failures_open_circuit() {
        let threshold = 3u32;
        let mock = MockProvider::new(vec![
            Err(transient_error()),
            Err(transient_error()),
            Err(transient_error()),
            Ok(ok_response()), // would be the 4th call — must NOT be reached
        ]);
        let call_count = mock.call_count.clone();
        let breaker = CircuitBreakerProvider::new(
            Box::new(mock),
            CircuitBreakerConfig {
                failure_threshold: threshold,
                recovery_timeout: Duration::from_secs(60),
            },
        );
        let req = test_request();

        // Trip the circuit.
        for _ in 0..threshold {
            let _ = breaker.complete(req.clone()).await;
        }

        // Circuit is now Open — next call should not reach the backend.
        let result = breaker.complete(req.clone()).await;
        assert!(result.is_err());
        assert!(
            result.unwrap_err().is_retriable(),
            "circuit-open error must be retriable"
        );
        // Exactly three backend calls — not four.
        assert_eq!(call_count.load(Ordering::SeqCst), threshold as usize);
    }

    #[tokio::test]
    async fn open_circuit_does_not_call_backend() {
        // After tripping, many calls should all fast-fail without touching backend.
        let threshold = 3u32;
        let mock = MockProvider::new(
            (0..threshold)
                .map(|_| Err(transient_error()))
                .chain(std::iter::repeat_with(|| Ok(ok_response())).take(20))
                .collect(),
        );
        let call_count = mock.call_count.clone();
        let breaker = CircuitBreakerProvider::new(
            Box::new(mock),
            CircuitBreakerConfig {
                failure_threshold: threshold,
                recovery_timeout: Duration::from_secs(60),
            },
        );
        let req = test_request();

        // Trip.
        for _ in 0..threshold {
            let _ = breaker.complete(req.clone()).await;
        }

        // Ten calls while Open.
        for _ in 0..10 {
            let err = breaker.complete(req.clone()).await.unwrap_err();
            assert!(err.is_retriable());
        }

        // Backend called exactly threshold times.
        assert_eq!(call_count.load(Ordering::SeqCst), threshold as usize);
    }

    // -----------------------------------------------------------------------
    // Tests: Open → HalfOpen → Closed
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn recovery_timeout_allows_probe_and_success_closes_circuit() {
        let mock = MockProvider::new(vec![
            Err(transient_error()), // trip 1
            Err(transient_error()), // trip 2
            Err(transient_error()), // trip 3 → Open
            Ok(ok_response()),      // probe → HalfOpen → Closed
            Ok(ok_response()),      // subsequent request in Closed state
        ]);
        let call_count = mock.call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), tight_config(3));
        let req = test_request();

        // Trip circuit.
        for _ in 0..3 {
            let _ = breaker.complete(req.clone()).await;
        }
        assert_eq!(call_count.load(Ordering::SeqCst), 3);

        // Wait for recovery timeout (1 ms).
        tokio::time::sleep(Duration::from_millis(5)).await;

        // Probe — allowed through HalfOpen, succeeds → Closed.
        assert!(breaker.complete(req.clone()).await.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 4);

        // Subsequent call goes through normally (Closed).
        assert!(breaker.complete(req.clone()).await.is_ok());
        assert_eq!(call_count.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn a_vetoed_probe_makes_room_for_another_probe() {
        let breaker = CircuitBreakerProvider::new(
            Box::new(MockProvider::new(vec![
                Err(transient_error()),
                Err(ProviderError::CallStopped {
                    provider: "test".into(),
                    reason: "vetoed".into(),
                    sent: false,
                }),
                Ok(ok_response()),
            ])),
            tight_config(1),
        );
        let _ = breaker.complete(test_request()).await.unwrap_err();
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(matches!(
            breaker.complete(test_request()).await,
            Err(ProviderError::CallStopped { .. })
        ));
        assert!(breaker.complete(test_request()).await.is_ok());
    }

    #[tokio::test]
    async fn a_stream_veto_releases_the_probe_before_the_caller_drops_the_stream() {
        let breaker = CircuitBreakerProvider::new(
            Box::new(MockStreamProvider::new(vec![
                vec![StreamChunk::Error {
                    message: "network".into(),
                }],
                vec![StreamChunk::ProviderCallStopped {
                    message: "vetoed".into(),
                    sent: false,
                }],
                vec![StreamChunk::Done {
                    finish_reason: None,
                }],
            ])),
            tight_config(1),
        );
        let _ = breaker.stream(test_request()).next().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut probe = breaker.stream(test_request());
        assert!(matches!(
            probe.next().await,
            Some(StreamChunk::ProviderCallStopped { .. })
        ));
        assert!(matches!(
            breaker.stream(test_request()).next().await,
            Some(StreamChunk::Done { .. })
        ));
    }

    fn delta() -> StreamChunk {
        StreamChunk::Delta {
            content: "partial".into(),
        }
    }

    fn done() -> StreamChunk {
        StreamChunk::Done {
            finish_reason: None,
        }
    }

    /// A request admitted before the breaker opened says nothing of the
    /// backend's recovery: its success while a probe is out neither closes
    /// the breaker nor lets a second request through beside the probe.
    #[tokio::test]
    async fn an_older_requests_success_does_not_close_the_breaker_under_a_probe() {
        let mock = MockStreamProvider::new(vec![
            vec![delta(), done()],
            vec![StreamChunk::Error {
                message: "connection refused".into(),
            }],
            vec![delta(), done()],
            vec![delta(), done()],
        ]);
        let calls = mock.stream_call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), tight_config(1));

        let mut older = breaker.stream(test_request());
        assert!(matches!(
            older.next().await,
            Some(StreamChunk::Delta { .. })
        ));
        let failed: Vec<_> = breaker.stream(test_request()).collect().await;
        assert!(matches!(failed.as_slice(), [StreamChunk::Error { .. }]));
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut probe = breaker.stream(test_request());
        assert!(matches!(
            probe.next().await,
            Some(StreamChunk::Delta { .. })
        ));

        assert!(matches!(older.next().await, Some(StreamChunk::Done { .. })));
        drop(older);
        let beside: Vec<_> = breaker.stream(test_request()).collect().await;
        assert!(
            matches!(beside.as_slice(), [StreamChunk::Error { message }] if message.contains("circuit is open")),
            "{beside:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        assert!(matches!(probe.next().await, Some(StreamChunk::Done { .. })));
        assert!(breaker.stream(test_request()).next().await.is_some());
        assert_eq!(
            calls.load(Ordering::SeqCst),
            4,
            "the probe closed the breaker"
        );
    }

    /// A probe whose stream is dropped before any outcome leaves the breaker
    /// open for the next request to probe, not half-open for good.
    #[tokio::test]
    async fn a_dropped_probe_lets_the_next_request_probe() {
        let mock = MockStreamProvider::new(vec![
            vec![StreamChunk::Error {
                message: "connection refused".into(),
            }],
            vec![delta(), done()],
            vec![delta(), done()],
        ]);
        let calls = mock.stream_call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), tight_config(1));
        let _: Vec<_> = breaker.stream(test_request()).collect().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut probe = breaker.stream(test_request());
        assert!(matches!(
            probe.next().await,
            Some(StreamChunk::Delta { .. })
        ));
        drop(probe);
        let next: Vec<_> = breaker.stream(test_request()).collect().await;
        assert!(
            matches!(next.last(), Some(StreamChunk::Done { .. })),
            "{next:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    /// A probe that ends on an error no retry repeats — a refused key —
    /// says nothing of recovery either way, and the next request probes.
    #[tokio::test]
    async fn a_probe_ending_on_a_permanent_error_lets_the_next_request_probe() {
        let mock = MockProvider::new(vec![
            Err(transient_error()),
            Err(permanent_error()),
            Ok(ok_response()),
        ]);
        let calls = mock.call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), tight_config(1));
        assert!(breaker.complete(test_request()).await.is_err());
        tokio::time::sleep(Duration::from_millis(5)).await;
        assert!(matches!(
            breaker.complete(test_request()).await,
            Err(ProviderError::Auth { .. })
        ));
        assert!(breaker.complete(test_request()).await.is_ok());
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn probe_failure_reopens_circuit() {
        let mock = MockProvider::new(vec![
            Err(transient_error()), // trip 1
            Err(transient_error()), // trip 2
            Err(transient_error()), // trip 3 → Open
            Err(transient_error()), // probe fails → Open again
        ]);
        let call_count = mock.call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), tight_config(3));
        let req = test_request();

        // Trip.
        for _ in 0..3 {
            let _ = breaker.complete(req.clone()).await;
        }

        // Wait for recovery timeout.
        tokio::time::sleep(Duration::from_millis(5)).await;

        // Probe fails — circuit re-opens.
        let _ = breaker.complete(req.clone()).await;
        assert_eq!(call_count.load(Ordering::SeqCst), 4);

        // Next call immediately — circuit is Open again, backend not called.
        let err = breaker.complete(req.clone()).await.unwrap_err();
        assert!(err.is_retriable());
        assert_eq!(call_count.load(Ordering::SeqCst), 4);
    }

    // -----------------------------------------------------------------------
    // Tests: Permanent errors
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn permanent_errors_do_not_trip_circuit() {
        let threshold = 3u32;
        // More permanent errors than the threshold — circuit must stay Closed.
        let mock = MockProvider::new((0..10).map(|_| Err(permanent_error())).collect());
        let call_count = mock.call_count.clone();
        let breaker = CircuitBreakerProvider::new(
            Box::new(mock),
            CircuitBreakerConfig {
                failure_threshold: threshold,
                recovery_timeout: Duration::from_secs(30),
            },
        );
        let req = test_request();

        // Six requests — all permanent errors, all reach the backend.
        for i in 0..6usize {
            let result = breaker.complete(req.clone()).await;
            assert!(result.is_err(), "error should propagate");
            assert!(
                !result.unwrap_err().is_retriable(),
                "auth error is permanent"
            );
            assert_eq!(
                call_count.load(Ordering::SeqCst),
                i + 1,
                "backend called every time"
            );
        }
    }

    // -----------------------------------------------------------------------
    // Tests: streaming outcomes
    // -----------------------------------------------------------------------

    #[tokio::test]
    async fn stream_errors_open_circuit_after_threshold() {
        let threshold = 2u32;
        let mock = MockStreamProvider::new(vec![
            vec![StreamChunk::Error {
                message: "stream lost".into(),
            }],
            vec![StreamChunk::Error {
                message: "stream lost again".into(),
            }],
            vec![StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            }],
        ]);
        let stream_call_count = mock.stream_call_count.clone();
        let breaker = CircuitBreakerProvider::new(
            Box::new(mock),
            CircuitBreakerConfig {
                failure_threshold: threshold,
                recovery_timeout: Duration::from_secs(60),
            },
        );
        let req = test_request();

        for _ in 0..threshold {
            let chunks: Vec<StreamChunk> = breaker.stream(req.clone()).collect().await;
            assert!(matches!(chunks.as_slice(), [StreamChunk::Error { .. }]));
        }

        let chunks: Vec<StreamChunk> = breaker.stream(req.clone()).collect().await;
        assert!(
            matches!(chunks.as_slice(), [StreamChunk::Error { message }] if message.contains("circuit is open"))
        );
        assert_eq!(stream_call_count.load(Ordering::SeqCst), threshold as usize);
    }

    /// A streamed rejection that no retry repeats, such as a 401, does not
    /// count toward opening the breaker.
    #[tokio::test]
    async fn streamed_permanent_rejections_do_not_open_the_circuit() {
        let rejection = || {
            vec![StreamChunk::Error {
                message: ProviderError::Auth {
                    provider: "house".into(),
                }
                .to_string(),
            }]
        };
        let mock = MockStreamProvider::new(vec![rejection(), rejection(), vec![delta(), done()]]);
        let calls = mock.stream_call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), tight_config(2));
        for _ in 0..2 {
            let chunks: Vec<_> = breaker.stream(test_request()).collect().await;
            assert!(matches!(chunks.as_slice(), [StreamChunk::Error { message }]
                if message.ends_with(swage_core::KEY_REFUSED)));
        }
        let chunks: Vec<_> = breaker.stream(test_request()).collect().await;
        assert!(
            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
            "{chunks:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }

    /// A request let through before the breaker opened belongs to that
    /// closed period: once the breaker has opened and recovered, its late
    /// failure neither counts toward opening it again nor its late success
    /// clears the failures counted since.
    #[tokio::test]
    async fn a_request_from_an_earlier_closed_period_does_not_speak_for_a_later_one() {
        let lost = || {
            vec![StreamChunk::Error {
                message: "connection refused".into(),
            }]
        };
        let mock = MockStreamProvider::new(vec![
            vec![
                delta(),
                StreamChunk::Error {
                    message: "stream lost".into(),
                },
            ],
            lost(),
            vec![delta(), done()],
            vec![delta(), done()],
        ]);
        let calls = mock.stream_call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), tight_config(1));

        let mut older = breaker.stream(test_request());
        assert!(matches!(
            older.next().await,
            Some(StreamChunk::Delta { .. })
        ));
        // The breaker opens on another request, and a probe closes it again.
        let _: Vec<_> = breaker.stream(test_request()).collect().await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        let probe: Vec<_> = breaker.stream(test_request()).collect().await;
        assert!(matches!(probe.last(), Some(StreamChunk::Done { .. })));

        // The older request fails late: the recovered breaker stays closed.
        assert!(matches!(
            older.next().await,
            Some(StreamChunk::Error { .. })
        ));
        drop(older);
        let after: Vec<_> = breaker.stream(test_request()).collect().await;
        assert!(
            matches!(after.last(), Some(StreamChunk::Done { .. })),
            "{after:?}"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn stream_success_after_recovery_timeout_closes_circuit() {
        let mock = MockStreamProvider::new(vec![
            vec![StreamChunk::Error {
                message: "stream lost".into(),
            }],
            vec![StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            }],
            vec![StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            }],
        ]);
        let stream_call_count = mock.stream_call_count.clone();
        let breaker = CircuitBreakerProvider::new(Box::new(mock), tight_config(1));
        let req = test_request();

        let chunks: Vec<StreamChunk> = breaker.stream(req.clone()).collect().await;
        assert!(matches!(chunks.as_slice(), [StreamChunk::Error { .. }]));

        tokio::time::sleep(Duration::from_millis(5)).await;

        let chunks: Vec<StreamChunk> = breaker.stream(req.clone()).collect().await;
        assert!(matches!(chunks.as_slice(), [StreamChunk::Done { .. }]));

        let chunks: Vec<StreamChunk> = breaker.stream(req.clone()).collect().await;
        assert!(matches!(chunks.as_slice(), [StreamChunk::Done { .. }]));
        assert_eq!(stream_call_count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn a_dropped_half_open_stream_releases_its_probe() {
        let provider = MockStreamProvider::new(vec![
            vec![StreamChunk::Error {
                message: "lost".into(),
            }],
            vec![StreamChunk::Delta {
                content: "partial".into(),
            }],
            vec![StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            }],
        ]);
        let breaker = CircuitBreakerProvider::new(Box::new(provider), tight_config(1));
        let request = test_request();
        assert!(matches!(
            breaker.stream(request.clone()).next().await,
            Some(StreamChunk::Error { .. })
        ));
        tokio::time::sleep(Duration::from_millis(5)).await;
        let mut probe = breaker.stream(request.clone());
        assert!(matches!(
            probe.next().await,
            Some(StreamChunk::Delta { .. })
        ));
        assert!(matches!(
            breaker.stream(request.clone()).next().await,
            Some(StreamChunk::Error { .. })
        ));
        drop(probe);
        assert!(matches!(
            breaker.stream(request).next().await,
            Some(StreamChunk::Done { .. })
        ));
    }

    // -----------------------------------------------------------------------
    // Tests: model_id delegation
    // -----------------------------------------------------------------------

    #[test]
    fn model_id_delegates_to_inner() {
        let mock = MockProvider::new(vec![]);
        let breaker = CircuitBreakerProvider::new(Box::new(mock), CircuitBreakerConfig::default());
        assert_eq!(breaker.model_id(), "mock-model");
    }

    // -----------------------------------------------------------------------
    // Tests: config validation
    // -----------------------------------------------------------------------

    #[test]
    fn config_new_rejects_zero_failure_threshold() {
        let err = CircuitBreakerConfig::new(0, Duration::from_secs(30)).unwrap_err();
        assert!(matches!(err, ProviderError::InvalidConfig { .. }));
    }

    #[test]
    fn config_new_rejects_zero_recovery_timeout() {
        let err = CircuitBreakerConfig::new(5, Duration::ZERO).unwrap_err();
        assert!(matches!(err, ProviderError::InvalidConfig { .. }));
    }

    #[test]
    fn config_new_accepts_minimal_valid_values() {
        // threshold=1 and 1 ns timeout are the smallest valid values.
        assert!(CircuitBreakerConfig::new(1, Duration::from_nanos(1)).is_ok());
    }

    #[test]
    fn config_validate_rejects_zero_threshold() {
        let config = CircuitBreakerConfig {
            failure_threshold: 0,
            recovery_timeout: Duration::from_secs(1),
        };
        assert!(config.validate().is_err());
    }

    #[test]
    fn config_validate_rejects_zero_timeout() {
        let config = CircuitBreakerConfig {
            failure_threshold: 5,
            recovery_timeout: Duration::ZERO,
        };
        assert!(config.validate().is_err());
    }

    #[test]
    #[should_panic(expected = "invalid CircuitBreakerConfig")]
    fn provider_new_panics_on_zero_threshold() {
        let mock = MockProvider::new(vec![]);
        CircuitBreakerProvider::new(
            Box::new(mock),
            CircuitBreakerConfig {
                failure_threshold: 0,
                recovery_timeout: Duration::from_secs(30),
            },
        );
    }

    #[test]
    #[should_panic(expected = "invalid CircuitBreakerConfig")]
    fn provider_new_panics_on_zero_recovery_timeout() {
        let mock = MockProvider::new(vec![]);
        CircuitBreakerProvider::new(
            Box::new(mock),
            CircuitBreakerConfig {
                failure_threshold: 5,
                recovery_timeout: Duration::ZERO,
            },
        );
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
        let provider =
            CircuitBreakerProvider::new(Box::new(CountingProbe), CircuitBreakerConfig::default());
        assert_eq!(provider.count_tokens(&count_req()).await.unwrap(), Some(42));
    }

    #[test]
    fn effort_capability_delegates_to_the_wrapped_provider() {
        let provider =
            CircuitBreakerProvider::new(Box::new(CountingProbe), CircuitBreakerConfig::default());
        assert!(provider.effort_capability("any").is_some());
    }

    #[test]
    fn output_limit_delegates_to_the_wrapped_provider() {
        let provider =
            CircuitBreakerProvider::new(Box::new(CountingProbe), CircuitBreakerConfig::default());
        assert_eq!(provider.output_limit("any"), Some(4321));
    }

    #[test]
    fn provider_request_snapshot_delegates_to_the_wrapped_provider() {
        let provider =
            CircuitBreakerProvider::new(Box::new(CountingProbe), CircuitBreakerConfig::default());
        assert_eq!(
            provider.provider_request_snapshot(&count_req(), true),
            serde_json::json!({"provider": "probe", "stream": true})
        );
    }

    #[test]
    fn provider_request_destination_delegates_to_the_wrapped_provider() {
        let provider =
            CircuitBreakerProvider::new(Box::new(CountingProbe), CircuitBreakerConfig::default());
        assert_eq!(
            provider
                .provider_request_destination(&count_req(), true)
                .map(|d| d.url)
                .as_deref(),
            Some("https://probe.example/v1")
        );
    }
}
