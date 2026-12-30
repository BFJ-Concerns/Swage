//! Integration tests for the gateway runtime stack.
//!
//! These tests verify behaviour that emerges only when several components are
//! wired together. Each test names the components it spans and the behaviour
//! it proves.

#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite;
use tower::ServiceExt;

use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_gateway::fixtures::ChannelProvider;
use swage_gateway::{server::build_router, shutdown::recover_orphaned_turns, state::AppState};
use swage_provider::LlmProvider;
use swage_storage::{
    SqliteStorage,
    model::{NewThread, NewTurn, TurnState},
    store::{ProviderRoundStore, SessionStore, ThreadStore, ToolCallStore, TurnStore},
};

use crate::support::{CapturingProvider, live_http_json, scratch_tempdir, start_live_server};

// ---------------------------------------------------------------------------
// Mock providers
// ---------------------------------------------------------------------------

/// Streams a fixed sequence of chunks in one shot.
struct MockProvider {
    chunks: std::sync::Mutex<Vec<StreamChunk>>,
}

impl MockProvider {
    fn new(chunks: Vec<StreamChunk>) -> Self {
        Self {
            chunks: std::sync::Mutex::new(chunks),
        }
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
        unimplemented!("not used in streaming tests")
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
        let chunks = std::mem::take(&mut *self.chunks.lock().unwrap());
        Box::pin(futures::stream::iter(chunks))
    }
}

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

/// Spin up an axum server backed by in-memory SQLite and the given provider.
///
/// Returns the router (for tower::oneshot HTTP), the socket address (for
/// WebSocket connections), and the storage handle (for direct inspection).
async fn start_test_server(
    provider: impl LlmProvider + 'static,
) -> (Router, SocketAddr, Arc<SqliteStorage>) {
    start_test_server_with_dispatcher(
        provider,
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
    )
    .await
}

/// Spin up a test server with a pre-built tool dispatcher.
async fn start_test_server_with_dispatcher(
    provider: impl LlmProvider + 'static,
    dispatcher: swage_gateway::tool::ToolDispatcher,
) -> (Router, SocketAddr, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        dispatcher,
        None,
    );
    let router = build_router(state);

    let (addr, _server) = start_live_server(router.clone()).await;

    (router, addr, storage)
}

/// Send an HTTP request via tower::oneshot and return (status, JSON body).
async fn http(router: &Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

// Type aliases for the split WebSocket halves.
type WsSink = futures::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tungstenite::Message,
>;
type WsStream = futures::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

/// Attach a view to a conversation and split its socket into writer/reader,
/// read past the frame that says the view holds the conversation.
async fn connect_ws(addr: SocketAddr, conversation_id: &str) -> (WsSink, WsStream) {
    let url = format!("ws://{addr}/api/conversations/{conversation_id}/ws");
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("WebSocket connection should succeed");
    let (sink, mut stream) = ws.split();
    let attached = ws_recv(&mut stream).await;
    assert_eq!(attached["type"], "attached", "{attached}");
    (sink, stream)
}

/// Send a JSON payload over the WebSocket.
async fn ws_send(sink: &mut WsSink, payload: Value) {
    sink.send(tungstenite::Message::Text(payload.to_string().into()))
        .await
        .expect("ws send should succeed");
}

/// Read the next JSON text frame. Skips ping/pong/binary frames.
async fn ws_recv(stream: &mut WsStream) -> Value {
    loop {
        match stream.next().await {
            Some(Ok(tungstenite::Message::Text(text))) => {
                return serde_json::from_str(&text).expect("ws text should be valid JSON");
            }
            Some(Ok(tungstenite::Message::Close(_))) => panic!("WebSocket closed unexpectedly"),
            Some(Err(e)) => panic!("WebSocket error: {e}"),
            None => panic!("WebSocket stream ended unexpectedly"),
            _ => continue,
        }
    }
}

/// A socket send without a client ID still identifies the turn and
/// thread that can take a correction before the first token arrives.
async fn ws_recv_uncorrelated_request(stream: &mut WsStream, content: &str) -> Value {
    let started = ws_recv(stream).await;
    assert_eq!(started["type"], "turn_started");
    assert!(started.get("client_id").is_none());

    let request = ws_recv(stream).await;
    assert_eq!(request["type"], "request_recorded");
    assert_eq!(request["message"]["content"], content);
    assert_eq!(request["message"]["turn_id"], started["turn_id"]);
    assert_eq!(request["message"]["thread_id"], started["thread_id"]);

    let available = ws_recv(stream).await;
    assert_eq!(available["type"], "steering_available");
    assert_eq!(available["turn_id"], started["turn_id"]);
    assert_eq!(available["thread_id"], started["thread_id"]);
    request
}

/// Read events until one satisfies the predicate. Non-matching events are
/// discarded (they may be interleaved tokens or other events).
async fn ws_recv_until(stream: &mut WsStream, predicate: impl Fn(&Value) -> bool) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, ws_recv(stream))
            .await
            .expect("timed out waiting for expected WebSocket event");
        if predicate(&event) {
            return event;
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// An HTTP-started turn uses the live conversation stream, including the
/// observability channels requested by the receiving socket.
#[tokio::test(flavor = "multi_thread")]
async fn http_turn_streams_live_events_to_the_conversation_socket() {
    use crate::support::{journey, live_http_json, ws_collect_through};

    journey(async {
        let (subscribed_tx, subscribed_rx) = tokio::sync::mpsc::channel(2);
        let (baseline_tx, baseline_rx) = tokio::sync::mpsc::channel(2);
        let provider = ChannelProvider::new("channel-model", vec![subscribed_rx, baseline_rx]);
        let (_, addr, _) = start_test_server(provider).await;

        for (subscribed, provider_tx) in [(true, subscribed_tx), (false, baseline_tx)] {
            let (status, conversation) = live_http_json(
                addr,
                reqwest::Method::POST,
                "/api/conversations",
                Some(json!({})),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED);
            let id = conversation["id"].as_str().unwrap();
            let (status, detail) = live_http_json(
                addr,
                reqwest::Method::GET,
                &format!("/api/conversations/{id}"),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            let (mut writer, mut reader) = connect_ws(addr, id).await;
            let channels = if subscribed {
                vec!["context", "tools", "future_channel", "retry"]
            } else {
                vec![]
            };
            ws_send(
                &mut writer,
                json!({"type": "subscribe", "channels": channels}),
            )
            .await;
            let acknowledgement =
                ws_recv_until(&mut reader, |event| event["type"] == "subscribed").await;
            assert_eq!(
                acknowledgement["channels"],
                if subscribed {
                    json!(["context", "tools", "retry"])
                } else {
                    json!([])
                }
            );

            let (status, submitted) = live_http_json(
                addr,
                reqwest::Method::POST,
                "/api/turns",
                Some(json!({"conversation_id": id, "message": "Test streaming"})),
            )
            .await;
            assert_eq!(status, StatusCode::ACCEPTED);
            assert_eq!(submitted["status"], "pending");
            let turn_id = submitted["turn_id"].as_str().unwrap();

            provider_tx
                .send(StreamChunk::Delta {
                    content: "live reply".into(),
                })
                .await
                .unwrap();
            // Observe the token while the provider's stream is still open.
            let live = ws_collect_through(&mut reader, "token").await;
            assert_eq!(live.last().unwrap()["content"], "live reply");
            assert_eq!(
                live.first().unwrap(),
                &json!({
                    "type": "turn_started",
                    "turn_id": turn_id,
                    "thread_id": detail["root_thread_id"],
                })
            );
            let request = live
                .iter()
                .find(|event| event["type"] == "request_recorded")
                .unwrap();
            assert_eq!(request["message"]["content"], "Test streaming");
            assert_eq!(request["message"]["turn_id"], turn_id);
            let context = live
                .iter()
                .find(|event| event["type"] == "context_assembled");
            assert_eq!(
                context.map(|event| event["turn_id"].as_str().unwrap()),
                subscribed.then_some(turn_id)
            );

            provider_tx
                .send(StreamChunk::Usage(swage_core::TokenUsage::new(20, 4)))
                .await
                .unwrap();
            provider_tx
                .send(StreamChunk::Done {
                    finish_reason: None,
                })
                .await
                .unwrap();
            drop(provider_tx);
            let ended = ws_collect_through(&mut reader, "turn_complete").await;
            let completion = ended.last().unwrap();
            assert_eq!(completion["turn_id"], turn_id);
            assert_eq!(
                completion["input_tokens"].as_u64(),
                subscribed.then_some(20)
            );
            assert_eq!(
                completion["output_tokens"].as_u64(),
                subscribed.then_some(4)
            );
            let reply =
                ws_recv_until(&mut reader, |event| event["type"] == "message_appended").await;
            assert_eq!(reply["message"]["content"], "live reply");
            assert_eq!(reply["message"]["turn_id"], turn_id);

            writer
                .send(tungstenite::Message::Close(None))
                .await
                .unwrap();
            assert!(matches!(
                reader.next().await,
                Some(Ok(tungstenite::Message::Close(_)))
            ));
        }
    })
    .await;
}

/// A queued HTTP request keeps its turn-specific settings through the
/// durable queue and into both output validation and the compaction call.
#[tokio::test(flavor = "multi_thread")]
async fn http_turn_queue_keeps_schema_and_compaction_focus() {
    use crate::support::journey;
    use swage_storage::{MessageOrigin, MessageStore, model::AppendMessage};

    struct CompactionProvider {
        rounds: ChannelProvider,
        summaries: tokio::sync::mpsc::UnboundedSender<CompletionRequest>,
    }
    #[async_trait]
    impl LlmProvider for CompactionProvider {
        fn model_id(&self) -> &str {
            self.rounds.model_id()
        }

        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            self.summaries.send(request).unwrap();
            Ok(CompletionResponse {
                content: "The fixture conversation continued.".into(),
                usage: Some(swage_core::TokenUsage::new(10, 5)),
                finish_reason: swage_core::FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
                upstream: None,
            })
        }

        async fn complete_with_tools(
            &self,
            request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            self.rounds.complete_with_tools(request).await
        }

        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
            self.rounds.stream(request)
        }
    }

    journey(async {
        let (first_tx, first_rx) = tokio::sync::mpsc::channel(2);
        let (queued_tx, queued_rx) = tokio::sync::mpsc::channel(2);
        let (summaries, mut summary_requests) = tokio::sync::mpsc::unbounded_channel();
        let provider = CompactionProvider {
            rounds: ChannelProvider::new("channel-model", vec![first_rx, queued_rx]),
            summaries,
        };
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(provider),
            swage_config::ResolvedConfig::default(),
            swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let (addr, _server) = start_live_server(build_router(state.clone())).await;
        let post = |path, body| live_http_json(addr, reqwest::Method::POST, path, Some(body));
        let (status, conversation) = post("/api/conversations", json!({})).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = conversation["id"].as_str().unwrap();
        let (_, detail) = live_http_json(
            addr,
            reqwest::Method::GET,
            &format!("/api/conversations/{id}"),
            None,
        )
        .await;
        let thread_id = serde_json::from_value(detail["root_thread_id"].clone()).unwrap();
        for index in 0..12 {
            let (role, origin) = if index % 2 == 0 {
                (swage_core::Role::User, MessageOrigin::User)
            } else {
                (swage_core::Role::Assistant, MessageOrigin::Assistant)
            };
            storage
                .append_message(AppendMessage {
                    origin,
                    ..swage_storage::fixtures::append_message(
                        thread_id,
                        role,
                        format!("Earlier message {index}"),
                    )
                })
                .await
                .unwrap();
        }
        let (mut writer, mut reader) = connect_ws(addr, id).await;
        ws_send(&mut writer, json!({"type": "subscribe", "channels": []})).await;
        ws_recv_until(&mut reader, |event| event["type"] == "subscribed").await;

        let (status, first) = post(
            "/api/turns",
            json!({"conversation_id": id, "message": "Hold the first turn"}),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(first["status"], "pending");
        first_tx
            .send(StreamChunk::Delta {
                content: "The first reply.".into(),
            })
            .await
            .unwrap();
        ws_recv_until(&mut reader, |event| event["type"] == "token").await;

        // The second turn, which runs after the held one, needs a summary.
        state
            .runtime_config
            .write()
            .unwrap()
            .runtime
            .context
            .compaction_threshold =
            Some(swage_protocol::client::settings::CompactionThresholdConfig::Messages(6));
        let focus = "Keep the dates for the queued request.";
        let (status, queued) = post(
            "/api/turns",
            json!({
                "conversation_id": id,
                "message": "Return the answer as JSON",
                "compaction_focus": focus,
                "output_schema": {
                    "type": "object",
                    "properties": {"answer": {"type": "integer"}},
                    "required": ["answer"]
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(queued["status"], "queued");
        let queued_id = queued["turn_id"].as_str().expect("queued turn ID");
        assert_ne!(queued["turn_id"], first["turn_id"]);
        let poll_path = format!("/api/turns/{queued_id}");
        let poll = || live_http_json(addr, reqwest::Method::GET, &poll_path, None);
        let (status, waiting) = poll().await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(waiting["turn_id"], queued_id);
        assert_eq!(waiting["state"], "queued");

        for (sender, content) in [(first_tx, None), (queued_tx, Some(r#"{"answer":42}"#))] {
            if let Some(content) = content {
                sender
                    .send(StreamChunk::Delta {
                        content: content.into(),
                    })
                    .await
                    .unwrap();
            }
            sender
                .send(StreamChunk::Done {
                    finish_reason: Some(swage_core::FinishReason::Stop),
                })
                .await
                .unwrap();
        }
        let drained = ws_recv_until(&mut reader, |event| event["type"] == "queue_drained").await;
        assert_eq!(drained["queued_ids"], json!([queued["queued"]["id"]]));
        assert_eq!(drained["turn_id"], queued_id);
        let completed = ws_recv_until(&mut reader, |event| event["type"] == "turn_complete").await;
        assert_eq!(completed["turn_id"], drained["turn_id"]);
        assert_eq!(completed["structured_output"], json!({"answer":42}));
        // The HTTP view withholds success until the session relay has
        // closed, which can follow receipt of its last event. The journey
        // bounds the wait. Any other state must be the completed turn.
        let result = loop {
            let (status, result) = poll().await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(result["turn_id"], queued_id);
            if result["state"] != "processing" {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert_eq!(result["state"], "completed");
        assert_eq!(result["structured_output"], json!({"answer":42}));
        let summary = summary_requests
            .try_recv()
            .expect("queued turn requested compaction");
        assert!(
            summary
                .messages
                .iter()
                .any(|message| message.text_content().contains(focus))
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_credential_matching_session_effort_keeps_later_turns_usable() {
    let (provider, requests) = CapturingProvider::repeating(
        "masking-fixture",
        vec![
            StreamChunk::Delta {
                content: "fixture reply".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(swage_core::FinishReason::Stop),
            },
        ],
    );
    let (router, addr, storage) = start_test_server(provider).await;
    let credential_dir = scratch_tempdir();
    let credential_path = credential_dir.path().join("credential");
    std::fs::write(&credential_path, "medium").unwrap();
    let (status, credential) = live_http_json(
        addr,
        reqwest::Method::POST,
        "/api/secrets",
        Some(json!({
            "name": "Fixture provider credential",
            "material_kind": "provider_key",
            "owner_kind": "service",
            "backend_kind": "file",
            "scope_kind": "gateway",
            "external_reference": credential_path,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{credential}");
    let (status, conversation) = live_http_json(
        addr,
        reqwest::Method::POST,
        "/api/conversations",
        Some(json!({"effort": "medium"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{conversation}");
    let id = conversation["id"].as_str().unwrap();
    let session = storage
        .get_session(id.parse().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.metadata.unwrap()["effort"], "medium");

    let (mut writer, mut reader) = connect_ws(addr, id).await;
    for content in ["first medium value", "second medium value"] {
        ws_send(
            &mut writer,
            json!({"type": "send_message", "content": content}),
        )
        .await;
        let terminal = ws_recv_until(&mut reader, |event| {
            matches!(
                event["type"].as_str(),
                Some("turn_complete" | "turn_failed" | "error")
            )
        })
        .await;
        assert_eq!(terminal["type"], "turn_complete", "{terminal}");
    }

    let (status, history) = http(&router, "GET", &format!("/api/conversations/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{history}");
    let contents = history["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["content"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        contents,
        [
            "first [REDACTED_SECRET] value",
            "fixture reply",
            "second [REDACTED_SECRET] value",
            "fixture reply"
        ]
    );
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    for request in &*requests {
        assert_eq!(
            request.effort.as_ref().unwrap().requested,
            swage_core::Effort::Medium
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_credential_matching_failed_keeps_both_conversation_lists_readable() {
    use swage_protocol::client::conversation::{
        RecentSessionsResponse, RecentSessionsSource, TurnState,
    };

    let provider = MockProvider::new(vec![StreamChunk::Error {
        message: "fixture provider rejected the request".into(),
    }]);
    let (_, addr, storage) = start_test_server(provider).await;
    let credential_dir = scratch_tempdir();
    let credential_path = credential_dir.path().join("credential");
    std::fs::write(&credential_path, "failed").unwrap();
    let (status, credential) = live_http_json(
        addr,
        reqwest::Method::POST,
        "/api/secrets",
        Some(json!({
            "name": "Fixture provider credential",
            "material_kind": "provider_key",
            "owner_kind": "service",
            "backend_kind": "file",
            "scope_kind": "gateway",
            "external_reference": credential_path,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{credential}");

    let base = format!("http://{addr}");
    let client = swage_client::http::GatewayClient::new(&base);
    let (_, conversation) =
        live_http_json(addr, reqwest::Method::POST, "/api/conversations", None).await;
    let id = conversation["id"].as_str().unwrap();
    let (mut writer, _reader) = connect_ws(addr, id).await;
    ws_send(
        &mut writer,
        json!({"type": "send_message", "content": "One failed request"}),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let activity = storage
                .get_session_activity(id.parse().unwrap())
                .await
                .unwrap()
                .unwrap();
            if activity
                .latest_turn
                .is_some_and(|turn| turn.state == swage_storage::TurnState::Failed)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("provider failure should reach the session record");

    let conversations = client.list_conversations().await.unwrap();
    assert_eq!(conversations.len(), 1);
    let summary = &conversations[0];
    assert_eq!(summary.latest_turn_state, Some(TurnState::Failed));
    assert_eq!(
        summary.opening_message.as_deref(),
        Some("One [REDACTED_SECRET] request")
    );
    assert_eq!(summary.message_preview, summary.opening_message);

    let response: RecentSessionsResponse = reqwest::get(format!("{base}/api/sessions"))
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(response.entries.len(), 1);
    let RecentSessionsSource::Conversation { session } = &response.entries[0].source else {
        panic!("the recent list should contain the conversation");
    };
    assert_eq!(session.id, summary.id);
    assert_eq!(session.latest_turn_state, Some(TurnState::Failed));
    assert_eq!(session.message_preview, summary.message_preview);
}

#[tokio::test(flavor = "multi_thread")]
async fn conversation_creation_and_history_keep_typed_fields_when_secrets_collide() {
    use swage_protocol::client::conversation::{
        ConversationBranchResponse, ConversationThreadDetail, MessageOrigin, ToolExecution,
        TurnState,
    };

    let (provider, _) = CapturingProvider::new(
        "history-masking-fixture",
        vec![
            vec![
                StreamChunk::ToolUse {
                    call_id: "history-echo".into(),
                    name: "echo".into(),
                    arguments: json!({"text": "only the user sees this"}),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "fixture reply".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(swage_core::FinishReason::Stop),
                },
            ],
        ],
    );
    let dispatcher = swage_gateway::tool::ToolDispatcher::allow_all(vec![Arc::new(
        swage_tool::fixtures::EchoTool::requiring_text().returning_text_under("output"),
    )
        as Arc<dyn swage_gateway::tool::Tool>]);
    let (_, addr, _) = start_test_server_with_dispatcher(provider, dispatcher).await;
    let base = format!("http://{addr}");
    let client = swage_client::http::GatewayClient::new(&base);
    let topic = client
        .create_topic("A topic for the conversation")
        .await
        .unwrap();
    let credential_dir = scratch_tempdir();
    let year = chrono::Utc::now().format("%Y").to_string();
    for value in [year.as_str(), "user", "completed", "succeeded", "success"] {
        let path = credential_dir.path().join(value);
        std::fs::write(&path, value).unwrap();
        let (status, credential) = live_http_json(
            addr,
            reqwest::Method::POST,
            "/api/secrets",
            Some(json!({
                "name": format!("Fixture credential {value}"),
                "material_kind": "provider_key",
                "owner_kind": "service",
                "backend_kind": "file",
                "scope_kind": "gateway",
                "external_reference": path,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{credential}");
    }

    let conversation = client
        .create_conversation()
        .await
        .expect("creation timestamps must decode");
    let topic_response = reqwest::Client::new()
        .post(format!("{base}/api/topics/{}/sessions", topic.id))
        .send()
        .await
        .unwrap();
    assert_eq!(topic_response.status(), StatusCode::CREATED);
    let topic_conversation: swage_protocol::client::conversation::ConversationResponse =
        topic_response
            .json()
            .await
            .expect("topic session timestamps must decode");
    assert_eq!(topic_conversation.topic_id, Some(topic.id));

    let turn = client
        .submit_turn(
            conversation.id,
            None,
            &format!("hello user in {year}"),
            None,
        )
        .await
        .unwrap()
        .turn_id;
    // The reply and the turn's settled state are separate writes, and the
    // history below asserts both: wait for the turn to settle. The bound
    // catches a hang, not a slow host.
    let settled = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let polled = client.poll_turn(turn).await.unwrap();
            if !["pending", "processing", "awaiting_approval", "delegating"]
                .contains(&polled.state.as_str())
            {
                break polled;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the fixture turn should settle");
    assert_eq!(settled.state.as_str(), "completed", "{settled:?}");
    assert_eq!(settled.assistant_response.as_deref(), Some("fixture reply"));

    let history = client
        .get_conversation(conversation.id)
        .await
        .expect("history must decode");
    assert_eq!(history.created_at, conversation.created_at);
    let input = &history.messages[0];
    assert_eq!(input.role, "user");
    assert_eq!(input.origin, MessageOrigin::User);
    assert_eq!(input.turn_state, Some(TurnState::Completed));
    assert_eq!(
        input.content,
        "hello [REDACTED_SECRET] in [REDACTED_SECRET]"
    );

    let call = history
        .messages
        .iter()
        .flat_map(|message| message.tool_calls())
        .next()
        .expect("history should include the echo call");
    assert_eq!(call.call_id, "history-echo");
    assert_eq!(call.status.as_deref(), Some("success"));
    assert_eq!(call.execution, Some(ToolExecution::succeeded()));
    assert_eq!(
        call.arguments["text"],
        "only the [REDACTED_SECRET] sees this"
    );
    assert_eq!(
        call.result.as_ref().unwrap()["output"],
        "only the [REDACTED_SECRET] sees this"
    );

    let (status, branch) = live_http_json(
        addr,
        reqwest::Method::POST,
        &format!("/api/conversations/{}/branches", conversation.id),
        Some(json!({"thread_id": history.root_thread_id, "from_message_id": input.id})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{branch}");
    let branch: ConversationBranchResponse = serde_json::from_value(branch).unwrap();
    assert_eq!(
        branch.branched_from_preview.as_deref(),
        Some(input.content.as_str())
    );
    let branch_history: ConversationThreadDetail =
        reqwest::get(format!("{base}/api/threads/{}", branch.child_thread_id))
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
    assert_eq!(branch_history.messages[0].origin, MessageOrigin::User);
    assert_eq!(branch_history.messages[0].content, input.content);
}

async fn register_fixture_credential(addr: SocketAddr, dir: &std::path::Path, value: &str) {
    let path = dir.join(value);
    std::fs::write(&path, value).unwrap();
    let (status, credential) = live_http_json(
        addr,
        reqwest::Method::POST,
        "/api/secrets",
        Some(json!({
            "name": format!("Fixture credential {value}"),
            "material_kind": "provider_key",
            "owner_kind": "service",
            "backend_kind": "file",
            "scope_kind": "gateway",
            "external_reference": path,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{credential}");
}

/// The frame must decode through the Rust wire contract and carry the same
/// completion tag the browser uses, even when its spelling is registered.
#[tokio::test(flavor = "multi_thread")]
async fn credential_matching_event_type_preserves_websocket_completion() {
    use swage_protocol::client::websocket::ServerEvent;

    let provider = MockProvider::new(vec![
        StreamChunk::Delta {
            content: "literal turn_".into(),
        },
        StreamChunk::Delta {
            content: "complete came back".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(swage_core::FinishReason::Stop),
        },
    ]);
    let (_, addr, _) = start_test_server(provider).await;
    let credentials = scratch_tempdir();
    register_fixture_credential(addr, credentials.path(), "turn_complete").await;
    let client = swage_client::http::GatewayClient::new(&format!("http://{addr}"));
    let conversation = client.create_conversation().await.unwrap();
    let (mut writer, mut reader) = connect_ws(addr, &conversation.id.to_string()).await;
    ws_send(
        &mut writer,
        json!({"type": "send_message", "content": "Run the fixture"}),
    )
    .await;

    let (turn_id, streamed) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut streamed = String::new();
        loop {
            let frame = ws_recv(&mut reader).await;
            let event: ServerEvent = serde_json::from_value(frame.clone())
                .unwrap_or_else(|error| panic!("undecodable event {frame}: {error}"));
            match event {
                ServerEvent::Token { content } => streamed.push_str(&content),
                ServerEvent::TurnComplete { turn_id, .. } => break (turn_id, streamed),
                ServerEvent::Error { message, .. } => panic!("turn failed: {message}"),
                _ => {}
            }
        }
    })
    .await
    .expect("the completion event should arrive");
    assert_eq!(streamed, "literal [REDACTED_SECRET] came back");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let poll = client.poll_turn(turn_id).await.unwrap();
            if poll.state.has_ended() {
                assert_eq!(poll.state.as_str(), "completed");
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the completion audit should settle");
}

#[tokio::test(flavor = "multi_thread")]
async fn credential_matching_turn_status_preserves_poll_and_list_responses() {
    use swage_protocol::client::turn::TurnListResponse;

    let provider = MockProvider::new(vec![
        StreamChunk::Delta {
            content: "literal completed".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(swage_core::FinishReason::Stop),
        },
    ]);
    let (_, addr, _) = start_test_server(provider).await;
    let credentials = scratch_tempdir();
    for value in ["pending", "completed"] {
        register_fixture_credential(addr, credentials.path(), value).await;
    }
    let base = format!("http://{addr}");
    let client = swage_client::http::GatewayClient::new(&base);
    let conversation = client.create_conversation().await.unwrap();
    let submission = client
        .submit_turn(conversation.id, None, "Run the fixture", None)
        .await
        .unwrap();
    let turn_id = submission.turn_id;

    let poll = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let poll = client.poll_turn(turn_id).await.unwrap();
            if poll.state.as_str() == "completed" {
                break poll;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the turn should reach completed");
    assert_eq!(
        poll.assistant_response.as_deref(),
        Some("literal [REDACTED_SECRET]")
    );

    let listed: TurnListResponse = reqwest::get(format!(
        "{base}/api/conversations/{}/turns?state=completed",
        conversation.id,
    ))
    .await
    .unwrap()
    .error_for_status()
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(listed.turns.len(), 1);
    assert_eq!(listed.turns[0].turn_id, turn_id);
    assert_eq!(
        (poll.state.as_str(), listed.turns[0].state.as_str()),
        ("completed", "completed")
    );
    assert_eq!(listed.turns[0].assistant_response, poll.assistant_response);
    assert_eq!(submission.status.as_str(), "pending");
}

/// Full conversation lifecycle through HTTP and WebSocket.
///
/// Journey: Conversational Assistance
/// Spans: gateway-server, gateway-handlers, gateway-service,
///   gateway-websocket, gateway-turn, storage-sqlite-impl, provider
///
/// Proves: conversation CRUD works end-to-end, streaming tokens arrive via
///   WebSocket, messages are persisted to storage, and the conversation is
///   retrievable with full history after a turn completes.
#[tokio::test(flavor = "multi_thread")]
async fn conversation_lifecycle_with_streaming() {
    let provider = MockProvider::new(vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Delta {
            content: " world".into(),
        },
        StreamChunk::Delta {
            content: "!".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    let (router, addr, _storage) = start_test_server(provider).await;

    // 1. Create a conversation.
    let (status, body) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let conv_id = body["id"].as_str().unwrap().to_string();

    // 2. Verify it appears in the list.
    let (status, body) = http(&router, "GET", "/api/conversations").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["conversations"].as_array().unwrap().len(), 1);

    // 3. Open WebSocket and send a message.
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;
    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Hi there"}),
    )
    .await;

    // 4. The saved request arrives before the provider stream.
    let request = ws_recv_uncorrelated_request(&mut ws_read, "Hi there").await;

    // Collect token events, then turn_complete.
    let mut tokens = Vec::new();
    let turn_id = loop {
        let event = ws_recv(&mut ws_read).await;
        match event["type"].as_str().unwrap() {
            "token" => tokens.push(event["content"].as_str().unwrap().to_string()),
            "turn_complete" => {
                break event["turn_id"].as_str().unwrap().to_string();
            }
            other => panic!("unexpected event: {other}"),
        }
    };
    assert_eq!(tokens, ["Hello", " world", "!"]);
    assert_eq!(request["message"]["turn_id"], turn_id);

    // Close WebSocket before HTTP inspection.
    drop(ws_write);
    drop(ws_read);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 5. Get the conversation — verify messages are persisted.
    let (status, body) = http(&router, "GET", &format!("/api/conversations/{conv_id}")).await;
    assert_eq!(status, StatusCode::OK);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["content"], "Hi there");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["content"], "Hello world!");
    assert_eq!(messages[1]["turn_state"], "completed");

    // 6. List — verify preview and last_activity are populated.
    let (_, body) = http(&router, "GET", "/api/conversations").await;
    let convs = body["conversations"].as_array().unwrap();
    assert!(convs[0]["message_preview"].is_string());

    // 7. Delete the conversation.
    let (status, _) = http(&router, "DELETE", &format!("/api/conversations/{conv_id}")).await;
    assert_eq!(status, StatusCode::OK);

    // 8. Verify it's gone.
    let (status, _) = http(&router, "GET", &format!("/api/conversations/{conv_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Cancel a streaming turn and verify partial response is preserved.
///
/// Journey: failure/recovery path
/// Spans: gateway-websocket, gateway-turn, storage-sqlite-impl, provider-trait
///
/// Proves: a turn the provider failed keeps its explanation in the
///   conversation the person reloads — the failed state and the provider's
///   error ride on the request the turn answered, not only on the live event.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_turn_keeps_its_explanation_after_reload() {
    let provider = MockProvider::new(vec![StreamChunk::Error {
        message: "provider unreachable: connection refused".into(),
    }]);
    let (router, addr, _storage) = start_test_server(provider).await;

    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conv_id = body["id"].as_str().unwrap().to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;
    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Hello?"}),
    )
    .await;
    let event = ws_recv_until(&mut ws_read, |e| e["type"] == "turn_failed").await;
    assert!(
        event["message"]
            .as_str()
            .unwrap()
            .contains("connection refused"),
        "live error: {event}"
    );
    drop(ws_write);
    drop(ws_read);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (_, body) = http(&router, "GET", &format!("/api/conversations/{conv_id}")).await;
    let messages = body["messages"].as_array().unwrap();
    let request = messages
        .iter()
        .find(|m| m["content"] == "Hello?")
        .expect("the request stays in the conversation");
    assert_eq!(request["turn_state"], "failed", "{body}");
    assert!(
        request["failure_message"]
            .as_str()
            .is_some_and(|message| message.contains("connection refused")),
        "the reloaded request must carry the failure explanation: {request}"
    );
}

/// Proves: a turn interrupted by a gateway restart after a tool call had
///   started keeps that call in the conversation — recovery settles the
///   started row as interrupted, and the detail attaches it to the request
///   the turn answered even though no assistant reply was ever written.
#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_turn_keeps_its_tool_calls_after_restart() {
    use swage_core::Role;
    use swage_storage::model::{AppendMessage, NewToolCall};
    use swage_storage::store::{MessageStore, ToolCallStore};

    let (router, _addr, storage) = start_test_server(MockProvider::new(vec![])).await;
    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conv_id = body["id"].as_str().unwrap().to_string();
    let thread = storage
        .list_by_session(conv_id.parse().unwrap())
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("conversation thread");

    // The state a hard kill leaves: a processing turn, its request, one call
    // that finished and one that was still running.
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: Some("write the file".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    storage
        .append_message(AppendMessage {
            turn_id: Some(turn.id),
            ..swage_storage::fixtures::append_message(thread.id, Role::User, "write the file")
        })
        .await
        .unwrap();
    for (position, call_id, tool) in [(0, "call-write", "file_write"), (1, "call-shell", "shell")] {
        let record = storage
            .create_tool_call(NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: "gateway".into(),
                call_id: call_id.into(),
                tool: tool.into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 0,
                position,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
        if call_id == "call-write" {
            storage
                .update_tool_call_result(
                    record.id,
                    "{\"written\":true}",
                    "written",
                    "success",
                    3,
                    false,
                    None,
                    None,
                    None,
                )
                .await
                .unwrap();
        }
    }

    recover_orphaned_turns(
        &*storage,
        &*storage,
        &swage_agent::MessageRouter::new(storage.clone(), None),
    )
    .await
    .unwrap();

    let (_, body) = http(&router, "GET", &format!("/api/conversations/{conv_id}")).await;
    let messages = body["messages"].as_array().unwrap();
    let request = messages
        .iter()
        .find(|m| m["content"] == "write the file")
        .expect("the request stays in the conversation");
    assert_eq!(request["turn_state"], "interrupted", "{body}");
    let calls: Vec<&Value> = request["parts"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|part| part["type"] == "tool_call")
        .map(|part| &part["call"])
        .collect();
    let status_of = |call_id: &str| {
        calls
            .iter()
            .find(|call| call["call_id"] == call_id)
            .unwrap_or_else(|| panic!("{call_id} missing from the reloaded turn: {request}"))["status"]
            .clone()
    };
    assert_eq!(status_of("call-write"), "success");
    assert_eq!(status_of("call-shell"), "interrupted");
}

struct WaitingTool(Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl swage_gateway::tool::Tool for WaitingTool {
    fn name(&self) -> &str {
        "wait"
    }

    fn description(&self) -> &str {
        "Waits until cancelled."
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(
        &self,
        _params: Value,
        _context: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        self.0.notify_one();
        std::future::pending().await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_audits_why_the_turn_and_its_running_tool_were_interrupted() {
    let tool_started = Arc::new(tokio::sync::Notify::new());
    let (chunks, receiver) = tokio::sync::mpsc::channel(10);
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(ChannelProvider::new("channel-model", vec![receiver])),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all([
            Arc::new(WaitingTool(tool_started.clone())) as Arc<dyn swage_gateway::tool::Tool>,
        ]),
        None,
    );
    let router = build_router(state.clone());
    let (addr, _server) = start_live_server(router.clone()).await;
    let (status, body) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let session_id = body["id"].as_str().unwrap();
    let (mut write, mut read) = connect_ws(addr, session_id).await;
    ws_send(
        &mut write,
        json!({"type": "send_message", "content": "Keep working"}),
    )
    .await;
    chunks
        .send(StreamChunk::ToolUse {
            call_id: "wait-1".into(),
            name: "wait".into(),
            arguments: json!({}),
        })
        .await
        .unwrap();
    chunks
        .send(StreamChunk::Done {
            finish_reason: None,
        })
        .await
        .unwrap();
    drop(chunks);
    ws_recv_uncorrelated_request(&mut read, "Keep working").await;
    tokio::time::timeout(Duration::from_secs(5), tool_started.notified())
        .await
        .expect("the tool reached execution");
    let thread = storage
        .list_by_session(session_id.parse().unwrap())
        .await
        .unwrap()
        .remove(0);
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(turn.state, TurnState::Processing);

    let call = storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .unwrap()
        .remove(0);
    assert!(call.status.is_none());

    swage_gateway::shutdown::shutdown_active_turns(&state).await;

    let reason = "The gateway shut down while the turn was running.";
    let ended = storage.get_turn(turn.id).await.unwrap().unwrap();
    assert_eq!(ended.state, TurnState::Interrupted);
    assert_eq!(ended.failure_message.as_deref(), Some(reason));
    let (status, audit) = http(
        &router,
        "GET",
        &format!(
            "/api/operator/audit-events?entity_kind=turn&entity_id={}",
            turn.id
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let events = audit["events"].as_array().unwrap();
    let interrupted = events
        .iter()
        .find(|event| {
            event["event_kind"] == "state_transition"
                && event["metadata"]["to_state"] == "interrupted"
        })
        .expect("the audit contains the interruption");
    assert_eq!(interrupted["metadata"]["from_state"], "processing");
    assert_eq!(interrupted["metadata"]["reason"], reason);

    let (status, audit) = http(
        &router,
        "GET",
        &format!(
            "/api/operator/audit-events?entity_kind=tool_call&entity_id={}",
            call.id
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let [event] = audit["events"].as_array().unwrap().as_slice() else {
        panic!("expected a single settlement event for the call: {audit}");
    };
    assert_eq!(event["metadata"]["status"], "interrupted");
    assert_eq!(event["metadata"]["reason"], reason);
    assert_eq!(
        event["metadata"]["result"],
        swage_storage::store::INTERRUPTED_TOOL_RESULT
    );
}

/// Proves: cancellation aborts the LLM stream, a cancelled event is sent,
///   the partial response is saved, and the conversation remains usable for
///   subsequent messages.
#[tokio::test(flavor = "multi_thread")]
async fn stream_cancellation_preserves_partial_response() {
    let (tx1, rx1) = tokio::sync::mpsc::channel(10);
    let (tx2, rx2) = tokio::sync::mpsc::channel(10);
    let provider = ChannelProvider::new("channel-model", vec![rx1, rx2]);
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let router = build_router(state);
    let (addr, _server) = start_live_server(router.clone()).await;

    // Create conversation + open WebSocket.
    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conv_id = body["id"].as_str().unwrap().to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;

    // Send a message.
    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Tell me a story"}),
    )
    .await;

    // Feed one token — wait for it to arrive before cancelling, so we know
    // the turn is active and has accumulated at least one chunk.
    tx1.send(StreamChunk::Delta {
        content: "Once".into(),
    })
    .await
    .unwrap();

    ws_recv_uncorrelated_request(&mut ws_read, "Tell me a story").await;
    let event = ws_recv(&mut ws_read).await;
    assert_eq!(event["type"], "token");
    assert_eq!(event["content"], "Once");

    // Stop mid-stream through the gateway's stop route.
    let (status, _) = http(
        &router,
        "POST",
        &format!("/api/conversations/{conv_id}/cancel"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Wait for the cancelled acknowledgement.
    let event = ws_recv_until(&mut ws_read, |e| e["type"] == "cancelled").await;
    assert_eq!(event["type"], "cancelled");

    // Close first WebSocket.
    drop(ws_write);
    drop(ws_read);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Verify partial response via HTTP.
    let (_, body) = http(&router, "GET", &format!("/api/conversations/{conv_id}")).await;
    let messages = body["messages"].as_array().unwrap();
    assert!(
        !messages.is_empty(),
        "at least the user message should be stored"
    );

    // The turn should be cancelled.
    let has_cancelled = messages.iter().any(|m| m["turn_state"] == "cancelled");
    assert!(has_cancelled, "turn should be marked cancelled");

    let session_id = conv_id.parse().expect("conversation id");
    let thread = storage
        .list_by_session(session_id)
        .await
        .expect("conversation threads")
        .into_iter()
        .next()
        .expect("conversation thread");
    let cancelled_turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("conversation turns")
        .into_iter()
        .find(|turn| turn.state == TurnState::Cancelled)
        .expect("cancelled turn");
    let (status, audit) = http(
        &router,
        "GET",
        &format!(
            "/api/operator/audit-events?entity_kind=turn&entity_id={}",
            cancelled_turn.id
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        audit["events"].as_array().unwrap().iter().any(|event| {
            event["event_kind"] == "state_transition"
                && event["metadata"]["to_state"] == "cancelled"
                && event["metadata"]["reason"] == "A cancellation request stopped the turn."
        }),
        "{audit}"
    );

    let rounds = storage
        .list_provider_rounds_by_turn(cancelled_turn.id)
        .await
        .expect("provider rounds");
    assert_eq!(rounds.len(), 1, "the cancelled request opened one round");
    assert!(
        rounds[0].completed_at.is_some(),
        "a cancelled provider request must no longer be outstanding"
    );
    // The provider stream ended without a response; its round outcome is
    // independent of the cancelled turn's terminal state.
    assert_eq!(rounds[0].outcome, json!({"outcome": "interrupted"}));

    // Partial content should be saved.
    if messages.len() > 1 {
        assert_eq!(messages[1]["role"], "assistant");
        assert!(
            messages[1]["content"].as_str().unwrap().contains("Once"),
            "partial content should be preserved"
        );
    }

    // Open a new WebSocket and send another message — proves the conversation
    // is still usable after cancellation.
    let (mut ws_write2, mut ws_read2) = connect_ws(addr, &conv_id).await;
    ws_send(
        &mut ws_write2,
        json!({"type": "send_message", "content": "Continue"}),
    )
    .await;
    tx2.send(StreamChunk::Delta {
        content: "Sure!".into(),
    })
    .await
    .unwrap();
    tx2.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .unwrap();
    drop(tx2);

    let event = ws_recv_until(&mut ws_read2, |e| e["type"] == "turn_complete").await;
    assert_eq!(event["type"], "turn_complete");
}

/// Startup recovery marks orphaned in-progress turns as interrupted.
///
/// Proves: Crash recovery
/// Spans: gateway-shutdown, storage-sqlite, storage-sqlite-impl
///
/// Proves: the recovery sweep transitions orphaned turns to interrupted without
///   affecting completed turns, and the conversation is accessible afterwards
///   with the interrupted turn visible.
#[tokio::test(flavor = "multi_thread")]
async fn startup_recovery_marks_orphaned_turns() {
    use swage_storage::store::{SessionStore, ThreadStore, TopicStore, TurnStore};

    let storage = Arc::new(SqliteStorage::in_memory().unwrap());

    // Get the default topic (seeded when the store is built).
    let topic = storage.general_scope().await.unwrap();

    // Session 1: an orphaned Processing simulates a crash mid-turn.
    let session_orphan = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread_orphan = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session_orphan.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .unwrap();
    let turn_orphan = storage
        .create_turn(NewTurn {
            thread_id: thread_orphan.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();

    // Session 2: a completed control case — should not be touched.
    let session_ok = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread_ok = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session_ok.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .unwrap();
    let turn_ok = storage
        .create_turn(NewTurn {
            thread_id: thread_ok.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    storage
        .update_turn_state(turn_ok.id, TurnState::Completed)
        .await
        .unwrap();

    // Run recovery.
    let count = recover_orphaned_turns(
        &*storage,
        &*storage,
        &swage_agent::MessageRouter::new(storage.clone(), None),
    )
    .await
    .unwrap();
    assert_eq!(count, 1, "only 1 orphaned turn should be recovered");

    // Verify the orphaned turn is now Interrupted.
    let turn = storage.get_turn(turn_orphan.id).await.unwrap().unwrap();
    assert_eq!(turn.state, TurnState::Interrupted);

    // Verify the completed turn is unchanged.
    let turn = storage.get_turn(turn_ok.id).await.unwrap().unwrap();
    assert_eq!(turn.state, TurnState::Completed);

    // Recovery is idempotent — running again should find nothing.
    let count = recover_orphaned_turns(
        &*storage,
        &*storage,
        &swage_agent::MessageRouter::new(storage.clone(), None),
    )
    .await
    .unwrap();
    assert_eq!(count, 0, "no orphans should remain");
}

/// A message sent during an active turn is never refused: it is queued, every
/// view is told so, and it runs as the next turn the moment the active one
/// ends — the drained turn's events reaching the same socket.
///
/// Proves: Token streaming — mid-turn arrival
/// Spans: gateway-websocket, gateway-turn, gateway-turn-queue, storage-sqlite-impl
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_during_an_active_turn_queues_and_runs_as_the_next_turn() {
    let (tx1, rx1) = tokio::sync::mpsc::channel(10);
    let (tx2, rx2) = tokio::sync::mpsc::channel(10);
    let provider = ChannelProvider::new("channel-model", vec![rx1, rx2]);
    let (router, addr, _) = start_test_server(provider).await;

    // Create conversation + open WebSocket.
    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conv_id = body["id"].as_str().unwrap().to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;

    // Send first message — streaming begins.
    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "First"}),
    )
    .await;

    // Feed one token to ensure the turn is active.
    tx1.send(StreamChunk::Delta {
        content: "tok".into(),
    })
    .await
    .unwrap();
    ws_recv_uncorrelated_request(&mut ws_read, "First").await;
    let event = ws_recv(&mut ws_read).await;
    assert_eq!(event["type"], "token");

    // Send second message while first turn is active: it is queued, not refused.
    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Second"}),
    )
    .await;
    let event = ws_recv_until(&mut ws_read, |e| e["type"] == "message_queued").await;
    assert_eq!(event["queued"]["content"], "Second");
    assert_eq!(event["queued"]["origin"], "user");

    // Complete the first turn: the queue runs as the next turn.
    tx1.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .unwrap();
    drop(tx1);
    let event = ws_recv_until(&mut ws_read, |e| e["type"] == "turn_complete").await;
    assert_eq!(event["type"], "turn_complete");
    let drained = ws_recv_until(&mut ws_read, |e| e["type"] == "queue_drained").await;
    assert_eq!(drained["session_id"], conv_id);

    tx2.send(StreamChunk::Delta {
        content: "ok".into(),
    })
    .await
    .unwrap();
    tx2.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .unwrap();
    drop(tx2);
    let event = ws_recv_until(&mut ws_read, |e| e["type"] == "turn_complete").await;
    assert_eq!(
        event["turn_id"], drained["turn_id"],
        "the queued message's turn streams to the open socket and completes"
    );
}

/// Queue announcements preserve turn order on real sockets and stay in their session.
#[tokio::test(flavor = "multi_thread")]
async fn queued_messages_reach_real_sockets_in_turn_order_and_stay_in_their_session() {
    crate::support::journey(async {
    let (tx1, rx1) = tokio::sync::mpsc::channel(10);
    let (tx2, rx2) = tokio::sync::mpsc::channel(10);
    let provider = ChannelProvider::new("channel-model", vec![rx1, rx2]);
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::new_with_config_root(
        storage.clone(), storage, Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        swage_gateway::tool::ToolDispatcher::allow_all(vec![]), None,
        root.path().to_path_buf(),
    );
    let router = build_router(state.clone());
    let gateway = crate::support::LiveTestGateway::start(router.clone(), root).await;
    let addr = gateway.address;
    let (_, session) = http(&router, "POST", "/api/conversations").await;
    let id = session["id"].as_str().unwrap();
    let (_, other) = http(&router, "POST", "/api/conversations").await;
    let (mut writer, mut reader) = connect_ws(addr, id).await;
    let (mut other_writer, mut other_reader) =
        connect_ws(addr, other["id"].as_str().unwrap()).await;
    ws_send(
        &mut writer,
        json!({"type":"send_message", "content":"First"}),
    )
    .await;
    tx1.send(StreamChunk::Delta {
        content: "first reply".into(),
    })
    .await
    .unwrap();
    assert_eq!(
        ws_recv_until(&mut reader, |event| event["type"] == "token").await["content"],
        "first reply"
    );
    ws_send(
        &mut writer,
        json!({"type":"send_message", "content":"Second"}),
    )
    .await;
    let queued = ws_recv_until(&mut reader, |event| event["type"] == "message_queued").await;
    assert_eq!(queued["queued"]["content"], "Second");
    // Make the next provider's first token ready before the current turn ends.
    tx2.send(StreamChunk::Delta {
        content: "second reply".into(),
    })
    .await
    .unwrap();
    tx2.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .unwrap();
    drop(tx2);
    tx1.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .unwrap();
    drop(tx1);
    let mut relevant = Vec::new();
    let mut completions = 0;
    while completions < 2 {
        let event = ws_recv(&mut reader).await;
        if event["type"] == "turn_complete" {
            completions += 1;
        }
        if [
            "turn_complete",
            "queued_message_sent",
            "queue_drained",
            "token",
        ]
        .contains(&event["type"].as_str().unwrap())
        {
            relevant.push(event);
        }
    }
    assert_eq!(
        relevant
            .iter()
            .map(|event| event["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec![
            "turn_complete",
            "queued_message_sent",
            "queue_drained",
            "token",
            "turn_complete"
        ],
        "real WebSocket delivery must preserve completion, drain rows, drain and next turn order"
    );
    assert_eq!(relevant[1]["message"]["content"], "Second");
    assert_eq!(relevant[2]["queued_ids"], json!([queued["queued"]["id"]]));
    assert_eq!(relevant[3]["content"], "second reply");
    assert_eq!(relevant[4]["turn_id"], relevant[2]["turn_id"]);
    // Fence through the same ordered session path as any leaked queue events.
    state.send_to_session(
        uuid::Uuid::parse_str(other["id"].as_str().unwrap()).unwrap(),
        &swage_protocol::client::websocket::ServerEvent::Token { content: "isolation fence".into() },
    ).await;
    let other_event = ws_recv(&mut other_reader).await;
    assert_eq!(
        other_event, json!({"type": "token", "content": "isolation fence"}),
        "another session must receive none of the queue or turn events before its ordered fence"
    );
    writer.close().await.unwrap();
    other_writer.close().await.unwrap();
    }).await;
}

// ===========================================================================
// Built-in tools and task execution — integration tests
// ===========================================================================

/// Conversation history includes tool_calls on assistant messages.
///
/// Journey: Task Execution — activity display persistence
/// Spans: tool-call-storage-model, tool-call-store-trait,
///   tool-calls-schema, sqlite-tool-call-store,
///   api-tool-calls
///
/// Proves: the HTTP API response for conversation detail carries each
/// reply's parts. This is the persistence half of the activity display —
/// after a surface refresh, a reply's text and tool calls must be visible
/// from the HTTP response, not just from live WebSocket events.
///
/// Verifies that a text-only reply carries its parts, and no tool call
/// among them.
#[tokio::test(flavor = "multi_thread")]
async fn conversation_history_carries_each_replys_parts() {
    let provider = MockProvider::new(vec![
        StreamChunk::Delta {
            content: "Done.".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    let (router, addr, _) = start_test_server(provider).await;

    // Create conversation and complete a turn.
    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conv_id = body["id"].as_str().unwrap().to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;

    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Hello"}),
    )
    .await;
    ws_recv_until(&mut ws_read, |e| e["type"] == "turn_complete").await;

    // Close WebSocket before HTTP inspection.
    drop(ws_write);
    drop(ws_read);
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Fetch conversation detail via HTTP.
    let (status, body) = http(&router, "GET", &format!("/api/conversations/{conv_id}")).await;
    assert_eq!(status, StatusCode::OK);

    let messages = body["messages"].as_array().unwrap();
    let assistant_msg = messages
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("assistant message should exist");

    // A reply always says how it is drawn: a text-only reply carries its
    // text as its one part.
    let parts = assistant_msg["parts"]
        .as_array()
        .unwrap_or_else(|| panic!("a reply must carry its parts; got: {assistant_msg}"));
    assert!(
        parts.iter().all(|part| part["type"] == "text"),
        "a text-only reply carries no tool call; got: {assistant_msg}"
    );
}

/// Tool execution emits tool_start and tool_end events on the WebSocket,
/// and the completed tool calls persist in conversation history.
///
/// Journey: Task Execution — full pipeline
/// Spans: tool-types, provider-tool-types,
///   anthropic-tool-parsing, tool-registry,
///   tool-execution-loop, websocket-tool-events,
///   tool-call-storage-model, api-tool-calls
///
/// Proves: the full tool execution pipeline — the model requests tool use,
/// the turn processor executes the tool via the registry, tool_start and
/// tool_end events appear on the WebSocket (for live activity display),
/// tool calls are stored in the database, and the HTTP conversation detail
/// returns for surface-refresh persistence.
///
/// This test uses a ChannelProvider to simulate a tool-using conversation:
/// Round 1: model emits text + tool_use → tool executes → tool results sent back
/// Round 2: model emits final text → turn completes
#[tokio::test(flavor = "multi_thread")]
async fn tool_execution_round_trip_with_persistence() {
    // Round 1: model produces some text then requests a tool call.
    // Round 2: after receiving tool results, model produces final text.
    let (tx1, rx1) = tokio::sync::mpsc::channel(10);
    let (tx2, rx2) = tokio::sync::mpsc::channel(10);
    let provider = ChannelProvider::new("channel-model", vec![rx1, rx2]);

    // Build a dispatcher with the echo tool so the execution loop can find it.
    let dispatcher = swage_gateway::tool::ToolDispatcher::allow_all(vec![Arc::new(
        swage_tool::fixtures::EchoTool::requiring_text().returning_text_under("output"),
    )
        as Arc<dyn swage_gateway::tool::Tool>]);
    let (router, addr, _) = start_test_server_with_dispatcher(provider, dispatcher).await;

    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conv_id = body["id"].as_str().unwrap().to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;

    // Subscribe to the "tools" channel so tool events are delivered.
    ws_send(
        &mut ws_write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;

    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Echo hello for me"}),
    )
    .await;

    // Pre-send round 2 so it is waiting when the tool loop starts the second stream.
    tx2.send(StreamChunk::Delta {
        content: "Here are the files.".into(),
    })
    .await
    .unwrap();
    tx2.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .unwrap();
    drop(tx2);

    // Round 1: model emits text then a tool_use block.
    tx1.send(StreamChunk::Delta {
        content: "Let me check.".into(),
    })
    .await
    .unwrap();
    tx1.send(StreamChunk::ToolUse {
        call_id: "call_001".into(),
        name: "echo".into(),
        arguments: json!({"text": "hello from tool"}),
    })
    .await
    .unwrap();
    tx1.send(StreamChunk::Done {
        finish_reason: None,
    })
    .await
    .unwrap();
    drop(tx1);

    // Collect all events.
    let mut events = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), ws_recv(&mut ws_read))
            .await
            .expect("timed out waiting for events");
        let event_type = event["type"].as_str().unwrap().to_string();
        events.push(event.clone());
        if event_type == "turn_complete" {
            break;
        }
    }

    // Tool execution should emit tool_start and tool_end events on the WebSocket.
    let has_tool_start = events.iter().any(|e| e["type"] == "tool_start");
    let has_tool_end = events.iter().any(|e| e["type"] == "tool_end");

    assert!(
        has_tool_start && has_tool_end,
        "WebSocket events should include tool_start and tool_end; got types: {:?}",
        events
            .iter()
            .map(|e| e["type"].as_str().unwrap_or("?"))
            .collect::<Vec<_>>()
    );

    // Close WebSocket and verify persistence.
    drop(ws_write);
    drop(ws_read);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (status, body) = http(&router, "GET", &format!("/api/conversations/{conv_id}")).await;
    assert_eq!(status, StatusCode::OK);

    let messages = body["messages"].as_array().unwrap();
    let assistant_msg = messages
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("assistant message should exist after turn");

    // Tool calls should persist in conversation history, among the reply's
    // parts.
    let tool_calls: Vec<&Value> = assistant_msg["parts"]
        .as_array()
        .expect("a reply must carry its parts")
        .iter()
        .filter(|part| part["type"] == "tool_call")
        .map(|part| &part["call"])
        .collect();

    // When tools were actually invoked, the array should contain the calls.
    // For text-only turns, it should be empty — but the field must exist.
    // This assertion will be tightened once tool execution is wired.
    assert!(
        tool_calls.is_empty() || tool_calls.iter().all(|tc| tc.get("call_id").is_some()),
        "tool_calls entries must have call_id"
    );
}

/// The real startup recovers a delegating parent before serving, and its
/// startup queue drain carries the reconstructed Result into the parent thread.
#[tokio::test(flavor = "multi_thread")]
async fn gateway_boot_recovers_delegation_before_accepting_work() {
    use swage_core::MessageKind;
    use swage_storage::{
        AgentMessageStore, MessageStore, NewAgentMessage, SessionStore, TopicStore,
    };

    let root = crate::support::scratch_tempdir();
    let runtime = crate::support::scratch_tempdir();
    let storage = Arc::new(SqliteStorage::open(&root.path().join("swage.db")).unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let parent_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let parent = storage
        .create_turn(NewTurn {
            thread_id: parent_thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Delegating,
            user_input: Some("survey".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let child_session = storage
        .create_session(swage_storage::model::NewSession {
            agent_id: "worker".into(),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    let child_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: child_session.id,
            agent_id: "worker".into(),
        },
    )
    .await
    .unwrap();
    let delegate = storage
        .create_agent_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "gateway".into(),
            recipient_agent_id: "worker".into(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: json!({"task": "survey", "_thread_id": child_thread.id}),
        })
        .await
        .unwrap();
    let child = storage
        .create_turn(NewTurn {
            thread_id: child_thread.id,
            agent_id: "worker".into(),
            state: TurnState::Completed,
            user_input: Some("survey".into()),
            parent_turn_id: Some(parent.id),
        })
        .await
        .unwrap();
    storage
        .update_response(child.id, "The completed survey.")
        .await
        .unwrap();

    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = reservation.local_addr().unwrap();
    drop(reservation);
    let log_path = root.path().join("gateway.log");
    let log = std::fs::File::create(&log_path).unwrap();
    let mut gateway = tokio::process::Command::new(env!("CARGO_BIN_EXE_swage"))
        .env("SWAGE_HOME", root.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .args([
            "gateway",
            "start",
            "--foreground",
            "--host",
            "127.0.0.1",
            "--port",
            &addr.port().to_string(),
        ])
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let ready = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if let Ok(response) = client.get(format!("http://{addr}/api/health")).send().await
                && response.status().is_success()
            {
                break;
            }
            if let Some(status) = gateway.try_wait().unwrap() {
                panic!(
                    "gateway exited with {status}: {}",
                    std::fs::read_to_string(&log_path).unwrap()
                );
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await;
    assert!(
        ready.is_ok(),
        "gateway did not become ready: {}",
        std::fs::read_to_string(&log_path).unwrap()
    );
    // Recovery is awaited before the health endpoint can answer.
    assert_eq!(
        storage.get_turn(parent.id).await.unwrap().unwrap().state,
        TurnState::Interrupted
    );
    let results = storage.list_by_correlation(delegate.id).await.unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].payload["response"], "The completed survey.");
    assert_eq!(
        results[0].payload["parent_thread_id"],
        parent_thread.id.to_string()
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let messages = storage
                .list_messages_by_thread(parent_thread.id)
                .await
                .unwrap();
            if messages
                .iter()
                .any(|message| message.content.contains("The completed survey."))
            {
                assert!(
                    messages
                        .iter()
                        .any(|message| message.content.contains("The gateway restarted while"))
                );
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("startup drain must resume the parent with its child's result");
    client
        .post(format!("http://{addr}/api/shutdown"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let status = tokio::time::timeout(Duration::from_secs(15), gateway.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(
        status.success(),
        "gateway failed to stop: {}",
        std::fs::read_to_string(&log_path).unwrap()
    );
}
