use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use swage_core::{
    CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_provider::LlmProvider;
use swage_storage::store::{ContextSnapshotStore, ThreadStore, ToolCallStore, TurnStore};
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::test_support::{MultiRoundMockProvider, make_state_with_tool_provider_and_storage};
use crate::turn::{TurnInput, cancel_turn, process_turn};
use crate::websocket::ServerEvent;

#[tokio::test]
async fn replayed_native_arguments_are_redacted_in_recorded_provider_requests() {
    let secret = "registered-replayed-argument-secret";
    let provider = InspectorProtocolProvider {
        adapter: Box::new(swage_provider::openai::OpenAiProvider::from_config(
            swage_provider::ProviderConfig::keyless("replay-test", "http://unused.invalid/v1"),
        )),
        stream: MultiRoundMockProvider::new(vec![
            vec![
                StreamChunk::ToolUse {
                    call_id: "secret-argument".into(),
                    name: "echo".into(),
                    arguments: serde_json::json!({"text": secret}),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "done".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "next turn".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ],
        ]),
    };
    let (state, session_id, storage) =
        make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Replay capture secret".into(),
            material_kind: "plugin_secret".into(),
            owner_kind: "service".into(),
            backend_kind: "managed".into(),
            scope_kind: "plugin".into(),
            scope_id: Some("replay-test".into()),
            metadata: None,
            value: Some(secret.into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();

    for input in ["Echo once", "Continue from history"] {
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            input.to_owned(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
    }
    let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns.len(), 2);
    let stored_calls = storage.list_tool_calls_by_turn(turns[0].id).await.unwrap();
    assert_eq!(stored_calls.len(), 1);
    assert!(
        stored_calls[0].arguments.contains(secret),
        "the replay input must actually contain the registered secret"
    );
    let snapshot = storage.get_snapshot(turns[1].id).await.unwrap().unwrap();
    let report: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    let requests = report["provider_visible"]["requests"].as_array().unwrap();
    assert!(
        !requests.is_empty(),
        "the next turn must record its provider request"
    );
    let request = &requests[0]["request"];
    assert!(
        !request.to_string().contains(secret),
        "registered secret values must be absent from the recorded provider request"
    );
    let call = request["body"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["tool_calls"].as_array())
        .flatten()
        .find(|call| call["id"] == "secret-argument")
        .expect("the earlier call must reach the next turn's recorded request");
    let arguments: serde_json::Value =
        serde_json::from_str(call["function"]["arguments"].as_str().unwrap()).unwrap();
    assert_eq!(arguments, serde_json::json!({"text": "[REDACTED_SECRET]"}));
}

#[tokio::test]
async fn inspector_snapshot_records_each_real_provider_attempt_and_redacts_its_error() {
    let secret = "inspector-private-error-value";
    let inner = MultiRoundMockProvider::new(vec![
        vec![StreamChunk::Error {
            message: format!("temporary failure {secret}"),
        }],
        vec![StreamChunk::Error {
            message: "second temporary failure".into(),
        }],
        vec![
            StreamChunk::Delta {
                content: "recovered".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let provider = swage_provider::retry::RetryProvider::new(
        inner,
        swage_provider::retry::RetryConfig {
            max_retries: 2,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    );
    let (state, session_id, storage) =
        make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Inspector test secret".into(),
            material_kind: "plugin_secret".into(),
            owner_kind: "service".into(),
            backend_kind: "managed".into(),
            scope_kind: "plugin".into(),
            scope_id: Some("inspector-test".into()),
            metadata: None,
            value: Some(secret.into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from(format!("Read this {secret}")),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let turn_id = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|e| match e {
            ServerEvent::ContextAssembled { turn_id, .. } => Some(turn_id),
            _ => None,
        })
        .unwrap();
    let snapshot = storage.get_snapshot(turn_id).await.unwrap().unwrap();
    let report: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    let attempts = report["provider_attempts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        attempts.len(),
        3,
        "the stored turn must account for all actual provider calls"
    );
    for (index, attempt) in attempts.iter().enumerate() {
        assert_eq!(attempt["attempt"], index + 1);
        assert!(
            attempt["started_at_ms"].as_u64().unwrap() <= attempt["ended_at_ms"].as_u64().unwrap()
        );
        assert_eq!(
            attempt["outcome"],
            if index < 2 { "failed" } else { "succeeded" }
        );
    }
    assert_eq!(attempts[0]["error"], "temporary failure [REDACTED_SECRET]");
    assert_eq!(attempts[1]["error"], "second temporary failure");
    assert!(attempts[2]["error"].is_null());
    let history = report["elements"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "history")
        .unwrap();
    assert!(
        history["full_text"]
            .as_str()
            .unwrap_or_default()
            .contains("[REDACTED_SECRET]")
    );
    assert!(
        !snapshot.contains(secret),
        "element text and attempt errors share request redaction"
    );
}

#[tokio::test]
async fn inspector_snapshot_keeps_attempts_across_provider_failover() {
    let config = swage_provider::retry::RetryConfig {
        max_retries: 1,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
    };
    let primary = swage_provider::retry::RetryProvider::new(
        MultiRoundMockProvider::new(vec![
            vec![StreamChunk::Error {
                message: "primary unavailable".into(),
            }],
            vec![StreamChunk::Error {
                message: "primary still unavailable".into(),
            }],
        ]),
        config.clone(),
    );
    let secondary = swage_provider::retry::RetryProvider::new(
        MultiRoundMockProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "secondary answer".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]]),
        config,
    );
    let failover = swage_provider::failover::FailoverProvider::with_defaults(vec![
        Arc::new(primary),
        Arc::new(secondary),
    ]);
    let (state, session_id, storage) =
        make_state_with_tool_provider_and_storage(Arc::new(failover)).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("answer through failover"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let turn_id = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|e| match e {
            ServerEvent::ContextAssembled { turn_id, .. } => Some(turn_id),
            _ => None,
        })
        .unwrap();
    let snapshot = storage.get_snapshot(turn_id).await.unwrap().unwrap();
    let report: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    let attempts = report["provider_attempts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        attempts.len(),
        3,
        "changing providers must not overwrite the first provider's attempts"
    );
    assert_eq!(attempts[0]["outcome"], "failed");
    assert_eq!(attempts[1]["outcome"], "failed");
    assert_eq!(attempts[2]["outcome"], "succeeded");
    assert_eq!(attempts[0]["attempt"], attempts[2]["attempt"]);
    assert_ne!(attempts[0]["id"], attempts[2]["id"]);
    assert_eq!(attempts[0]["route_id"], attempts[1]["route_id"]);
    assert_eq!(attempts[0]["route_id"], "0");
    assert_eq!(attempts[2]["route_id"], "1");
}

#[tokio::test]
async fn interrupted_attempt_keeps_partial_serving_evidence() {
    use axum::{Router, body::Body, http::HeaderMap, routing::post};
    use futures::StreamExt;

    // The provider sends text after the unfinished reasoning and tool items,
    // then leaves the response open. The token lets the test stop after the
    // gateway has consumed those frames, without waiting on a timer.
    let app = Router::new().route(
        "/v1/responses",
        post(|| async {
            const SSE: &str = concat!(
                "data: {\"type\":\"response.reasoning_summary_text.delta\",\"output_index\":0,\"delta\":\"thinking\"}\n\n",
                "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":1,\"delta\":\"ab\"}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":2,\"delta\":\"partial\"}\n\n",
            );
            let body = futures::stream::iter([Ok::<_, std::io::Error>(SSE)])
                .chain(futures::stream::pending());
            let mut headers = HeaderMap::new();
            headers.insert("content-type", "text/event-stream".parse().unwrap());
            headers.insert("x-request-id", "req-stopped".parse().unwrap());
            (headers, Body::from_stream(body))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let adapter = swage_provider::responses::ResponsesProvider::from_config(
        swage_provider::ProviderConfig::keyless("gpt-4.1-mini", &endpoint),
    );
    let provider = swage_provider::retry::RetryProvider::new(
        adapter,
        swage_provider::retry::RetryConfig {
            max_retries: 1,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    );
    let (state, session_id, storage) =
        make_state_with_tool_provider_and_storage(Arc::new(provider)).await;
    let state = Arc::new(state);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let running_state = Arc::clone(&state);
    let running = tokio::spawn(async move {
        process_turn(
            &running_state,
            session_id,
            None,
            TurnInput::from("begin"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    let mut turn_id = None;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.unwrap() {
                ServerEvent::ContextAssembled { turn_id: id, .. } => turn_id = Some(id),
                ServerEvent::Token { content, .. } if content == "partial" => break,
                _ => {}
            }
        }
    })
    .await
    .expect("the partial reply should stream");
    cancel_turn(&state, session_id).await.unwrap();
    running.await.unwrap().unwrap();
    server.abort();
    let snapshot = storage
        .get_snapshot(turn_id.unwrap())
        .await
        .unwrap()
        .unwrap();
    let report: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    let responses = report["provider_visible"]["responses"].as_array().unwrap();
    assert_eq!(responses.len(), 1, "the account is stored once");
    let witness = &responses[0]["witness"];
    assert_eq!(responses[0]["round"], 1);
    assert_eq!(witness["request_id"], "req-stopped");
    assert_eq!(
        witness["content_blocks"],
        serde_json::json!([
            {"block_type": "function_call", "count": 1, "bytes": 2},
            {"block_type": "message", "count": 1, "bytes": 7},
            {"block_type": "reasoning", "count": 1, "bytes": 8},
        ])
    );
    let attempts = report["provider_attempts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        attempts.len(),
        1,
        "the interrupted request remains in the turn's record"
    );
    assert_eq!(attempts[0]["outcome"], "interrupted");
    assert_eq!(attempts[0]["contributed_output"], true);
    assert!(
        attempts[0]["ended_at_ms"].as_u64().unwrap()
            >= attempts[0]["started_at_ms"].as_u64().unwrap()
    );
}

/// Real protocol conversion with controlled stream outcomes; no network calls.
struct InspectorProtocolProvider {
    adapter: Box<dyn LlmProvider>,
    stream: MultiRoundMockProvider,
}

#[async_trait]
impl LlmProvider for InspectorProtocolProvider {
    fn model_id(&self) -> &str {
        self.adapter.model_id()
    }
    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        self.adapter.provider_request_snapshot(request, stream)
    }
    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<swage_core::ProviderAttemptDestination> {
        self.adapter.provider_request_destination(request, stream)
    }
    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unreachable!()
    }
    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!()
    }
    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        self.stream.stream(request)
    }
}

#[tokio::test]
async fn reopened_key_failure_keeps_the_rewritten_request_even_after_an_ending_retry() {
    let refused = ProviderError::Auth {
        model: None,
        provider: "west".into(),
    };
    let cause = refused.to_string();
    assert_reopened_failure(StreamChunk::ProviderFailure(refused), &cause).await;
}

#[tokio::test]
async fn reopened_feature_refusal_keeps_the_rewritten_request() {
    let refused = ProviderError::HttpError {
        status: 403,
        body: r#"{"error":{"message":"Reasoning summaries are unavailable"}}"#.into(),
    };
    let cause = refused.to_string();
    assert_reopened_failure(StreamChunk::ProviderFailure(refused), &cause).await;
}

#[tokio::test]
async fn reopened_stream_failures_keep_the_rewritten_request() {
    let cause = "Reasoning summaries are unavailable";
    assert_reopened_failure(
        StreamChunk::Error {
            message: cause.into(),
        },
        cause,
    )
    .await;
    let anomaly = "The endpoint returned no model output";
    assert_reopened_failure(
        StreamChunk::ProviderAnomaly {
            message: anomaly.into(),
        },
        anomaly,
    )
    .await;
    let redirected = "Connection failed after a redirect";
    assert_reopened_failure(
        StreamChunk::ProviderRedirected {
            message: redirected.into(),
        },
        redirected,
    )
    .await;
}

async fn assert_reopened_failure(terminal: StreamChunk, cause: &str) {
    use std::sync::atomic::Ordering;

    for retry_ending in [false, true] {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        let store: Arc<dyn swage_storage::Storage> = storage.clone();
        let sent = |model: &str| StreamChunk::ProviderRequestSent {
            request: serde_json::json!({"body": {"model": model}}),
            destination: None,
        };
        let mut rounds = Vec::new();
        if matches!(
            terminal,
            StreamChunk::Error { .. } | StreamChunk::ProviderAnomaly { .. }
        ) {
            rounds.push(vec![
                sent("earlier-model"),
                StreamChunk::Error {
                    message: "connection reset".into(),
                },
            ]);
        }
        rounds.push(vec![sent("sent-model"), terminal.clone()]);
        let stream = MultiRoundMockProvider::new(rounds);
        let recording = crate::completion_record::RecordingProvider::new(
            Arc::new(stream),
            Arc::clone(&store),
            crate::secret::SecretManager::new(store),
        )
        .with_provider_id("west");
        let provider = swage_provider::retry::RetryProvider::new(
            recording,
            swage_provider::retry::RetryConfig {
                max_retries: 1,
                initial_backoff: Duration::ZERO,
                max_backoff: Duration::ZERO,
            },
        );
        let (state, session_id) = crate::test_support::make_state_with_provider_and_root(
            Arc::new(provider),
            storage.clone(),
            None,
        )
        .await;
        let mut config = state.active_config();
        config.set_default_model_id("selected-model".into());
        config.providers.entries.insert(
            "west".into(),
            swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::OpenAi,
                base_url: Some("https://west.invalid/v1".into()),
                ..Default::default()
            },
        );
        state.replace_runtime(
            crate::test_support::with_mock_provider_entries(config),
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
        );
        storage
            .fail_next_ending
            .store(retry_ending, Ordering::SeqCst);
        let (tx, mut rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            TurnInput::from("Hello"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
        assert!(!storage.fail_next_ending.load(Ordering::SeqCst));
        let (message, live) = std::iter::from_fn(|| rx.try_recv().ok())
            .find_map(|event| match event {
                ServerEvent::TurnFailed {
                    message,
                    provider_failure: Some(failure),
                    ..
                } => Some((message, failure)),
                _ => None,
            })
            .expect("the live failure names the rejected request");
        assert_eq!(live.provider_id.as_deref(), Some("west"));
        assert_eq!(live.model, "sent-model");
        assert_eq!(live.cause, cause);
        assert!(
            message.contains("sent-model")
                && message.contains("https://west.invalid/v1")
                && !message.contains("selected-model")
                && message.contains(cause),
            "{message}"
        );
        let reopened = crate::service::ConversationService::new(storage.clone(), storage)
            .get_conversation(session_id)
            .await
            .unwrap();
        let last = reopened.messages.last().unwrap();
        assert_eq!(last.provider_failure.as_ref(), Some(&live));
        assert_eq!(last.failure_message.as_deref(), Some(message.as_str()));
    }
}

async fn inspector_cross_protocol_failover_turn() -> (AppState, Uuid, Uuid, serde_json::Value) {
    let primary = InspectorProtocolProvider {
        adapter: Box::new(swage_provider::openai::OpenAiProvider::from_config(
            swage_provider::ProviderConfig::keyless("primary-model", "http://unused.invalid/v1"),
        )),
        stream: MultiRoundMockProvider::new(vec![vec![StreamChunk::Error {
            message: "primary unavailable".into(),
        }]]),
    };
    let secondary = InspectorProtocolProvider {
        adapter: Box::new(swage_provider::anthropic::AnthropicProvider::new(
            "unused-key",
            "secondary-model",
        )),
        stream: MultiRoundMockProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "secondary answer".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]]),
    };
    let retry = swage_provider::retry::RetryConfig {
        max_retries: 0,
        initial_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
    };
    let storage = Arc::new(crate::test_support::MockStorage::new());
    let store: Arc<dyn swage_storage::Storage> = storage.clone();
    let recording = |provider, id| {
        crate::completion_record::RecordingProvider::new(
            Arc::new(provider),
            Arc::clone(&store),
            crate::secret::SecretManager::new(Arc::clone(&store)),
        )
        .with_provider_id(id)
    };
    let failover = swage_provider::failover::FailoverProvider::with_defaults(vec![
        Arc::new(swage_provider::retry::RetryProvider::new(
            recording(primary, "east"),
            retry.clone(),
        )),
        Arc::new(swage_provider::retry::RetryProvider::new(
            recording(secondary, "west"),
            retry,
        )),
    ]);
    let (state, session_id) = crate::test_support::make_state_with_provider_and_root(
        Arc::new(failover),
        Arc::clone(&storage),
        None,
    )
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("answer through failover"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let turn_id = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|e| match e {
            ServerEvent::ContextAssembled { turn_id, .. } => Some(turn_id),
            _ => None,
        })
        .unwrap();
    let report =
        serde_json::from_str(&storage.get_snapshot(turn_id).await.unwrap().unwrap()).unwrap();
    (state, session_id, turn_id, report)
}

#[tokio::test]
async fn inspector_cross_protocol_failover_identifies_each_attempt() {
    let (_, _, _, report) = inspector_cross_protocol_failover_turn().await;
    let attempts = report["provider_attempts"].as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(
        attempts[0]["provider"], "openai",
        "the primary attempt must identify its provider"
    );
    assert_eq!(attempts[1]["provider"], "anthropic");
    assert_eq!(attempts[0]["provider_id"], "east");
    assert_eq!(attempts[1]["provider_id"], "west");
    assert_eq!(attempts[0]["model_id"], "primary-model");
    assert_eq!(attempts[1]["model_id"], "secondary-model");
    assert_eq!(
        attempts[0]["destination"]["url"],
        "http://unused.invalid/v1/chat/completions"
    );
    assert_eq!(
        attempts[1]["destination"]["url"],
        "https://api.anthropic.com/v1/messages?beta=true"
    );
    assert_ne!(attempts[0]["route_id"], attempts[1]["route_id"]);
    assert!(attempts[0]["route_id"].is_string());
    assert!(attempts[1]["route_id"].is_string());
}

/// Each request a turn's round sends is listed among its session's model
/// calls as a round of that turn, the one that failed with the one that
/// answered, though each is sent beneath the failover and the retry that
/// stand between the agent and the provider recording it.
#[tokio::test]
async fn a_turns_requests_are_listed_as_rounds_of_the_turn() {
    use swage_protocol::hosting::{ModelCallPurpose, ModelCallQuery};

    let (state, session_id, turn_id, _) = inspector_cross_protocol_failover_turn().await;
    // A completion is recorded on a task of its own.
    let mut listed = None;
    for _ in 0..200 {
        let page = crate::model_calls::list(
            &state,
            ModelCallQuery {
                session_id: Some(session_id),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        if page.totals.calls == 2 {
            listed = Some(page);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let listed = listed.expect("both requests are listed");

    for call in &listed.calls {
        assert_eq!(call.purpose, Some(ModelCallPurpose::Reply), "{call:?}");
        assert_eq!(call.session_id, Some(session_id));
        assert_eq!(call.turn_id, Some(turn_id));
    }
    let mut ended: Vec<(&str, &str)> = listed
        .calls
        .iter()
        .map(|call| (call.model.as_str(), call.outcome.as_str()))
        .collect();
    ended.sort_unstable();
    assert_eq!(
        ended,
        [("primary-model", "failed"), ("secondary-model", "ended")]
    );
    assert!(listed.program_turns.is_empty());
}

#[tokio::test]
async fn inspector_cross_protocol_failover_records_each_request() {
    let (_, _, _, report) = inspector_cross_protocol_failover_turn().await;
    let requests = report["provider_visible"]["requests"].as_array().unwrap();
    assert_eq!(
        requests.len(),
        2,
        "both concrete provider requests must be recorded"
    );
    assert_eq!(requests[0]["request"]["provider"], "openai");
    assert_eq!(requests[1]["request"]["provider"], "anthropic");
    assert_eq!(requests[0]["request"]["body"]["model"], "primary-model");
    assert_eq!(requests[1]["request"]["body"]["model"], "secondary-model");
    let attempts = report["provider_attempts"].as_array().unwrap();
    for (attempt, request) in attempts.iter().zip(requests) {
        assert_eq!(attempt["request"], request["request"]);
        assert_eq!(attempt["id"], request["attempt_id"]);
    }
}

#[tokio::test]
async fn turn_detail_keeps_the_serving_route_after_the_session_changes_model() {
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use swage_protocol::client::turn::{TurnPollResponse, TurnServingModel};
    use tower::ServiceExt;

    let (state, session_id, turn_id, _) = inspector_cross_protocol_failover_turn().await;
    state
        .storage
        .set_session_selected_model(session_id, Some("new-choice".into()))
        .await
        .unwrap();

    let response = crate::server::build_router(state)
        .oneshot(
            Request::builder()
                .uri(format!("/api/turns/{turn_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: TurnPollResponse =
        serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await.unwrap()).unwrap();
    assert_eq!(
        body.serving_models.unwrap(),
        [TurnServingModel {
            model_id: "secondary-model".into(),
            provider: "anthropic".into(),
            provider_id: Some("west".into()),
        }]
    );
}
