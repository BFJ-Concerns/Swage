//! Providers that answer from a script: fixed chunks, one script for each
//! round, a stream that never finishes, and variants that keep the requests
//! they were sent for the test to read. Beside them, a local endpoint that
//! records what a real provider adapter sends it.

use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::{StreamExt, stream};
use swage_core::{
    CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_provider::LlmProvider;
use tokio::sync::Notify;

pub(crate) fn provider_witness_chunks() -> Vec<StreamChunk> {
    vec![
        StreamChunk::ProviderResponseWitness(swage_core::ProviderResponseWitness {
            http_status: 200,
            request_id: Some("req-123".into()),
            model: None,
            terminal_event: Some("message_stop".into()),
            stop_reason: Some("end_turn".into()),
            usage: Some(swage_core::TokenUsage::new(9, 2)),
            content_blocks: vec![swage_core::ProviderContentBlockWitness {
                block_type: "text".into(),
                count: 1,
                bytes: 6,
            }],
        }),
        StreamChunk::Delta {
            content: "answer".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]
}

/// Takes each plain completion's request and then fails as too busy. It says
/// what it was sent: the text of the last message.
pub(crate) struct OverloadedProvider;

#[async_trait]
impl LlmProvider for OverloadedProvider {
    fn model_id(&self) -> &str {
        "overloaded"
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
        report: &swage_provider::CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let asked = request.messages.last().map(|m| m.text_content());
        report(swage_provider::CallObservation::RequestSent {
            model: self.model_id().into(),
            request: serde_json::json!(asked),
        });
        Err(ProviderError::Overloaded {
            provider: self.model_id().into(),
            message: "busy".into(),
            retry_after: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("plain completions only")
    }

    fn stream(
        &self,
        _: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        unimplemented!("plain completions only")
    }
}

/// A mock provider that streams a fixed sequence of chunks.
pub(crate) struct MockProvider {
    chunks: std::sync::Mutex<Vec<StreamChunk>>,
    /// When set, plain completions (the summarising calls compaction and
    /// succession make) fail; streaming turns are unaffected.
    completion_fails: bool,
    completion_text: String,
}

impl MockProvider {
    pub(crate) fn new(chunks: Vec<StreamChunk>) -> Self {
        Self {
            chunks: std::sync::Mutex::new(chunks),
            completion_fails: false,
            completion_text: "Compacted history".into(),
        }
    }

    pub(crate) fn with_failing_completions(chunks: Vec<StreamChunk>) -> Self {
        Self {
            completion_fails: true,
            ..Self::new(chunks)
        }
    }

    pub(crate) fn with_completion_text(mut self, text: &str) -> Self {
        text.clone_into(&mut self.completion_text);
        self
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    fn model_id(&self) -> &str {
        "mock-model"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        if self.completion_fails {
            return Err(ProviderError::Network {
                provider: "mock".to_string(),
                message: "completions are down".to_string(),
            });
        }
        Ok(CompletionResponse {
            content: self.completion_text.clone(),
            usage: Some(swage_core::TokenUsage::new(1, 1)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &swage_provider::CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        report(swage_provider::CallObservation::RequestSent {
            model: self.model_id().to_owned(),
            request: self.provider_request_snapshot(&request, false),
        });
        self.complete(request).await
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("not used in streaming tests")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let chunks = {
            let mut lock = self.chunks.lock().expect("mock lock poisoned");
            std::mem::take(&mut *lock)
        };
        Box::pin(stream::iter(chunks))
    }
}

/// A mock provider supporting multiple streaming rounds.
pub(crate) struct MultiRoundMockProvider {
    rounds: std::sync::Mutex<std::collections::VecDeque<Vec<StreamChunk>>>,
}

impl MultiRoundMockProvider {
    pub(crate) fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            rounds: std::sync::Mutex::new(rounds.into_iter().collect()),
        }
    }
}

/// A multi-round provider whose final configured round remains open after its chunks.
pub(crate) struct PendingFinalRoundProvider {
    rounds: std::sync::Mutex<std::collections::VecDeque<Vec<StreamChunk>>>,
}

impl PendingFinalRoundProvider {
    pub(crate) fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            rounds: std::sync::Mutex::new(rounds.into_iter().collect()),
        }
    }
}

#[async_trait]
impl LlmProvider for PendingFinalRoundProvider {
    fn model_id(&self) -> &str {
        "mock-pending-final-round"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("not used in multi-round cancellation tests")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("not used in multi-round cancellation tests")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let (chunks, is_final_round) = {
            let mut rounds = self.rounds.lock().expect("mock lock poisoned");
            let chunks = rounds.pop_front().unwrap_or_default();
            (chunks, rounds.is_empty())
        };
        let chunks = stream::iter(chunks);
        if is_final_round {
            Box::pin(chunks.chain(stream::pending()))
        } else {
            Box::pin(chunks)
        }
    }
}

/// A multi-round provider that records every incoming request.
pub(crate) struct CapturingMultiRoundProvider {
    rounds: std::sync::Mutex<std::collections::VecDeque<Vec<StreamChunk>>>,
    captured: Arc<std::sync::Mutex<Vec<CompletionRequest>>>,
}

impl CapturingMultiRoundProvider {
    pub(crate) fn new(
        rounds: Vec<Vec<StreamChunk>>,
    ) -> (Self, Arc<std::sync::Mutex<Vec<CompletionRequest>>>) {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                rounds: std::sync::Mutex::new(rounds.into_iter().collect()),
                captured: Arc::clone(&captured),
            },
            captured,
        )
    }
}

#[async_trait]
impl LlmProvider for CapturingMultiRoundProvider {
    fn model_id(&self) -> &str {
        "mock-capturing-multi-round"
    }

    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        serde_json::json!({
            "provider": "capturing-multi-round",
            "stream": stream,
            "message_count": request.messages.len(),
        })
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        // Its rounds are the turns' own, so it writes no summary of them.
        Err(ProviderError::Network {
            provider: "mock-multi-round".into(),
            message: "no summary is written".into(),
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("not used in multi-round tests")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        self.captured.lock().unwrap().push(request);
        let chunks = self
            .rounds
            .lock()
            .expect("mock lock poisoned")
            .pop_front()
            .unwrap_or_default();
        Box::pin(stream::iter(chunks))
    }
}

#[async_trait]
impl LlmProvider for MultiRoundMockProvider {
    fn model_id(&self) -> &str {
        "mock-multi-round"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("not used in multi-round tests")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("not used in multi-round tests")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let chunks = self
            .rounds
            .lock()
            .expect("mock lock poisoned")
            .pop_front()
            .unwrap_or_default();
        Box::pin(stream::iter(chunks))
    }
}

pub(crate) const INTERRUPTED_PARTIAL: &str = "The response shown before cancellation.";

/// A mock provider whose stream emits a known partial response, then blocks forever.
pub(crate) struct PendingProvider;

#[async_trait]
impl LlmProvider for PendingProvider {
    fn model_id(&self) -> &str {
        "pending-model"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("not used in cancellation tests")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("not used in cancellation tests")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        Box::pin(
            futures::stream::once(async {
                StreamChunk::Delta {
                    content: INTERRUPTED_PARTIAL.to_string(),
                }
            })
            .chain(futures::stream::pending()),
        )
    }
}

/// A mock provider whose stream reports its first poll, then remains open without emitting.
pub(crate) struct EmptyPendingProvider {
    pub(crate) stream_polled: Arc<Notify>,
}

#[async_trait]
impl LlmProvider for EmptyPendingProvider {
    fn model_id(&self) -> &str {
        "empty-pending-model"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("not used in cancellation tests")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("not used in cancellation tests")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let stream_polled = Arc::clone(&self.stream_polled);
        Box::pin(futures::stream::poll_fn(move |_cx| {
            stream_polled.notify_one();
            std::task::Poll::Pending
        }))
    }
}

pub(crate) struct CapturingProvider {
    captured: Arc<std::sync::Mutex<Option<CompletionRequest>>>,
    chunks: Vec<StreamChunk>,
}

impl CapturingProvider {
    pub(crate) fn new(
        chunks: Vec<StreamChunk>,
    ) -> (Self, Arc<std::sync::Mutex<Option<CompletionRequest>>>) {
        let captured = Arc::new(std::sync::Mutex::new(None));
        (
            Self {
                captured: Arc::clone(&captured),
                chunks,
            },
            captured,
        )
    }
}

#[async_trait]
impl LlmProvider for CapturingProvider {
    fn model_id(&self) -> &str {
        "capturing-model"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unimplemented!()
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!()
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        *self.captured.lock().unwrap() = Some(request);
        Box::pin(stream::iter(self.chunks.clone()))
    }
}

/// An OpenAI-protocol endpoint at `route` that records each request body
/// and answers every one with a short streamed reply.
pub(crate) async fn spawn_answering_capture_endpoint(
    route: &'static str,
) -> (String, Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
    use axum::{Json, Router, http::header, routing::post};

    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&bodies);
    let app = Router::new().route(
        route,
        post(move |Json(body): Json<serde_json::Value>| {
            let captured = Arc::clone(&captured);
            async move {
                captured.lock().unwrap().push(body);
                (
                    [(header::CONTENT_TYPE, "text/event-stream")],
                    concat!(
                        "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"c\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    ),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind capture endpoint");
    let addr = listener.local_addr().expect("capture endpoint address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve capture endpoint");
    });
    (format!("http://{addr}/v1"), bodies)
}

/// Serves `{route}` on a fresh local port, recording each request body and
/// answering that the model is missing so neither a retry nor a change to
/// the message layout can make the request succeed.
pub(crate) async fn spawn_rejecting_capture_endpoint(
    route: &'static str,
) -> (String, Arc<std::sync::Mutex<Vec<serde_json::Value>>>) {
    use axum::{Json, Router, http::StatusCode, routing::post};

    let bodies = Arc::new(std::sync::Mutex::new(Vec::new()));
    let captured = Arc::clone(&bodies);
    let app = Router::new().route(
        route,
        post(move |Json(body): Json<serde_json::Value>| {
            let captured = Arc::clone(&captured);
            async move {
                captured.lock().unwrap().push(body);
                (StatusCode::NOT_FOUND, "model not found")
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind capture endpoint");
    let addr = listener.local_addr().expect("capture endpoint address");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve capture endpoint");
    });
    (format!("http://{addr}/v1"), bodies)
}

/// The origins of an endpoint and the address it redirects requests to.
/// Hold the latter port open without listening so it refuses connections.
pub(crate) async fn spawn_redirect_to_closed_port() -> (String, String) {
    let refusing = tokio::net::TcpSocket::new_v4().unwrap();
    refusing.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let next = format!("http://{}", refusing.local_addr().unwrap());
    let location = format!("{next}/private?token=hidden");
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .fallback(move || async move { axum::response::Redirect::temporary(&location) });
    tokio::spawn(async move {
        let _reserved = refusing;
        axum::serve(listener, app).await.unwrap();
    });
    (origin, next)
}

/// An endpoint that refuses every key, and how many requests it had.
pub(crate) async fn spawn_endpoint_refusing_every_key()
-> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let received = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = Arc::clone(&received);
    let app = axum::Router::new().fallback(move || async move {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        axum::http::StatusCode::UNAUTHORIZED
    });
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", socket.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    (url, received)
}

/// Save settings whose one model, the default, is served at `url`.
pub(crate) async fn save_one_model_at(state: &crate::state::AppState, url: &str) {
    crate::settings::save_settings(
        state,
        serde_json::from_value(serde_json::json!({
            "default_provider": "local",
            "providers": {
                "local": { "protocol": "openai", "api": "chat_completions", "base_url": url },
            },
            "default_model": "local:chat",
            "models": {
                "local:chat": { "provider_id": "local", "model_id": "chat", "aliases": [] },
            },
            "generation_presets": {},
        }))
        .unwrap(),
    )
    .await
    .unwrap();
}
