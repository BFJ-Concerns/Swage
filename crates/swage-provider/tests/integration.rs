//! Integration tests for the LLM provider stack.
//!
//! These tests verify interactions between multiple tasks' outputs — behaviour
//! that emerges only when the full stack is wired together. Each test documents
//! which tasks it spans.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use swage_core::{
    CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk, TokenUsage,
    ToolCompletionRequest, ToolCompletionResponse,
};

// Reliability decorators (tasks: retry, circuit_breaker,
// failover, builder)
use swage_provider::builder::ProviderChainBuilder;
use swage_provider::circuit_breaker::CircuitBreakerConfig;
use swage_provider::failover::FailoverConfig;
use swage_provider::retry::RetryConfig;

// Model registry (task: registry)
use swage_provider::registry::Registry;

// Trait (task: trait)
use swage_provider::LlmProvider;

// ---------------------------------------------------------------------------
// Mock provider for integration tests
// ---------------------------------------------------------------------------

/// A mock provider that returns canned responses or errors on each call.
/// The call counter tracks how many times each method was invoked.
struct CountingMockProvider {
    model: String,
    call_count: AtomicU32,
    /// Sequence of results: Ok(()) means succeed, Err(e) means return that error.
    /// Pops from front. When empty, succeeds.
    results: std::sync::Mutex<std::collections::VecDeque<Result<(), ProviderError>>>,
    call_order: Option<Arc<std::sync::Mutex<Vec<String>>>>,
}

impl CountingMockProvider {
    fn new(model: &str, results: Vec<Result<(), ProviderError>>) -> Self {
        Self {
            model: model.to_string(),
            call_count: AtomicU32::new(0),
            results: std::sync::Mutex::new(results.into()),
            call_order: None,
        }
    }

    fn traced(
        model: &str,
        results: Vec<Result<(), ProviderError>>,
        call_order: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> Self {
        Self {
            call_order: Some(call_order),
            ..Self::new(model, results)
        }
    }

    fn calls(&self) -> u32 {
        self.call_count.load(Ordering::SeqCst)
    }

    fn next_result(&self) -> Result<(), ProviderError> {
        self.results
            .lock()
            .expect("mock provider result lock should not be poisoned")
            .pop_front()
            .unwrap_or(Ok(()))
    }
}

#[async_trait]
impl LlmProvider for CountingMockProvider {
    fn model_id(&self) -> &str {
        &self.model
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        if let Some(order) = &self.call_order {
            order
                .lock()
                .expect("call-order lock")
                .push(self.model.clone());
        }
        self.next_result()?;
        Ok(CompletionResponse {
            content: format!("Response from {}", self.model),
            input_tokens: 10,
            output_tokens: 5,
            usage_reported: true,
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            sent_request: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        self.next_result()?;
        Ok(ToolCompletionResponse {
            content: String::new(),
            input_tokens: 10,
            output_tokens: 5,
            usage_reported: true,
            finish_reason: FinishReason::Stop,
            cost: None,
            tool_calls: vec![],
            model: None,
            sent_request: None,
        })
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        let result = self.next_result();
        match result {
            Ok(()) => Box::pin(futures::stream::iter(vec![
                StreamChunk::Delta {
                    content: format!("from {}", self.model),
                },
                StreamChunk::Usage(TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                }),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ])),
            Err(e) => Box::pin(futures::stream::iter(vec![StreamChunk::Error {
                message: e.to_string(),
            }])),
        }
    }
}

// ---------------------------------------------------------------------------
// Test 1: Full reliability stack composition
// Spans: retry + circuit_breaker + failover + builder
//
// Proves: ProviderChainBuilder produces a correctly-ordered composition where
// retry wraps circuit breaker per provider, and failover operates across stacks.
// A transient failure on the primary triggers retry, and on exhaustion failover
// routes to the secondary provider — all transparently.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reliability_stack_retries_then_fails_over_to_secondary() {
    let call_order = Arc::new(std::sync::Mutex::new(Vec::new()));
    // Primary provider: fails with transient errors (all retries will exhaust)
    let primary = Arc::new(CountingMockProvider::traced(
        "primary",
        vec![
            Err(ProviderError::Network {
                provider: "primary".into(),
                message: "connection refused".into(),
            }),
            Err(ProviderError::Network {
                provider: "primary".into(),
                message: "connection refused".into(),
            }),
            Err(ProviderError::Network {
                provider: "primary".into(),
                message: "connection refused".into(),
            }),
        ],
        Arc::clone(&call_order),
    ));

    // Secondary provider: succeeds
    let secondary = Arc::new(CountingMockProvider::traced(
        "secondary",
        vec![],
        Arc::clone(&call_order),
    ));

    // Build the full reliability stack via the builder.
    let provider = ProviderChainBuilder::new()
        .provider(primary.clone() as Arc<dyn LlmProvider>)
        .with_retry(RetryConfig {
            max_retries: 2,
            initial_backoff: Duration::from_millis(1), // Fast for tests
            max_backoff: Duration::from_millis(10),
        })
        .with_circuit_breaker(CircuitBreakerConfig {
            failure_threshold: 5,
            recovery_timeout: Duration::from_secs(30),
        })
        .provider(secondary.clone() as Arc<dyn LlmProvider>)
        .with_retry(RetryConfig {
            max_retries: 2,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(10),
        })
        .with_failover(FailoverConfig {
            cooldown_duration: Duration::from_secs(60),
        })
        .build();

    // Send a completion — should exhaust retries on primary, failover to secondary.
    let request = CompletionRequest {
        effort: None,
        messages: vec![],
        model: None,
        max_tokens: Some(100),
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    };

    let response = provider.complete(request).await.unwrap();

    // Secondary provider handled the request.
    assert!(
        response.content.contains("secondary"),
        "Expected response from secondary provider, got: {}",
        response.content
    );
    assert_eq!(
        *call_order.lock().expect("call-order lock"),
        ["primary", "primary", "primary", "secondary"],
        "retry must exhaust the primary before failover reaches the secondary"
    );
}

// ---------------------------------------------------------------------------
// Test 2: Registry resolves model and provider completes request
// Spans: registry + trait + concrete providers
//
// Proves: the registry resolves model aliases to the correct provider config,
// and the Protocol field enables dispatch to the right provider implementation.
// This is the intended wiring path for the gateway.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn registry_resolves_alias_and_completes_through_provider() {
    use swage_core::config::{ModelConfig, Protocol, ProviderConfig as CoreProviderConfig};

    let mut registry = Registry::new();

    // Register an Anthropic provider.
    registry
        .register_provider(CoreProviderConfig {
            id: "anthropic".into(),
            protocol: Protocol::Anthropic,
            api_key_env: Some("FAKE_ANTHROPIC_KEY".into()),
            base_url: None,
            requests_per_minute: None,
            tokens_per_minute: None,
        })
        .unwrap();

    // Register a model with an alias.
    registry
        .register_model(ModelConfig {
            id: "claude-sonnet".into(),
            provider_id: "anthropic".into(),
            model_id: "claude-sonnet-4-20250514".into(),
            aliases: vec!["claude".into(), "sonnet".into()],
            context_window: Some(200_000),
        })
        .unwrap();

    // Resolve by alias.
    let resolved = registry.resolve("claude").unwrap();
    assert_eq!(resolved.model_config().model_id, "claude-sonnet-4-20250514");
    assert_eq!(resolved.provider_config().protocol, Protocol::Anthropic);

    // Resolve by explicit provider/model format.
    let resolved2 = registry.resolve("anthropic/claude-sonnet").unwrap();
    assert_eq!(resolved2.model_config().id, "claude-sonnet");
}

// ---------------------------------------------------------------------------
// Test 3: Duplicate alias rejection
// Spans: registry
//
// Proves: the registry enforces unique aliases across all registered models.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn registry_rejects_duplicate_aliases() {
    use swage_core::config::{ModelConfig, Protocol, ProviderConfig as CoreProviderConfig};

    let mut registry = Registry::new();

    registry
        .register_provider(CoreProviderConfig {
            id: "openai".into(),
            protocol: Protocol::OpenAiCompatible,
            api_key_env: Some("FAKE_OPENAI_KEY".into()),
            base_url: None,
            requests_per_minute: None,
            tokens_per_minute: None,
        })
        .unwrap();

    registry
        .register_model(ModelConfig {
            id: "gpt-4o".into(),
            provider_id: "openai".into(),
            model_id: "gpt-4o".into(),
            aliases: vec!["fast".into()],
            context_window: None,
        })
        .unwrap();

    // Second model with the same alias should be rejected.
    let result = registry.register_model(ModelConfig {
        id: "gpt-4o-mini".into(),
        provider_id: "openai".into(),
        model_id: "gpt-4o-mini".into(),
        aliases: vec!["fast".into()], // duplicate alias
        context_window: None,
    });

    assert!(result.is_err(), "Duplicate alias should be rejected");
}

// ---------------------------------------------------------------------------
// Test 4: Circuit-open error triggers failover
// Spans: circuit_breaker + failover + builder
//
// Proves: when a circuit breaker opens (after repeated transient failures),
// the circuit-open error is classified as retriable, allowing the failover
// decorator to route the request to a secondary provider. This is the key
// interaction between circuit breaker and failover — the error classification
// bridges them.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn circuit_open_triggers_failover_to_secondary() {
    // Primary provider: always fails with transient errors to trip the circuit.
    let transient_error = || ProviderError::Network {
        provider: "primary".into(),
        message: "down".into(),
    };

    let primary = Arc::new(CountingMockProvider::new(
        "primary",
        // Enough failures to trip a circuit breaker with threshold=3.
        vec![
            Err(transient_error()),
            Err(transient_error()),
            Err(transient_error()),
            Err(transient_error()), // Extra — the circuit should open before this
        ],
    ));

    let secondary = Arc::new(CountingMockProvider::new("secondary", vec![]));

    // Build with a low circuit breaker threshold (3) and no retry (to isolate
    // the circuit breaker → failover interaction).
    let provider = ProviderChainBuilder::new()
        .provider(primary.clone() as Arc<dyn LlmProvider>)
        .with_circuit_breaker(CircuitBreakerConfig {
            failure_threshold: 3,
            recovery_timeout: Duration::from_secs(300), // Long — circuit stays open for the test
        })
        .provider(secondary.clone() as Arc<dyn LlmProvider>)
        .with_failover(FailoverConfig {
            cooldown_duration: Duration::from_secs(60),
        })
        .build();

    let make_request = || CompletionRequest {
        effort: None,
        messages: vec![],
        model: None,
        max_tokens: Some(100),
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    };

    // Send 3 requests — all hit primary and fail, tripping the circuit.
    for _ in 0..3 {
        let _ = provider.complete(make_request()).await;
    }

    // The circuit should now be open. The 4th request should failover to secondary
    // because the circuit-open error is retriable.
    let response = provider.complete(make_request()).await.unwrap();
    assert!(
        response.content.contains("secondary"),
        "After circuit opens, failover should route to secondary. Got: {}",
        response.content
    );
}

// ---------------------------------------------------------------------------
// Test 5: Streaming through reliability stack
// Spans: retry + failover + builder + trait
//
// Proves: streaming works end-to-end through the decorator stack. The stream
// carries chunks from the provider that ultimately handles the request, with
// correct usage on the final chunk.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn streaming_through_reliability_stack_delivers_chunks() {
    // Single provider — just retry wrapping, no failover needed.
    let provider = Arc::new(CountingMockProvider::new("streamer", vec![]));

    let wrapped = ProviderChainBuilder::new()
        .provider(provider.clone() as Arc<dyn LlmProvider>)
        .with_retry(RetryConfig {
            max_retries: 2,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(10),
        })
        .build();

    let request = CompletionRequest {
        effort: None,
        messages: vec![],
        model: None,
        max_tokens: Some(100),
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    };

    let chunks: Vec<StreamChunk> = wrapped.stream(request).collect().await;

    // Verify we got delta(s), usage, and done.
    let has_delta = chunks
        .iter()
        .any(|c| matches!(c, StreamChunk::Delta { .. }));
    let has_usage = chunks.iter().any(|c| matches!(c, StreamChunk::Usage(_)));
    let has_done = chunks.iter().any(|c| matches!(c, StreamChunk::Done { .. }));

    assert!(has_delta, "Stream should contain at least one Delta chunk");
    assert!(has_usage, "Stream should contain a Usage chunk");
    assert!(has_done, "Stream should end with a Done chunk");
}

// ---------------------------------------------------------------------------
// Test 6: Permanent error passes through entire stack without retry or failover
// Spans: retry + failover + builder
//
// Proves: a non-retriable error (e.g., Auth) from the primary provider is
// returned immediately — retry doesn't attempt, failover doesn't engage.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn permanent_error_bypasses_retry_and_failover() {
    let primary = Arc::new(CountingMockProvider::new(
        "primary",
        vec![Err(ProviderError::Auth {
            provider: "primary".into(),
        })],
    ));

    let secondary = Arc::new(CountingMockProvider::new("secondary", vec![]));

    let provider = ProviderChainBuilder::new()
        .provider(primary.clone() as Arc<dyn LlmProvider>)
        .with_retry(RetryConfig {
            max_retries: 3,
            initial_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(10),
        })
        .provider(secondary.clone() as Arc<dyn LlmProvider>)
        .with_failover(FailoverConfig {
            cooldown_duration: Duration::from_secs(60),
        })
        .build();

    let request = CompletionRequest {
        effort: None,
        messages: vec![],
        model: None,
        max_tokens: Some(100),
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    };

    let result = provider.complete(request).await;

    // Should be an auth error, returned immediately.
    assert!(result.is_err());
    let err = result.unwrap_err();
    assert!(
        matches!(err, ProviderError::Auth { .. }),
        "Expected Auth error, got: {err:?}"
    );
    assert!(!err.is_retriable());

    // Primary called once, no retry.
    assert_eq!(primary.calls(), 1);
    // Secondary never called — permanent errors don't trigger failover.
    assert_eq!(secondary.calls(), 0);
}

/// Streams one fixture SSE response through the Chat Completions or Responses
/// adapter and returns every chunk the caller receives.
async fn fixture_stream_chunks(body: &str, responses: bool) -> Vec<StreamChunk> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind finish-cause fixture");
    let addr = listener.local_addr().expect("fixture address");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len(),
    );
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept provider request");
        let mut bytes = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let count = socket
                .read(&mut buffer)
                .await
                .expect("read provider request");
            assert!(count > 0, "request must arrive");
            bytes.extend_from_slice(&buffer[..count]);
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]).to_lowercase();
                let length: usize = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .expect("request content-length header")
                    .parse()
                    .expect("parse request content length");
                if bytes.len() >= end + 4 + length {
                    break;
                }
            }
        }
        socket
            .write_all(response.as_bytes())
            .await
            .expect("write fixture SSE response");
        socket.shutdown().await.expect("close fixture response");
    });
    let config = swage_provider::ProviderConfig::keyless("fixture", format!("http://{addr}/v1"));
    let provider: Box<dyn LlmProvider> = if responses {
        Box::new(swage_provider::responses::ResponsesProvider::from_config(
            config,
        ))
    } else {
        Box::new(swage_provider::openai::OpenAiProvider::from_config(config))
    };
    let chunks = tokio::time::timeout(
        Duration::from_secs(5),
        provider
            .stream(CompletionRequest {
                effort: None,
                messages: vec![],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .collect(),
    )
    .await
    .expect("provider stream settles");
    server.await.expect("fixture server completes");
    chunks
}

// Explicit provider finish causes must survive even when no text preceded them.
async fn assert_no_output_finish(body: &str, responses: bool, expected: FinishReason) {
    let chunks = fixture_stream_chunks(body, responses).await;
    assert!(
        chunks.iter().any(|chunk| matches!(chunk,
            StreamChunk::Done { finish_reason: Some(reason) } if *reason == expected
        )) && !chunks.iter().any(|chunk| matches!(
            chunk,
            StreamChunk::ProviderAnomaly { .. } | StreamChunk::Error { .. }
        )),
        "explicit finish cause {expected:?} must reach the caller without an endpoint anomaly: {chunks:?}"
    );
}

#[tokio::test]
async fn no_output_chat_length_preserves_the_finish_cause() {
    assert_no_output_finish(
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n",
        false,
        FinishReason::Length,
    )
    .await;
}

#[tokio::test]
async fn no_output_chat_content_filter_preserves_the_finish_cause() {
    assert_no_output_finish(
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\ndata: [DONE]\n\n",
        false, FinishReason::ContentFilter,
    ).await;
}

#[tokio::test]
async fn no_output_responses_max_output_tokens_preserves_the_finish_cause() {
    assert_no_output_finish(
        "event: response.incomplete\ndata: {\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n",
        true, FinishReason::Length,
    ).await;
}

#[tokio::test]
async fn no_output_responses_content_filter_preserves_the_finish_cause() {
    assert_no_output_finish(
        "event: response.incomplete\ndata: {\"response\":{\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"content_filter\"}}}\n\n",
        true, FinishReason::ContentFilter,
    ).await;
}

// An ordinary completion that carried no model output is an endpoint anomaly,
// never a successful empty reply.
async fn assert_empty_completion_is_an_anomaly(body: &str, responses: bool) {
    let chunks = fixture_stream_chunks(body, responses).await;
    assert!(
        chunks
            .iter()
            .any(|chunk| matches!(chunk, StreamChunk::ProviderAnomaly { .. }))
            && !chunks
                .iter()
                .any(|chunk| matches!(chunk, StreamChunk::Done { .. } | StreamChunk::Delta { .. })),
        "an empty ordinary completion must settle as an anomaly: {chunks:?}"
    );
}

#[tokio::test]
async fn empty_chat_stop_is_an_anomaly() {
    assert_empty_completion_is_an_anomaly(
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        false,
    )
    .await;
}

#[tokio::test]
async fn empty_responses_completion_is_an_anomaly() {
    assert_empty_completion_is_an_anomaly(
        "event: response.completed\ndata: {\"response\":{\"status\":\"completed\",\"output\":[]}}\n\n",
        true,
    )
    .await;
}
