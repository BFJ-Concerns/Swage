use std::sync::Arc;

use axum::{
    Router,
    http::{Request, StatusCode},
};
use tower::ServiceExt;
use uuid::Uuid;

use swage_protocol::client::turn::TurnStateView;
use swage_provider::LlmProvider;
use swage_storage::store::{SessionStore, Storage, TopicStore, TurnStore};

use crate::{
    handlers::test_support::{
        body_json, make_router, make_router_with_provider_and_config, spawn_live_server,
    },
    server::build_router,
    state::AppState,
    test_support::{
        CapturingMultiRoundProvider, HANG_BOUND, MockProvider, MockStorage, observe_until,
    },
};

#[tokio::test(flavor = "multi_thread")]
async fn async_turn_focus_reaches_compaction_prompt_and_snapshot() {
    use std::pin::Pin;
    use std::sync::Mutex as StdMutex;

    use futures::{Stream, stream};
    use swage_client::http::GatewayClient;
    use swage_core::{
        CompletionRequest, CompletionResponse, FinishReason, ProviderError, Role, StreamChunk,
        ToolCompletionRequest, ToolCompletionResponse,
    };
    use swage_storage::fixtures::append_message;
    use swage_storage::store::{MessageStore, ThreadStore};

    struct CompactionCapturingProvider {
        compaction_requests: StdMutex<Vec<CompletionRequest>>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for CompactionCapturingProvider {
        fn model_id(&self) -> &str {
            "compaction-capturing"
        }

        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            self.compaction_requests
                .lock()
                .expect("compaction request lock")
                .push(request);
            Ok(CompletionResponse {
                content: "Compacted history".to_string(),
                usage: Some(swage_core::TokenUsage::new(10, 2)),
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
            unreachable!("focused turn uses streaming completion")
        }

        fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            Box::pin(stream::iter(vec![
                StreamChunk::Delta {
                    content: "Focused reply".to_string(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ]))
        }
    }

    let provider = Arc::new(CompactionCapturingProvider {
        compaction_requests: StdMutex::new(Vec::new()),
    });
    let storage = Arc::new(MockStorage::new());
    let (base_url, server, storage) =
        spawn_live_server(Arc::clone(&provider) as Arc<dyn LlmProvider>, storage).await;
    let client = GatewayClient::new(&base_url);
    let conversation = client
        .create_conversation()
        .await
        .expect("create conversation through live gateway");
    let thread = storage
        .list_by_session(conversation.id)
        .await
        .expect("list conversation threads")
        .into_iter()
        .next()
        .expect("default thread exists");

    // Exceed the automatic token threshold with a long prior exchange.
    storage
        .append_message(append_message(thread.id, Role::User, "Review the minutes."))
        .await
        .unwrap();
    storage
        .append_message(append_message(
            thread.id,
            Role::Assistant,
            " meeting".repeat(22_000),
        ))
        .await
        .unwrap();

    let focus = "Preserve dates and named decisions";
    let turn_id = client
        .submit_turn_with_compaction_focus(
            conversation.id,
            Some(thread.id),
            "continue",
            None,
            Some(focus.to_string()),
        )
        .await
        .expect("submit focused async turn")
        .turn_id;

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let turn = client.poll_turn(turn_id).await.expect("poll focused turn");
        if matches!(turn.state.as_str(), "completed" | "failed" | "interrupted") {
            assert_eq!(turn.state.as_str(), "completed");
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "focused turn should finish before the deadline"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    {
        let requests = provider
            .compaction_requests
            .lock()
            .expect("compaction request lock");
        assert_eq!(requests.len(), 1, "history should trigger one compaction");
        assert!(
            requests[0]
                .messages
                .iter()
                .any(|message| message.text_content().contains(focus)),
            "the focus reaches the summarising request"
        );
    }

    let context_url = format!("{base_url}/api/turns/{turn_id}/context");
    let http = reqwest::Client::builder()
        .timeout(HANG_BOUND)
        .build()
        .expect("context HTTP client");
    let context = observe_until(async || {
        let response = http
            .get(&context_url)
            .send()
            .await
            .expect("fetch focused turn context");
        if response.status() == StatusCode::NOT_FOUND {
            return None;
        }
        let context = response
            .error_for_status()
            .expect("focused context response succeeds")
            .json::<swage_protocol::client::context::TurnContextResponse>()
            .await
            .expect("focused context matches protocol");
        (!context.report.compaction_applied.is_empty()).then_some(context)
    })
    .await
    .expect("focused compaction reaches the context snapshot");
    assert_eq!(context.turn_id, turn_id);
    assert_eq!(context.report.compaction_applied.len(), 1);
    assert_eq!(
        context.report.compaction_applied[0].focus.as_deref(),
        Some(focus)
    );

    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_api_turn_can_be_polled_before_and_after_a_sibling_finishes() {
    use swage_storage::model::{NewTurn, TurnState};
    use swage_storage::store::{SessionStore, ThreadStore, TurnQueueStore, TurnStore};

    use swage_core::StreamChunk;
    use swage_protocol::client::turn::{SubmitTurnResponse, TurnPollResponse};
    use swage_storage::NewThread;

    let root = tempfile::tempdir().unwrap();
    let storage =
        Arc::new(swage_storage::SqliteStorage::open(&root.path().join("turns.sqlite")).unwrap());
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(vec![
            StreamChunk::Delta {
                content: r#"{"answer":"queued"}"#.into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let router = build_router(state.clone());

    let create_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let create_body = body_json(create_resp).await;
    let conversation_id = create_body["id"]
        .as_str()
        .expect("conversation id")
        .parse::<Uuid>()
        .expect("conversation uuid");

    let session = storage
        .get_session(conversation_id)
        .await
        .expect("get session")
        .expect("session exists");
    let thread = storage
        .list_by_session(session.id)
        .await
        .expect("list threads")
        .into_iter()
        .next()
        .expect("root thread exists");

    let sibling = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let first = storage
        .create_turn(NewTurn {
            thread_id: sibling.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Pending,
            user_input: Some("first message".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("seed pending placeholder turn");

    state
        .occupy_session(conversation_id, tokio_util::sync::CancellationToken::new())
        .await;

    let schema = serde_json::json!({
        "type": "object",
        "properties": {"answer": {"type": "string"}},
        "required": ["answer"]
    });
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/turns")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "conversation_id": conversation_id,
                        "message": "second message",
                        "thread_id": thread.id,
                        "output_schema": schema,
                        "compaction_focus": "keep the question"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let body: SubmitTurnResponse = serde_json::from_value(body_json(resp).await).unwrap();
    assert_eq!(body.status, TurnStateView::Queued);
    let turn_id = body.turn_id;
    assert_ne!(turn_id, first.id);
    let queued = storage
        .list_queued_turn_inputs(conversation_id)
        .await
        .unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].content, "second message");
    assert!(!queued[0].attended);
    assert!(queued[0].own_turn);
    let options = queued[0].turn_options.as_ref().unwrap();
    assert_eq!(options.output_schema.as_ref(), Some(&schema));
    assert_eq!(
        options.compaction_focus.as_deref(),
        Some("keep the question")
    );

    async fn poll(router: &Router, id: Uuid) -> TurnPollResponse {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/turns/{id}"))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        serde_json::from_value(body_json(response).await).unwrap()
    }

    let waiting = poll(&router, turn_id).await;
    assert_eq!(waiting.turn_id, turn_id);
    assert_eq!(waiting.state, TurnStateView::Queued);
    storage
        .update_turn_state(first.id, TurnState::Completed)
        .await
        .unwrap();
    state.vacate_session(conversation_id).await;
    assert_eq!(
        crate::turn_queue::drain_queue(&state, conversation_id)
            .await
            .unwrap(),
        Some(turn_id)
    );

    let completed = poll(&router, turn_id).await;
    assert_eq!(completed.turn_id, turn_id);
    assert_eq!(completed.state, TurnStateView::Completed);
    assert_eq!(
        completed.structured_output,
        Some(serde_json::json!({"answer":"queued"}))
    );
    let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
    assert_eq!(turn.thread_id, thread.id);
    assert!(!turn.attribution.attended);
}

#[tokio::test]
async fn post_turns_rejects_unknown_model_before_creating_a_pending_turn() {
    use swage_storage::store::{SessionStore, ThreadStore, TurnStore};

    let storage = Arc::new(MockStorage::new());
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "first".to_string();
    config.models.entries.insert(
        "first".to_string(),
        swage_config::ModelEndpointConfig::default(),
    );
    config.models.entries.insert(
        "second".to_string(),
        swage_config::ModelEndpointConfig::default(),
    );
    let (router, storage) = make_router_with_provider_and_config(
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        storage,
        config,
    );

    let create = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .expect("create conversation response");
    let create_body = body_json(create).await;
    let conversation_id = create_body["id"]
        .as_str()
        .expect("conversation id")
        .parse::<Uuid>()
        .expect("valid conversation id");

    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/turns")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "conversation_id": conversation_id,
                        "message": "hello",
                        "model": "missing"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .expect("unknown-model response");

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    let message = body["message"].as_str().expect("validation message");
    assert!(message.contains("missing"));
    assert!(message.contains("first"));
    assert!(message.contains("second"));

    let session = storage
        .get_session(conversation_id)
        .await
        .expect("get conversation")
        .expect("conversation exists");
    let thread = storage
        .list_by_session(session.id)
        .await
        .expect("list threads")
        .into_iter()
        .next()
        .expect("root thread");
    assert!(
        storage
            .list_turns_by_thread(thread.id)
            .await
            .expect("list turns")
            .is_empty(),
        "an invalid requested model must not create a pending turn"
    );
}

#[tokio::test]
async fn post_turns_admits_an_image_for_the_selected_openai_provider() {
    let storage = Arc::new(MockStorage::new());
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "google".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Google,
            ..Default::default()
        },
    );
    config.providers.entries.insert(
        "openai".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            ..Default::default()
        },
    );
    config.models.default = "gemini".into();
    config.models.entries.insert(
        "gemini".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "google".into(),
            model_id: "gemini-wire".into(),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "gpt".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "openai".into(),
            model_id: "gpt-wire".into(),
            ..Default::default()
        },
    );
    let (router, _storage) = make_router_with_provider_and_config(
        Arc::new(MockProvider::new(vec![
            swage_core::StreamChunk::Delta {
                content: "a cat".into(),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ])) as Arc<dyn LlmProvider>,
        storage,
        config,
    );

    let create = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .expect("create conversation response");
    let conversation_id = body_json(create).await["id"]
        .as_str()
        .expect("conversation id")
        .to_string();

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/turns")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "conversation_id": conversation_id,
                        "message": "what is this?",
                        "model": "gpt",
                        "attachments": [{"kind": "image_url", "url": "https://example.test/cat.png"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .expect("turn response");

    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = body_json(response).await;
    let turn_id: Uuid = body["turn_id"]
        .as_str()
        .expect("turn id")
        .parse()
        .expect("turn UUID");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("GET")
                        .uri(format!("/api/turns/{turn_id}"))
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .expect("turn poll response");
            assert_eq!(response.status(), StatusCode::OK);
            let turn = body_json(response).await;
            if turn["state"] == "completed" {
                break;
            }
            assert_ne!(turn["state"], "failed", "{turn}");
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("selected-provider turn completes");
}

#[tokio::test]
async fn image_scheme_rest_preflight_uses_topic_and_agent_policy() {
    use swage_storage::store::{SessionStore, TopicStore};

    for agent_override in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let topic_dir = root.path().join("topics/images");
        std::fs::create_dir_all(&topic_dir).unwrap();
        std::fs::write(
            topic_dir.join("config.toml"),
            "[attachments]\naccepted_schemes = ['http']\n",
        )
        .unwrap();
        if agent_override {
            let agent_dir = topic_dir.join("agents/gateway");
            std::fs::create_dir_all(&agent_dir).unwrap();
            std::fs::write(
                agent_dir.join("config.toml"),
                "[attachments]\naccepted_schemes = ['ftp']\n",
            )
            .unwrap();
        }
        let storage = Arc::new(MockStorage::new());
        let topic = storage
            .create(swage_storage::model::NewTopic {
                name: "Images".into(),
                slug: "images".into(),
            })
            .await
            .unwrap();
        let session = storage
            .create_session(swage_storage::NewSession {
                agent_id: "gateway".into(),
                ..swage_storage::fixtures::new_session(topic.id)
            })
            .await
            .unwrap();
        swage_storage::ThreadStore::create(
            storage.as_ref(),
            swage_storage::model::NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        let (provider, requests) = CapturingMultiRoundProvider::new(vec![vec![
            swage_core::StreamChunk::Delta {
                content: "seen".into(),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ]]);
        let state = AppState::new_with_config_root(
            storage.clone() as Arc<dyn Storage>,
            storage.clone() as Arc<dyn TopicStore>,
            Arc::new(provider),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_owned(),
        );
        let router = build_router(state);
        let url = if agent_override {
            "ftp://example.test/a.png"
        } else {
            "http://example.test/a.png"
        };
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/turns")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        serde_json::json!({
                            "conversation_id": session.id,
                            "message": "look",
                            "attachments": [{"kind": "image_url", "url": url}]
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body = body_json(response).await;
        assert_eq!(
            status,
            StatusCode::ACCEPTED,
            "scoped policy must admit {url}: {body}"
        );
        let turn_id = body["turn_id"].as_str().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let response = router
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(format!("/api/turns/{turn_id}"))
                            .body(axum::body::Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let turn = body_json(response).await;
                assert_ne!(
                    turn["state"], "failed",
                    "scoped execution must agree: {turn}"
                );
                if turn["state"] == "completed" {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("scoped turn completes");
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|request| request.messages.iter().any(|message| message
                    .content()
                    .contains(&swage_core::ContentPart::ImageUrl { url: url.into() }))),
            "the provider receives the admitted reference intact"
        );

        // The install default allows HTTPS, but this scope does not.
        let refused = router.oneshot(
            Request::builder().method("POST").uri("/api/turns")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(serde_json::json!({
                    "conversation_id": session.id,
                    "message": "look again",
                    "attachments": [{"kind": "image_url", "url": "https://example.test/a.png"}]
                }).to_string())).unwrap()
        ).await.unwrap();
        assert_eq!(refused.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let body = body_json(refused).await;
        assert!(
            body["message"].as_str().unwrap().contains("https"),
            "{body}"
        );
        assert_eq!(
            requests.lock().unwrap().len(),
            1,
            "the refused send never calls the provider"
        );
    }
}

#[tokio::test]
async fn post_turns_refuses_a_selected_codex_image_before_persistence() {
    let storage = Arc::new(MockStorage::new());
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "openai".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            ..Default::default()
        },
    );
    config.providers.entries.insert(
        "codex".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Codex,
            ..Default::default()
        },
    );
    config.models.default = "gpt".into();
    config.models.entries.insert(
        "gpt".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "openai".into(),
            model_id: "gpt-wire".into(),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "codex".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "codex".into(),
            model_id: "codex-wire".into(),
            ..Default::default()
        },
    );
    let (router, storage) = make_router_with_provider_and_config(
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        storage,
        config,
    );

    let create = router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/conversations")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .expect("create conversation response");
    let conversation_id = body_json(create).await["id"]
        .as_str()
        .expect("conversation id")
        .to_string();

    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/turns")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    serde_json::json!({
                        "conversation_id": conversation_id,
                        "message": "what is this?",
                        "model": "codex",
                        "attachments": [{"kind": "image_url", "url": "https://example.test/cat.png"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .expect("refused response");

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["code"], "validation_error");
    assert!(
        body["message"]
            .as_str()
            .is_some_and(|message| message.contains("image")),
        "{body}"
    );
    let session = storage
        .get_session(
            conversation_id
                .parse()
                .expect("conversation id remains a UUID"),
        )
        .await
        .expect("read conversation")
        .expect("conversation exists");
    let thread = swage_storage::store::ThreadStore::list_by_session(storage.as_ref(), session.id)
        .await
        .expect("list threads")
        .into_iter()
        .next()
        .expect("root thread");
    assert!(
        storage
            .list_turns_by_thread(thread.id)
            .await
            .expect("list turns")
            .is_empty(),
        "a refused attachment must not create a turn record"
    );
}

#[tokio::test]
async fn cancel_conversation_turn_stops_the_running_turn_without_a_socket() {
    let storage = Arc::new(MockStorage::new());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let session_id = Uuid::new_v4();
    let token = tokio_util::sync::CancellationToken::new();
    state.occupy_session(session_id, token.clone()).await;

    let resp = build_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{session_id}/cancel"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    assert!(token.is_cancelled());
}

#[tokio::test]
async fn cancel_conversation_turn_refuses_when_nothing_runs() {
    let (router, _) = make_router();
    let resp = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/conversations/{}/cancel", Uuid::new_v4()))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let body = body_json(resp).await;
    assert_eq!(body["code"].as_str().unwrap(), "conflict");
}

#[tokio::test]
async fn get_turn_context_returns_404_for_unknown_turn() {
    let (router, _) = make_router();
    let unknown_id = Uuid::new_v4();

    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/turns/{unknown_id}/context"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    let body = body_json(resp).await;
    assert_eq!(body["code"].as_str().unwrap(), "not_found");
}

async fn context_turn(
    storage: &MockStorage,
    state: swage_storage::TurnState,
) -> swage_storage::Turn {
    use swage_storage::model::{NewSession, NewTurn};

    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(NewSession {
            agent_id: "operator".into(),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .unwrap();
    let thread = swage_storage::ThreadStore::create(
        storage,
        swage_storage::model::NewThread {
            session_id: session.id,
            agent_id: "operator".into(),
        },
    )
    .await
    .unwrap();
    storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "operator".into(),
            state,
            user_input: Some("test request".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_running_turns_context_says_its_record_is_still_being_written() {
    use swage_storage::TurnState;
    use swage_storage::store::ContextSnapshotStore;

    let (router, storage) = make_router();
    let turn = context_turn(&storage, TurnState::Processing).await;
    storage
        .store_snapshot(
            turn.id,
            &serde_json::to_string(&swage_protocol::client::context::AssemblyReport::default())
                .unwrap(),
        )
        .await
        .unwrap();
    let context = |router: Router| async move {
        let response = router
            .oneshot(
                Request::builder()
                    .uri(format!("/api/turns/{}/context", turn.id))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        body_json(response).await
    };

    assert_eq!(context(router.clone()).await["running"], true);
    storage
        .update_turn_state(turn.id, TurnState::Completed)
        .await
        .unwrap();
    assert_eq!(context(router).await["running"], false);
}

#[tokio::test]
async fn get_turn_context_returns_200_with_report() {
    use swage_storage::store::ContextSnapshotStore;

    let (router, storage) = make_router();
    let turn_id = context_turn(&storage, swage_storage::TurnState::Completed)
        .await
        .id;
    let report = swage_protocol::client::context::AssemblyReport {
        total_tokens: 1024,
        tool_scope: Some(swage_protocol::client::context::ToolScope {
            effective_root: "/var/lib/swage/scratch/topics/example/sessions/example".into(),
        }),
        ..Default::default()
    };
    let report_json = serde_json::to_string(&report).unwrap();

    // Store a snapshot directly — simulates what the context engine writes.
    storage.store_snapshot(turn_id, &report_json).await.unwrap();

    let resp = router
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/turns/{turn_id}/context"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    assert_eq!(body["turn_id"].as_str().unwrap(), turn_id.to_string());
    assert_eq!(body["report"]["total_tokens"].as_i64().unwrap(), 1024);
    assert_eq!(
        body["running"], false,
        "a completed turn is no longer running"
    );
    assert_eq!(
        body["report"]["tool_scope"]["effective_root"],
        "/var/lib/swage/scratch/topics/example/sessions/example"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn redacted_context_stays_readable_after_a_provider_capture_is_appended() {
    use swage_core::{Effort, EffortControl, ResolvedEffort};
    use swage_protocol::client::{
        context::{AssemblyReport, TurnContextResponse},
        context::{OpeningAccount, OpeningReason},
        provider_account::ProviderVisibleSummary,
    };
    use swage_storage::{
        SqliteStorage,
        model::{NewThread, NewTurn, TurnState},
        store::{ContextSnapshotStore, SecretStore, ThreadStore},
    };

    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: "operator".into(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "operator".into(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();

    // The same text is public as a typed effort and private in prompt content.
    storage
        .registered_secret_values()
        .replace(vec!["medium".to_owned()]);
    let report = serde_json::to_value(AssemblyReport {
        provider_visible: Some(ProviderVisibleSummary {
            effort: Some(ResolvedEffort {
                requested: Effort::Medium,
                control: EffortControl::Level {
                    level: Effort::Medium,
                },
                clamped_to: None,
                note: Some("selected medium".into()),
                parameters: None,
            }),
            ..Default::default()
        }),
        opening: Some(OpeningAccount {
            first_sent_by: turn.id,
            opened_for: OpeningReason::First,
            told: vec!["The folder /work/tok-5f1e0c9a77".into()],
        }),
        ..Default::default()
    })
    .unwrap();
    let mut report = crate::turn::TurnReport::new(report);
    crate::turn::append_provider_visible_request(
        &mut report,
        1,
        serde_json::json!({"prompt": "medium"}),
    );
    let event = swage_protocol::client::websocket::ServerEvent::ContextAssembled {
        turn_id: turn.id,
        report: serde_json::from_value(report.value().clone()).unwrap(),
    };
    let frame = crate::answer_masking::server_event_text(storage.as_ref(), event)
        .await
        .unwrap();
    let frame: swage_protocol::client::websocket::ServerEvent =
        serde_json::from_str(&frame).unwrap();
    let swage_protocol::client::websocket::ServerEvent::ContextAssembled { report: live, .. } =
        frame
    else {
        panic!("context event expected");
    };
    let visible = live.provider_visible.unwrap();
    assert_eq!(visible.effort.unwrap().requested, Effort::Medium);
    assert_eq!(visible.requests[0].request["prompt"], "[REDACTED_SECRET]");

    report.store(storage.as_ref(), turn.id).await.unwrap();
    crate::turn::append_provider_visible_reasoning(
        &mut report,
        1,
        "thought about medium".into(),
        None,
    );
    report.store(storage.as_ref(), turn.id).await.unwrap();

    // The turn told of a folder before the value in its path was stored.
    let recorded = storage.get_snapshot(turn.id).await.unwrap().unwrap();
    assert!(recorded.contains("tok-5f1e0c9a77"));
    let stored_since = vec!["medium".to_owned(), "tok-5f1e0c9a77".to_owned()];
    storage.registered_secret_values().replace(stored_since);
    let event = swage_protocol::client::websocket::ServerEvent::ContextAssembled {
        turn_id: turn.id,
        report: serde_json::from_str(&recorded).unwrap(),
    };
    let frame = crate::answer_masking::server_event_text(storage.as_ref(), event)
        .await
        .unwrap();
    assert!(!frame.contains("tok-5f1e0c9a77"), "{frame}");

    let router = build_router(AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    ));
    let response = router
        .oneshot(
            Request::builder()
                .uri(format!("/api/turns/{}/context", turn.id))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let context: TurnContextResponse = serde_json::from_value(body_json(response).await).unwrap();
    assert_eq!(
        context.report.opening.unwrap().told,
        ["The folder /work/[REDACTED_SECRET]"]
    );
    let provider = context.report.provider_visible.unwrap();
    let effort = provider.effort.unwrap();
    assert_eq!(effort.requested, Effort::Medium);
    assert_eq!(effort.note.as_deref(), Some("selected [REDACTED_SECRET]"));
    assert_eq!(provider.requests[0].request["prompt"], "[REDACTED_SECRET]");
    assert_eq!(
        provider.reasoning[0].content,
        "thought about [REDACTED_SECRET]"
    );
}

#[test]
fn serving_evidence_keeps_partial_output_and_distinguishes_same_model_on_two_providers() {
    use serde_json::json;
    use swage_protocol::client::turn::TurnServingModel;

    let attempt = |id, provider_id, outcome, contributed_output| {
        json!({
            "id": id, "round": 1, "attempt": 1, "provider": "openai", "model_id": "shared",
            "provider_id": provider_id, "route_id": "direct", "started_at_ms": 1,
            "outcome": outcome, "contributed_output": contributed_output,
        })
    };
    let snapshot = json!({
        "provider_attempts": [
            attempt("a", Some("refused"), "not_sent", false),
            attempt("b", Some("first"), "failed", true),
            attempt("c", Some("second"), "succeeded", true),
            attempt("d", Some("second"), "succeeded", true),
            attempt("e", Some("unreachable"), "failed", false),
        ],
    });
    let models = super::serving_models(&snapshot.to_string()).unwrap();
    assert_eq!(
        models,
        ["first", "second"].map(|id| TurnServingModel {
            model_id: "shared".into(),
            provider: "openai".into(),
            provider_id: Some(id.into()),
        })
    );

    // An installed program names its models itself, and by names of its own.
    let mut handed_over = attempt("f", Some("program"), "succeeded", true);
    handed_over["route_id"] = crate::installed_program::ATTEMPT_ROUTE.into();
    let served = json!({
        "model_id": "shared-in-full", "provider": "maker", "provider_id": "program",
    });
    let snapshot = json!({
        "provider_attempts": [handed_over],
        "provider_visible": { "runtime_serving_models": [served] },
    });
    let models = super::serving_models(&snapshot.to_string()).unwrap();
    assert_eq!(json!(models), json!([served]));

    let mut legacy = attempt("legacy", None, "succeeded", false);
    legacy.as_object_mut().unwrap().remove("provider_id");
    legacy.as_object_mut().unwrap().remove("contributed_output");
    let snapshot = json!({"provider_attempts": [legacy]});
    assert_eq!(
        super::serving_models(&snapshot.to_string()).unwrap(),
        [TurnServingModel {
            model_id: "shared".into(),
            provider: "openai".into(),
            provider_id: None,
        }]
    );
    assert!(
        super::serving_models(
            r#"{"provider_visible":{"effective_model":{"model_id":"selected"}}}"#
        )
        .unwrap()
        .is_empty()
    );
}

#[tokio::test]
async fn polling_does_not_expose_a_success_while_its_audit_is_pending() {
    use swage_storage::model::{NewTurn, TurnState};

    let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: thread.agent_id,
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let events = crate::turn_queue::deliver_turn_to_session(
        &state,
        session_id,
        turn.id,
        crate::websocket::ServerEvent::TurnStarted {
            turn_id: turn.id,
            thread_id: turn.thread_id,
            client_id: None,
            began_ms_ago: None,
        },
        None,
    )
    .await;
    state
        .storage
        .update_turn_state(turn.id, TurnState::Completed)
        .await
        .unwrap();

    let poll = || async {
        let response = super::get_turn(
            axum::extract::State(state.clone()),
            crate::error::Path(turn.id),
        )
        .await
        .unwrap();
        serde_json::from_value::<super::TurnPollResponse>(body_json(response).await).unwrap()
    };

    assert_eq!(poll().await.state, TurnStateView::Processing);
    state
        .storage
        .force_turn_failure(turn.id, "audit failed")
        .await
        .unwrap();
    let relay = state
        .turn_event_deliveries
        .lock()
        .await
        .remove(&turn.id)
        .unwrap();
    drop(events);
    let delivery = relay.lock().await.take().unwrap();
    delivery.finish().await.unwrap();

    let outcome = poll().await;
    assert_eq!(outcome.state, TurnStateView::Failed);
    assert_eq!(outcome.failure_message.as_deref(), Some("audit failed"));
}

/// A Stop that the store refuses still stops the work — whether of the whole
/// conversation or of a single task. The person is told that it was not saved,
/// and it is once the store takes it.
#[tokio::test]
async fn a_stop_that_cannot_be_saved_says_so_and_is_saved_later() {
    use swage_storage::store::AuditStore;
    for one_task in [false, true] {
        let storage = Arc::new(MockStorage::new());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let session_id = Uuid::new_v4();
        let token = tokio_util::sync::CancellationToken::new();
        state.occupy_session(session_id, token.clone()).await;
        let turn_id = state
            .turn_ownership
            .session(session_id)
            .holder()
            .await
            .expect("the session holds a turn");
        storage.fail_audit_writes_of(swage_storage::TURN_STOP_REQUESTED);

        let pressed = chrono::Utc::now();
        let uri = if one_task {
            format!("/api/conversations/{session_id}/cancel?turn_id={turn_id}")
        } else {
            format!("/api/conversations/{session_id}/cancel")
        };
        let resp = build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(token.is_cancelled(), "the work is stopped all the same");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let told = body_json(resp).await["message"].to_string();
        assert!(told.contains("could not save"), "{told}");

        let mended = chrono::Utc::now();
        storage.allow_audit_writes_of_every_kind();
        let (expected_kind, expected_id) = if one_task {
            ("turn", turn_id.to_string())
        } else {
            ("session", session_id.to_string())
        };
        let saved = crate::test_support::observe_until(async || {
            let events = storage.list_audit_events().await.unwrap();
            events.into_iter().find(|event| {
                event.entity_kind == expected_kind
                    && event.event_kind == swage_storage::TURN_STOP_REQUESTED
            })
        })
        .await
        .expect("the Stop is saved in the end");
        assert_eq!(saved.entity_id, expected_id);
        if !one_task {
            assert!(pressed <= saved.created_at && saved.created_at < mended);
        }
    }
}
