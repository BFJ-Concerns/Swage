use std::sync::Arc;
use std::time::Duration;

use swage_agent::fixtures::TraceRecorder;
use swage_core::StreamChunk;
use swage_provider::LlmProvider;
use swage_storage::store::SessionStore;
use tokio::sync::Mutex;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingProvider, MockStorage, SwageHomeGuard, make_state_with_config,
    make_state_with_config_and_storage, make_state_with_provider_and_root, make_state_with_session,
    make_storage_with_session, with_mock_provider_entries,
};
use crate::turn::{TurnInput, process_turn};
use swage_storage::TurnState;

#[tokio::test]
async fn a_stalled_activity_stamp_cannot_hold_a_completed_reply_or_its_session() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = crate::test_support::make_state_with_storage(
        vec![
            StreamChunk::Delta {
                content: "finished".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        Arc::clone(&storage),
    )
    .await;
    let _blocked = storage.activity_write.lock().await;
    let trace = TraceRecorder::default();
    let (sender, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, sender).await;
    tokio::time::timeout(
        Duration::from_secs(10),
        trace.capture(crate::turn::process_person_turn(
            &state,
            session_id,
            None,
            TurnInput::text("go"),
        )),
    )
    .await
    .expect("completion must not depend on the timestamp")
    .unwrap();
    let mut completed = None;
    while let Ok(event) = events.try_recv() {
        if let ServerEvent::TurnComplete { turn_id, .. } = event {
            completed = Some(turn_id);
        }
    }
    let id = completed.expect("the listener received completion");
    assert_eq!(
        state.storage.get_turn(id).await.unwrap().unwrap().state,
        TurnState::Completed
    );
    assert!(!state.session_is_occupied(session_id).await);
    let messages = trace.messages();
    let stamp = messages
        .iter()
        .find(|event| event.message() == Some("session activity write timed out"))
        .unwrap();
    assert_eq!(stamp.fields["turn_id"], id.to_string());
    assert_eq!(stamp.fields["session_id"], session_id.to_string());
}

#[tokio::test]
async fn provider_retry_events_name_the_requested_turn_model() {
    let (provider, captured_request) = CapturingProvider::new(vec![StreamChunk::Error {
        message: "provider overloaded".into(),
    }]);
    let provider = swage_provider::retry::RetryProvider::new(
        provider,
        swage_provider::retry::RetryConfig {
            max_retries: 3,
            initial_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
        },
    );
    let (storage, session_id) = make_storage_with_session().await;
    storage
        .set_session_selected_model(session_id, Some("selected-catalogue-entry".into()))
        .await
        .expect("select session model");
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "agent-default".into();
    for (id, model_id) in [
        ("agent-default", "claude-sonnet-5-5"),
        (
            "selected-catalogue-entry",
            "gpt-model-access-does-not-exist",
        ),
    ] {
        config.models.entries.insert(
            id.into(),
            swage_config::ModelEndpointConfig {
                model_id: model_id.into(),
                ..Default::default()
            },
        );
    }
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("Hi"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("provider failure is surfaced as an event");

    let requested_model = captured_request
        .lock()
        .unwrap()
        .as_ref()
        .expect("provider received a request")
        .model
        .clone()
        .expect("turn selected a model");
    assert_eq!(requested_model, "gpt-model-access-does-not-exist");
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let retry_models: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::ProviderRetryStarted { provider, .. }
            | ServerEvent::ProviderRetrySettled { provider, .. } => Some(provider.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        retry_models.len(),
        4,
        "three retry starts and final settlement"
    );
    for model in retry_models {
        assert_eq!(
            model, requested_model,
            "retry status must name the request model"
        );
    }
    let (live_failure, failure) = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::TurnFailed {
                message,
                provider_failure: Some(failure),
                ..
            } => Some((message.as_str(), failure)),
            _ => None,
        })
        .unwrap();
    assert_eq!(failure.model, requested_model);
    assert!(live_failure.contains(&requested_model));
    let conversation =
        crate::service::ConversationService::new(state.storage.clone(), state.topic_store.clone())
            .get_conversation(session_id)
            .await
            .unwrap();
    assert_eq!(conversation.messages.len(), 1);
    assert_eq!(
        conversation.messages[0].provider_failure.as_ref(),
        Some(failure)
    );
    assert_eq!(
        conversation.messages[0].failure_message.as_deref(),
        Some(live_failure)
    );
}

// -----------------------------------------------------------------------
// Token usage structured log tests
// -----------------------------------------------------------------------

/// Verifies that process_turn emits an INFO-level tracing event at turn
/// completion that includes input_tokens, output_tokens, and
/// cost_microcents as structured fields. This event extends the turn span
/// with cost-visibility for operators reading JSON logs.
#[tokio::test]
async fn process_turn_logs_token_usage_at_completion() {
    use swage_core::TokenUsage;

    let recorder = TraceRecorder::default();
    recorder
        .capture(async {
            let chunks = vec![
                StreamChunk::Delta {
                    content: "ok".to_string(),
                },
                StreamChunk::Usage(TokenUsage::new(100, 50)),
                StreamChunk::Done {
                    finish_reason: None,
                },
            ];
            let mut config = swage_config::ResolvedConfig::default();
            config.models.default = "fixture".into();
            config.models.entries.insert(
                "fixture".into(),
                swage_config::ModelEndpointConfig {
                    model_id: "mock-model".into(),
                    provider_id: "fixture-provider".into(),
                    ..Default::default()
                },
            );
            config.runtime.pricing.models.insert(
                "mock-model".into(),
                swage_config::model::ModelPricing {
                    input_price_per_mtok: 2_000_000,
                    output_price_per_mtok: 4_000_000,
                    ..Default::default()
                },
            );
            let config = with_mock_provider_entries(config);
            let (state, session_id) = make_state_with_config(chunks, config).await;
            let (tx, mut rx) = mpsc::unbounded_channel();

            process_turn(
                &state,
                session_id,
                None,
                "test".to_string(),
                tx,
                Arc::new(Mutex::new(SubscriptionState::new(true))),
                None,
            )
            .await
            .expect("turn should complete");

            let turn_id = std::iter::from_fn(|| rx.try_recv().ok())
                .find_map(|event| match event {
                    ServerEvent::TurnComplete { turn_id, .. } => Some(turn_id),
                    _ => None,
                })
                .expect("TurnComplete event");
            let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
            assert_eq!(turn.cost_microcents, Some(400));
        })
        .await;

    let events = recorder.events();
    let usage = events
        .iter()
        .find(|event| {
            *event.metadata.level() == tracing::Level::INFO
                && event.message() == Some("turn_complete")
        })
        .unwrap_or_else(|| panic!("expected an INFO turn_complete event; saw events: {events:?}"));
    for (field, expected) in [
        ("input_tokens", "100"),
        ("output_tokens", "50"),
        ("cost_microcents", "Some(400)"),
    ] {
        assert_eq!(
            usage.fields.get(field).map(String::as_str),
            Some(expected),
            "{field}"
        );
    }
}

/// A completed turn's cost prices the input its provider's cache served
/// at the model's cache price. A turn of any kind reaches its cost here,
/// with the cache counts its completion carries.
#[tokio::test]
async fn a_turns_cost_prices_what_the_cache_served_at_the_models_cache_price() {
    use swage_core::TokenUsage;

    let chunks = vec![
        StreamChunk::Delta {
            content: "ok".to_string(),
        },
        StreamChunk::Usage(TokenUsage::new(1000, 50).with_cache(Some(800), None, None)),
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let mut config = swage_config::ResolvedConfig::default();
    config.models.default = "fixture".into();
    config.models.entries.insert(
        "fixture".into(),
        swage_config::ModelEndpointConfig {
            model_id: "mock-model".into(),
            provider_id: "fixture-provider".into(),
            ..Default::default()
        },
    );
    config.runtime.pricing.models.insert(
        "mock-model".into(),
        swage_config::model::ModelPricing {
            input_price_per_mtok: 2_000_000,
            output_price_per_mtok: 4_000_000,
            cache_read_price_per_mtok: Some(200_000),
            ..Default::default()
        },
    );
    let config = with_mock_provider_entries(config);
    let (state, session_id) = make_state_with_config(chunks, config).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "test".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let mut cost = None;
    while let Ok(event) = rx.try_recv() {
        if let ServerEvent::TurnComplete {
            cost_microcents, ..
        } = event
        {
            cost = cost_microcents;
        }
    }
    // 200 tokens at the input price, 800 at the cache's, and 50 written:
    // 400 + 160 + 200. With none of it cached the turn would cost 2,200.
    assert_eq!(cost, Some(760));
}

#[tokio::test]
async fn completion_without_usage_reports_absence_in_logs_and_subscribed_event() {
    let recorder = TraceRecorder::default();
    recorder
        .capture(async {
            let (state, session_id) = make_state_with_session(vec![
                StreamChunk::Delta {
                    content: "ok".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ])
            .await;
            let (tx, mut rx) = mpsc::unbounded_channel();
            process_turn(
                &state,
                session_id,
                None,
                "test".to_string(),
                tx,
                Arc::new(Mutex::new(SubscriptionState::new(true))),
                None,
            )
            .await
            .unwrap();
            let mut completed = None;
            while let Ok(event) = rx.try_recv() {
                if let ServerEvent::TurnComplete {
                    input_tokens,
                    output_tokens,
                    cost_microcents,
                    ..
                } = event
                {
                    completed = Some((input_tokens, output_tokens, cost_microcents));
                }
            }
            assert_eq!(
                completed,
                Some((None, None, None)),
                "completion must not invent zero usage"
            );
        })
        .await;
    let events = recorder.messages();
    let completion = &events
        .iter()
        .find(|event| event.message() == Some("turn_complete"))
        .unwrap_or_else(|| panic!("completion must be logged; saw events: {events:?}"))
        .fields;
    assert_eq!(completion.get("input_tokens"), None);
    assert_eq!(completion.get("output_tokens"), None);
    assert_eq!(
        completion
            .get("input_unavailable_reason")
            .map(String::as_str),
        Some("provider reported no input count")
    );
    assert_eq!(
        completion
            .get("output_unavailable_reason")
            .map(String::as_str),
        Some("provider reported no output count")
    );
    assert_eq!(
        completion.get("cost_microcents").map(String::as_str),
        Some("None")
    );
    assert_eq!(
        completion
            .get("cost_unavailable_reason")
            .map(String::as_str),
        Some("provider reported no cost and token usage is incomplete")
    );
}

// -----------------------------------------------------------------------
// Token usage persistence tests
// -----------------------------------------------------------------------

/// When the provider returns a Usage chunk, the turn record should have
/// non-null input_tokens and output_tokens in storage after completion.
#[tokio::test]
async fn token_usage_persisted_to_turn_record() {
    use swage_core::TokenUsage;

    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".to_string(),
        },
        StreamChunk::Usage(TokenUsage::new(42, 17)),
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_session(chunks).await;
    let (tx, _rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Hi".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    assert_eq!(turns.len(), 1);

    let turn = &turns[0];
    assert_eq!(
        turn.input_tokens,
        Some(42),
        "input_tokens should be persisted from provider usage"
    );
    assert_eq!(
        turn.output_tokens,
        Some(17),
        "output_tokens should be persisted from provider usage"
    );
}

/// When the provider does not return a Usage chunk, token fields should
/// remain NULL (None) in the turn record.
#[tokio::test]
async fn token_usage_remains_null_when_provider_sends_no_usage() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_session(chunks).await;
    let (tx, _rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "Hi".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();

    // No provider round reported usage, so the counts stay unset. A zero
    // here would be a spend claim the provider never made, and budget
    // reconstruction would read it as "this turn cost nothing".
    let turn = &turns[0];
    assert_eq!(
        turn.input_tokens, None,
        "input_tokens should stay unset when no usage was reported, not read as zero"
    );
    assert_eq!(
        turn.output_tokens, None,
        "output_tokens should stay unset when no usage was reported, not read as zero"
    );
}

#[tokio::test]
async fn provider_reply_usage_reaches_the_turn_record() {
    use axum::{Router, http::header::CONTENT_TYPE, routing::post};
    use swage_provider::{ProviderConfig, anthropic::AnthropicProvider, openai::OpenAiProvider};

    let anthropic_sse = concat!(
        "event: message_start\ndata: {\"message\":{\"usage\":{\"input_tokens\":19,\"output_tokens\":1}}}\n\n",
        "event: content_block_delta\ndata: {\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n",
        "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":3}}\n\n",
        "event: message_stop\ndata: {}\n\n",
    );
    let openai_sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":19,\"completion_tokens\":3}}\n\n",
        "data: [DONE]\n\n",
    );
    for (is_anthropic, path, sse) in [
        (true, "/v1/messages", anthropic_sse),
        (false, "/chat/completions", openai_sse),
    ] {
        let router = Router::new()
            .route(
                path,
                post(move || async move { ([(CONTENT_TYPE, "text/event-stream")], sse) }),
            )
            .route(
                "/v1/messages/count_tokens",
                post(|| async { axum::Json(serde_json::json!({"input_tokens": 19})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = ProviderConfig::new(
            "test-key",
            "test-model",
            format!("http://{}", listener.local_addr().unwrap()),
        );
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let provider: Arc<dyn LlmProvider> = if is_anthropic {
            Arc::new(AnthropicProvider::from_config(config))
        } else {
            Arc::new(OpenAiProvider::from_config(config))
        };
        let storage = Arc::new(MockStorage::new());
        let (state, session_id) = make_state_with_provider_and_root(provider, storage, None).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            TurnInput::from("Hi"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .unwrap();
        server.abort();

        let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
        let turn = state.storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
        assert_eq!(turn.assistant_response.as_deref(), Some("Hello"), "{path}");
        assert_eq!(
            (turn.input_tokens, turn.output_tokens),
            (Some(19), Some(3)),
            "{path}"
        );
        assert!(
            std::iter::from_fn(|| rx.try_recv().ok()).any(|event| matches!(
                event,
                ServerEvent::TurnComplete {
                    input_tokens: Some(19),
                    output_tokens: Some(3),
                    ..
                }
            )),
            "{path} must publish the stored counts on turn completion"
        );
    }
}

// -----------------------------------------------------------------------
// TurnComplete usage field tests
// -----------------------------------------------------------------------

/// When subscribed to context channel, TurnComplete includes token usage.
#[tokio::test]
async fn turn_complete_includes_usage_when_context_subscribed() {
    use swage_core::TokenUsage;

    let chunks = vec![
        StreamChunk::Delta {
            content: "Hi".to_string(),
        },
        StreamChunk::Usage(TokenUsage::new(100, 50)),
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_session(chunks).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    // force_on = true means all channels are subscribed.
    process_turn(
        &state,
        session_id,
        None,
        "Hello".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }

    let complete = events
        .iter()
        .find(|e| matches!(e, ServerEvent::TurnComplete { .. }))
        .expect("expected TurnComplete event");

    match complete {
        ServerEvent::TurnComplete {
            input_tokens,
            output_tokens,
            ..
        } => {
            assert_eq!(*input_tokens, Some(100), "input_tokens should be populated");
            assert_eq!(
                *output_tokens,
                Some(50),
                "output_tokens should be populated"
            );
        }
        other => panic!("expected TurnComplete, got: {other:?}"),
    }
}

// -----------------------------------------------------------------------
// Output schema wiring tests
// -----------------------------------------------------------------------

/// When the config has an output schema and the provider returns valid JSON,
/// TurnComplete carries structured_output and the turn record is persisted.
#[tokio::test]
async fn turn_complete_carries_structured_output_when_schema_passes() {
    let _guard = SwageHomeGuard::isolate();
    use swage_config::OutputConfig;
    use swage_core::FinishReason;

    let chunks = vec![
        StreamChunk::Delta {
            content: r#"{"result":"ok"}"#.to_string(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ];

    // Build a config with an output schema requiring {"result": <string>}.
    let schema = serde_json::json!({
        "type": "object",
        "properties": { "result": { "type": "string" } },
        "required": ["result"]
    });
    let config = swage_config::ResolvedConfig {
        output: OutputConfig {
            schema: Some(schema),
            max_retries: 1,
        },
        ..Default::default()
    };

    let (state, session_id) = make_state_with_config(chunks, config).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        "give me json".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let complete = events
        .iter()
        .find(|e| matches!(e, ServerEvent::TurnComplete { .. }))
        .expect("expected TurnComplete");

    match complete {
        ServerEvent::TurnComplete {
            structured_output, ..
        } => {
            assert!(
                structured_output.is_some(),
                "TurnComplete should carry structured_output when schema passes"
            );
            assert_eq!(structured_output.as_ref().unwrap()["result"], "ok");
        }
        other => panic!("expected TurnComplete, got: {other:?}"),
    }
}

/// A turn that fails on a provider's error is never read as failed without
/// why: its reason, in the words the person is shown, is kept before its
/// state says failed.
#[tokio::test]
async fn a_turn_read_as_failed_already_carries_its_reason() {
    let _guard = SwageHomeGuard::isolate();
    let chunks = vec![StreamChunk::Error {
        message: "403 Forbidden".into(),
    }];
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_config_and_storage(
        chunks,
        with_mock_provider_entries(swage_config::ResolvedConfig::default()),
        Arc::clone(&storage),
    )
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "hello".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(false))),
        None,
    )
    .await
    .unwrap();
    let shown = std::iter::from_fn(|| rx.try_recv().ok())
        .find_map(|event| match event {
            ServerEvent::TurnFailed { code, message, .. } if code == "agent_error" => Some(message),
            _ => None,
        })
        .expect("the person is told why the turn failed");

    let settled = storage.terminal_writes();
    assert_eq!(settled.len(), 1, "{settled:?}");
    assert_eq!(settled[0].state, TurnState::Failed);
    assert_eq!(settled[0].failure_message.as_deref(), Some(shown.as_str()));
    assert!(shown.contains("403 Forbidden"), "{shown}");
}

/// A consumer can read structured output from storage as soon as it receives
/// TurnComplete; the event must not outrun the durable projection.
#[tokio::test]
async fn structured_output_is_persisted_before_turn_complete() {
    let _guard = SwageHomeGuard::isolate();
    use swage_config::OutputConfig;
    use swage_core::FinishReason;
    use swage_storage::store::TurnStore;

    let chunks = vec![
        StreamChunk::Delta {
            content: r#"{"x":42}"#.to_string(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ];

    let schema = serde_json::json!({
        "type": "object",
        "properties": { "x": { "type": "integer" } },
        "required": ["x"]
    });
    let config = swage_config::ResolvedConfig {
        output: OutputConfig {
            schema: Some(schema),
            max_retries: 1,
        },
        ..Default::default()
    };

    let storage = Arc::new(MockStorage::new());
    storage.pause_structured_output_writes();
    let (state, session_id) =
        make_state_with_config_and_storage(chunks, config, Arc::clone(&storage)).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    let state_for_turn = state.clone();
    let turn = tokio::spawn(async move {
        process_turn(
            &state_for_turn,
            session_id,
            None,
            "give me x".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(false))),
            None,
        )
        .await
    });

    storage.wait_for_structured_output_write().await;
    assert!(
        storage.terminal_writes().is_empty(),
        "the turn read as settled before its structured output was kept"
    );
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(event, ServerEvent::TurnComplete { .. }),
            "TurnComplete became observable before structured-output persistence completed"
        );
    }
    storage.release_structured_output_write();

    loop {
        if matches!(rx.recv().await, Some(ServerEvent::TurnComplete { .. })) {
            break;
        }
    }

    // Look up the turn in storage and verify structured_output was persisted.
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = TurnStore::list_turns_by_thread(&*state.storage, thread_id)
        .await
        .unwrap();
    assert_eq!(turns.len(), 1);
    assert!(
        turns[0].structured_output.is_some(),
        "turn record should have structured_output persisted"
    );
    assert_eq!(turns[0].structured_output.as_ref().unwrap()["x"], 42);
    let completed = storage.terminal_writes();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0].state, TurnState::Completed);
    assert_eq!(
        completed[0].structured_output, turns[0].structured_output,
        "a turn read as completed carries its structured output"
    );
    turn.await
        .expect("turn task should not panic")
        .expect("turn should complete");
}

/// When NOT subscribed to context channel, TurnComplete omits usage fields.
#[tokio::test]
async fn turn_complete_omits_usage_when_not_subscribed() {
    use swage_core::TokenUsage;

    let chunks = vec![
        StreamChunk::Delta {
            content: "Hi".to_string(),
        },
        StreamChunk::Usage(TokenUsage::new(100, 50)),
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_session(chunks).await;
    let (tx, mut rx) = mpsc::unbounded_channel();

    // force_on = false, no subscriptions.
    process_turn(
        &state,
        session_id,
        None,
        "Hello".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(false))),
        None,
    )
    .await
    .expect("turn should complete");

    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }

    let complete = events
        .iter()
        .find(|e| matches!(e, ServerEvent::TurnComplete { .. }))
        .expect("expected TurnComplete event");

    match complete {
        ServerEvent::TurnComplete {
            input_tokens,
            output_tokens,
            cost_microcents,
            ..
        } => {
            assert_eq!(
                *input_tokens, None,
                "input_tokens should be None when unsubscribed"
            );
            assert_eq!(
                *output_tokens, None,
                "output_tokens should be None when unsubscribed"
            );
            assert_eq!(
                *cost_microcents, None,
                "cost_microcents should be None when unsubscribed"
            );
        }
        other => panic!("expected TurnComplete, got: {other:?}"),
    }
}

#[tokio::test]
async fn compute_turn_cost_prices_each_attempt_at_its_serving_model() {
    use swage_protocol::client::context::{ProviderAttemptOutcome, ProviderAttemptRecord};
    use swage_protocol::client::runtime_settings::CachedInput;
    use swage_protocol::provider::TokenUsage;

    let mut pricing = swage_config::PricingConfig::default();
    pricing.models.insert(
        "requested-model".into(),
        swage_config::model::ModelPricing {
            input_price_per_mtok: 10_000_000,
            output_price_per_mtok: 20_000_000,
            ..Default::default()
        },
    );
    pricing.models.insert(
        "serving-model".into(),
        swage_config::model::ModelPricing {
            input_price_per_mtok: 1_000_000,
            output_price_per_mtok: 2_000_000,
            ..Default::default()
        },
    );
    let attempt = ProviderAttemptRecord {
        id: "attempt-1".into(),
        round: 1,
        attempt: 1,
        provider: "openai".into(),
        provider_id: Some("openai".into()),
        model_id: "serving-model".into(),
        contributed_output: true,
        contributed_reply: false,
        reply_undecided: false,
        route_id: "direct".into(),
        destination: None,
        request: None,
        started_at_ms: 0,
        ended_at_ms: Some(10),
        outcome: ProviderAttemptOutcome::Succeeded,
        usage: Some(TokenUsage::new(1_000_000, 500_000)),
        error: None,
    };
    let report_json = serde_json::json!({
        "provider_attempts": [attempt],
    });

    let cost = super::compute_turn_cost(
        uuid::Uuid::new_v4(),
        &report_json,
        &pricing,
        Some("requested-model"),
        Some(1_000_000),
        Some(500_000),
        CachedInput::default(),
    )
    .await;
    // 1M input at 1_000_000 + 500k output at 2_000_000 = 2_000_000 microcents
    assert_eq!(cost, Some(2_000_000));

    for missing in [
        serde_json::json!({"usage": null}),
        serde_json::json!({"usage": {"input_tokens": 20}}),
        serde_json::json!({"usage": {"output_tokens": 0}}),
        serde_json::json!({"model_id": "unpriced"}),
        // Cut short after it had reported this much.
        serde_json::json!({"outcome": "failed"}),
        serde_json::json!({"outcome": "interrupted"}),
    ] {
        let mut second = report_json["provider_attempts"][0].clone();
        second
            .as_object_mut()
            .unwrap()
            .extend(missing.as_object().unwrap().clone());
        let mixed = serde_json::json!({"provider_attempts": [attempt, second]});
        assert_eq!(
            super::compute_turn_cost(
                uuid::Uuid::new_v4(),
                &mixed,
                &pricing,
                Some("requested-model"),
                Some(1_000_000),
                Some(500_000),
                CachedInput::default()
            )
            .await,
            None
        );
    }
}

#[tokio::test]
async fn absent_cache_counts_do_not_establish_a_turn_price() {
    let mut pricing = swage_config::PricingConfig::default();
    pricing.models.insert(
        "model".into(),
        swage_config::ModelPricing {
            input_price_per_mtok: 10_000_000,
            cache_read_price_per_mtok: Some(1_000_000),
            cache_write_long_price_per_mtok: Some(20_000_000),
            ..Default::default()
        },
    );
    let cost = async |report: serde_json::Value| {
        super::compute_turn_cost(
            uuid::Uuid::new_v4(),
            &report,
            &pricing,
            Some("model"),
            Some(100),
            Some(0),
            Default::default(),
        )
        .await
    };
    assert_eq!(cost(serde_json::json!({})).await, None);
    let attempt = |usage| {
        serde_json::json!({"provider_attempts": [{
            "model_id":"model",
            "outcome":swage_protocol::client::context::ProviderAttemptOutcome::Succeeded,
            "usage":usage
        }]})
    };
    let usage = swage_core::TokenUsage::new(100, 0);
    assert_eq!(cost(attempt(usage.clone())).await, None);
    assert_eq!(
        cost(attempt(usage.clone().with_cache(Some(0), Some(10), None))).await,
        None
    );
    assert_eq!(
        cost(attempt(usage.with_cache(Some(0), Some(10), Some(0)))).await,
        Some(1000)
    );
}
