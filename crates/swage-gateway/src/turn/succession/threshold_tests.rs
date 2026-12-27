//! A turn whose context is over its threshold runs on a successor: when
//! the pass runs, what it records, and what is left to the runtime's
//! compactor when it cannot.

use std::sync::Arc;
use std::time::Duration;

use swage_core::ChatMessage;
use swage_provider::LlmProvider;
use swage_storage::model::TurnState;
use swage_storage::store::{AuditStore, MessageStore, ThreadStore, TurnStore};
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use super::test_support::{
    SUCCESSOR_SUMMARY, SummarisingCapturingProvider, only_snapshot_records, run_continue_turn,
    seed_history,
};
use crate::subscription::SubscriptionState;
use crate::test_support::{
    MockProvider, MockStorage, make_state_with_config_and_storage,
    make_state_with_provider_and_root, make_state_with_storage, provider_witness_chunks,
};
use crate::turn::{TurnInput, process_turn};

/// Seed enough history to cross the compaction threshold on the next turn.
async fn seed_history_over_threshold(storage: &MockStorage, session_id: Uuid) -> Uuid {
    seed_history(storage, session_id, 101).await
}

#[tokio::test]
async fn continuity_messages_route_summary_produces_succession_instead_of_fallback() {
    use axum::{Json, Router, response::IntoResponse, routing::post};
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let requests = Arc::clone(&captured);
    let app = Router::new().route("/v1/messages", post(move |Json(body): Json<serde_json::Value>| {
        requests.lock().unwrap().push(body.clone());
        async move {
            if body["stream"] == true {
                ([("content-type", "text/event-stream")], concat!(
                    "event: message_start\ndata: {\"message\":{\"id\":\"msg_test\",\"model\":\"reply\",\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
                    "event: content_block_start\ndata: {\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                    "event: content_block_delta\ndata: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Continued.\"}}\n\n",
                    "event: content_block_stop\ndata: {\"index\":0}\n\n",
                    "event: message_delta\ndata: {\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
                    "event: message_stop\ndata: {}\n\n"
                )).into_response()
            } else {
                ([("content-type", "application/json")], include_str!("../../../../swage-provider/tests/fixtures/claude-succession-response.json")).into_response()
            }
        }
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    for priced_summary in [true, false] {
        let storage = Arc::new(MockStorage::new());
        let provider = swage_provider::anthropic::AnthropicProvider::from_config(
            swage_provider::ProviderConfig::new(
                "test-key",
                "claude-sonnet-5-5",
                format!("http://{address}"),
            ),
        );
        let mut config = crate::test_support::sandboxed_turn_config();
        let rate = swage_config::ModelPricing {
            input_price_per_mtok: 1_000_000,
            output_price_per_mtok: 1_000_000,
            ..Default::default()
        };
        config
            .runtime
            .pricing
            .models
            .insert("reply".into(), rate.clone());
        if priced_summary {
            config
                .runtime
                .pricing
                .models
                .insert("claude-sonnet-5-5".into(), rate);
        }
        let (state, session_id) =
            make_state_with_config_and_storage(vec![], config, storage.clone()).await;
        let recording = crate::completion_record::RecordingProvider::new(
            Arc::new(provider),
            state.storage.clone(),
            (*state.secret_manager).clone(),
        );
        *state.runtime_provider.write().unwrap() = Arc::new(
            swage_provider::retry::RetryProvider::new(recording, Default::default()),
        );
        seed_history_over_threshold(&storage, session_id).await;
        run_continue_turn(&state, session_id).await;

        let records = only_snapshot_records(&*storage.db.lock().await);
        assert_eq!(
            records.len(),
            1,
            "one succession without fallback: {records:?}"
        );
        assert_eq!(records[0]["actual_strategy"], "succession", "{records:?}");
        let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
        let turn = storage
            .list_turns_by_thread(thread.id)
            .await
            .unwrap()
            .remove(0);
        assert_eq!(turn.state, TurnState::Completed);
        // The summary consumed 353 input and 304 output, the reply 10 and 2.
        assert_eq!(
            turn.cost_microcents,
            priced_summary.then_some(353 + 304 + 10 + 2)
        );
    }
    server.abort();
    let requests = captured.lock().unwrap();
    assert!(requests.iter().any(|request| request["stream"] != true));
    assert!(requests.iter().any(|request| request["stream"] == true));
}

/// A revision without the succession step runs no succession pass over
/// the threshold, and the turn's record says the step was removed.
#[tokio::test]
async fn a_revision_without_the_succession_step_runs_no_succession() {
    use swage_protocol::client::turn_graph::{RevisionActivation, StepFiller, TurnGraph, TurnSlot};
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    let mut graph = TurnGraph::shipped();
    graph.steps.retain(|step| step.slot != TurnSlot::Succession);
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    let revision = state.turn_graph.propose(graph, None).await.unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{revision:?}"
    );
    seed_history_over_threshold(&storage, session_id).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the turn runs");

    let db = storage.db.lock().await;
    let (report_json, _) = db
        .snapshots
        .values()
        .next()
        .expect("the turn's context snapshot");
    let report: serde_json::Value = serde_json::from_str(report_json).expect("report JSON");
    assert_eq!(report["turn_graph"]["revision"], revision.revision);
    assert_eq!(
        report["turn_graph"]["succession"]["removed"], true,
        "{report}"
    );
    assert!(
        !report["compaction_applied"]
            .as_array()
            .expect("compaction records")
            .iter()
            .any(|record| record["requested_strategy"] == "succession"),
        "no succession pass ran"
    );
}

#[tokio::test]
async fn an_over_threshold_context_runs_on_a_successor_assembled_from_its_elements() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    let thread_id = seed_history_over_threshold(&storage, session_id).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the turn runs on its successor");

    let db = storage.db.lock().await;
    let (report_json, _) = db
        .snapshots
        .values()
        .next()
        .expect("the turn's context snapshot");
    let report: serde_json::Value = serde_json::from_str(report_json).expect("report JSON");
    let records = report["compaction_applied"]
        .as_array()
        .expect("compaction records");
    assert_eq!(
        records.len(),
        1,
        "succession ran once and the agent runtime's compactor stayed idle: {records:?}"
    );
    assert_eq!(records[0]["element"], "history");
    assert_eq!(records[0]["actual_strategy"], "succession");
    // 101 seeded messages plus the turn's own: the older half of 102, up to
    // the person's message the retained half opens on.
    assert_eq!(records[0]["messages_removed"], 52);
    let names: Vec<&str> = report["elements"]
        .as_array()
        .expect("element reports")
        .iter()
        .map(|element| element["name"].as_str().expect("element name"))
        .collect();
    assert!(
        names.contains(&"orientation")
            && names.contains(&"succession")
            && names.contains(&"history"),
        "the successor carries the elements afresh, the summary, and the retained history: {names:?}"
    );
    let succession_position = names.iter().position(|name| *name == "succession");
    let history_position = names.iter().position(|name| *name == "history");
    assert!(
        succession_position < history_position,
        "the summary opens the conversation: {names:?}"
    );
    drop(db);

    // The summary's instruction is the session's recorded variant, drawn by
    // the turn whose pass asked for the summary.
    let turn_id = storage
        .list_turns_by_thread(thread_id)
        .await
        .expect("list turns")
        .last()
        .expect("the turn")
        .id;
    assert_eq!(
        storage
            .conversation_position(thread_id, None, None)
            .await
            .unwrap(),
        swage_protocol::plugin::ConversationPosition {
            prior_assistant_replies: 51,
            prior_compacted_turns: 1,
        },
        "the next turn counts every earlier reply and the recorded compaction"
    );
    let draws = summary_instruction_draws(&storage, session_id).await;
    assert_eq!(draws.len(), 1, "one selection for the session: {draws:?}");
    assert_eq!(draws[0].event_kind, "variant_selected");
    assert_eq!(draws[0].metadata["variant"], "default");
    assert_eq!(draws[0].metadata["turn_id"], turn_id.to_string());
}

async fn summary_instruction_draws(
    storage: &MockStorage,
    session_id: Uuid,
) -> Vec<swage_storage::AuditEvent> {
    storage
        .list_audit_events_by_session(session_id)
        .await
        .expect("list audit events")
        .into_iter()
        .filter(|event| {
            event.entity_id == crate::experimentation::LOCATION_SUCCESSION_SUMMARY_PROMPT
        })
        .collect()
}

#[tokio::test]
async fn a_turn_within_its_room_records_no_summary_instruction_selection() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    seed_history(&storage, session_id, 4).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the turn runs");

    assert!(
        summary_instruction_draws(&storage, session_id)
            .await
            .is_empty(),
        "a session that has asked for no summary holds no selection"
    );
}

#[tokio::test]
async fn token_threshold_triggers_succession_for_a_turn() {
    let storage = Arc::new(MockStorage::new());
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.context.compaction_threshold =
        Some(swage_protocol::client::settings::CompactionThresholdConfig::Tokens(600));
    let (state, session_id) =
        make_state_with_config_and_storage(provider_witness_chunks(), config, Arc::clone(&storage))
            .await;
    *state.runtime_provider.write().unwrap() =
        Arc::new(crate::completion_record::RecordingProvider::new(
            state.active_provider(),
            Arc::clone(&state.storage),
            (*state.secret_manager).clone(),
        ));
    seed_history(&storage, session_id, 90).await;
    // A registered value the summarised history holds is masked in the
    // summary's recorded request as everywhere else in the report.
    let secret = "history message 1";
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Summary record test secret".into(),
            material_kind: "plugin_secret".into(),
            owner_kind: "service".into(),
            backend_kind: "managed".into(),
            scope_kind: "plugin".into(),
            scope_id: Some("summary-record-test".into()),
            metadata: None,
            value: Some(secret.into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn completes after token-triggered succession");
    let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
    let turn_id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
    let summary = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(event) = storage
                .db
                .lock()
                .await
                .audit_events
                .iter()
                .find(|event| {
                    event.event_kind == "completion" && event.metadata["streamed"] == false
                })
                .cloned()
            {
                break event;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("summary should have a completion in the audit record");
    assert_eq!(summary.session_id, Some(session_id));
    assert_eq!(summary.metadata["turn_id"], turn_id.to_string());
    let db = storage.db.lock().await;
    let (report_json, _) = db.snapshots.values().next().expect("context snapshot");
    let report: serde_json::Value = serde_json::from_str(report_json).expect("report JSON");
    assert!(
        report["compaction_applied"]
            .as_array()
            .expect("records")
            .iter()
            .any(|record| { record["actual_strategy"] == "succession" }),
        "token threshold should cause succession: {report}"
    );
    // The summary's own request and what came back are recorded against
    // the turn the succession served.
    let summary_call = report["compaction_applied"]
        .as_array()
        .expect("records")
        .iter()
        .flat_map(|record| record["calls"].as_array().cloned().unwrap_or_default())
        .find(|call| call["stage"] == "summary")
        .expect("the summary call is recorded");
    let request = summary_call["request"].to_string();
    assert!(request.contains("history message 0"), "{request}");
    assert!(request.contains("[REDACTED_SECRET]"), "{request}");
    assert!(summary_call["response"].is_string(), "{summary_call}");
    assert!(!report_json.contains(secret), "{report_json}");
}

#[tokio::test]
async fn a_long_thread_s_successor_is_sized_to_the_threshold_so_the_runtime_stays_idle() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    seed_history(&storage, session_id, 300).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the turn runs on its successor");

    let db = storage.db.lock().await;
    let (report_json, _) = db
        .snapshots
        .values()
        .next()
        .expect("the turn's context snapshot");
    let report: serde_json::Value = serde_json::from_str(report_json).expect("report JSON");
    let records = report["compaction_applied"]
        .as_array()
        .expect("compaction records");
    assert_eq!(
        records.len(),
        1,
        "one succession, no runtime pass over the successor: {records:?}"
    );
    let removed = records[0]["messages_removed"].as_u64().expect("count");
    assert!(
        removed > 151,
        "301 history messages: the midpoint would keep 151, more than the threshold holds; removed {removed}"
    );
    let retained_history = report["elements"]
        .as_array()
        .expect("element reports")
        .iter()
        .find(|element| element["name"] == "history")
        .and_then(|element| element["token_count"].as_u64())
        .expect("the retained history's report");
    assert!(retained_history > 0);
}

#[tokio::test]
async fn a_failed_summariser_leaves_the_runtime_record_beside_the_attempt() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(MockProvider::with_failing_completions(
            provider_witness_chunks(),
        )),
        Arc::clone(&storage),
        None,
    )
    .await;
    seed_history_over_threshold(&storage, session_id).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the turn runs on the runtime's compaction");

    let db = storage.db.lock().await;
    let (report_json, _) = db
        .snapshots
        .values()
        .next()
        .expect("the turn's context snapshot");
    let report: serde_json::Value = serde_json::from_str(report_json).expect("report JSON");
    let records = report["compaction_applied"]
        .as_array()
        .expect("compaction records");
    let strategies: Vec<(&str, &str)> = records
        .iter()
        .map(|record| {
            (
                record["element"].as_str().expect("element"),
                record["actual_strategy"].as_str().expect("strategy"),
            )
        })
        .collect();
    assert_eq!(
        strategies.first(),
        Some(&("history", "none")),
        "the failed attempt is recorded first: {strategies:?}"
    );
    assert!(
        records[0]["failure_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("completions are down")),
        "{records:?}"
    );
    assert_eq!(
        strategies.get(1).map(|(element, _)| *element),
        Some("agent_history"),
        "the runtime's own pass follows: {strategies:?}"
    );
}

#[tokio::test]
async fn a_configured_message_threshold_succeeds_a_short_thread() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    let mut config = state.active_config();
    config.runtime.context.compaction_threshold =
        Some(swage_protocol::client::settings::CompactionThresholdConfig::Messages(6));
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    seed_history(&storage, session_id, 12).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the turn runs on its successor");

    let db = storage.db.lock().await;
    let records = only_snapshot_records(&db);
    assert_eq!(
        records.len(),
        1,
        "thirteen messages are over a threshold of six, far under the default of 100: {records:?}"
    );
    assert_eq!(records[0]["requested_strategy"], "succession");
    assert_eq!(records[0]["actual_strategy"], "succession");
}

#[tokio::test]
async fn the_successor_s_briefing_carries_a_session_variable_from_the_store() {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider::default());
    let root = tempfile::tempdir().expect("config root");
    std::fs::create_dir_all(root.path().join("elements")).expect("elements directory");
    std::fs::write(
        root.path().join("elements/current-work.md"),
        "Project codename: {{codename}}",
    )
    .expect("write the operator's briefing");
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&storage),
        Some(root.path().to_path_buf()),
    )
    .await;
    let mut config = state.active_config();
    // Leave room for the baseline, briefing, summary and retained input.
    // A six-message limit is smaller than that minimum once the clock is present.
    config.runtime.context.compaction_threshold =
        Some(swage_protocol::client::settings::CompactionThresholdConfig::Messages(16));
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    seed_history(&storage, session_id, 32).await;
    storage
        .db
        .lock()
        .await
        .session_variables
        .push(swage_storage::SessionVariable {
            session_id,
            name: "codename".into(),
            value: "HEXAGON-MARIGOLD-77".into(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        });

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the turn runs on its successor");

    let records = only_snapshot_records(&*storage.db.lock().await);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["actual_strategy"], "succession");
    let streamed = provider.streamed.lock().expect("streamed requests");
    let text = streamed[0]
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains(SUCCESSOR_SUMMARY), "the successor: {text}");
    assert!(
        text.contains("Project codename: HEXAGON-MARIGOLD-77"),
        "the operator's briefing, rendered from the variable store: {text}"
    );
    assert!(
        !text.contains("message 0"),
        "the summarised messages are gone, so the value came from the store: {text}"
    );
}

#[tokio::test]
async fn compaction_snapshot_failure_records_reconstruction_gap_through_turn_loop() {
    // With the summariser down, succession cannot run and the agent
    // runtime's own compactor takes the turn — the seam this test watches.
    let storage = Arc::new(MockStorage::new());
    storage.fail_snapshot_writes();
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(MockProvider::with_failing_completions(
            provider_witness_chunks(),
        )),
        Arc::clone(&storage),
        None,
    )
    .await;
    seed_history_over_threshold(&storage, session_id).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("a recorded reconstruction gap should allow the turn to complete");

    let db = storage.db.lock().await;
    assert!(db.audit_events.iter().any(|event| {
        event.event_kind == "turn_record_degraded"
            && event.metadata["record"] == "compaction_snapshot"
    }));
}

#[tokio::test]
async fn a_failed_native_summary_keeps_its_request_model_and_usage_in_the_turn_account() {
    use axum::{Json, Router, routing::post};
    use swage_protocol::client::{
        context::{SuccessionStage, TurnContextResponse},
        turn_graph::SuccessionAccount,
    };
    use swage_provider::{
        ProviderConfig,
        responses::ResponsesProvider,
        retry::{RetryConfig, RetryProvider},
    };
    use tower::ServiceExt;

    let (sent, mut requests) = mpsc::unbounded_channel();
    let endpoint = Router::new().route(
        "/responses",
        post(move |Json(body): Json<serde_json::Value>| {
            let sent = sent.clone();
            async move {
                assert!(body["stream"] != true);
                sent.send(body).unwrap();
                Json(serde_json::json!({
                    "model": "served-snapshot",
                    "status": "failed",
                    "error": {"message": "summary failed upstream"},
                    "usage": {"input_tokens": 37, "output_tokens": 0},
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });

    let storage = Arc::new(MockStorage::new());
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.context.compaction_threshold =
        Some(swage_protocol::client::settings::CompactionThresholdConfig::Tokens(600));
    let (state, session_id) =
        make_state_with_config_and_storage(vec![], config, Arc::clone(&storage)).await;
    let native = ResponsesProvider::from_config(ProviderConfig::keyless("requested", url));
    let recording = crate::completion_record::RecordingProvider::new(
        Arc::new(native),
        Arc::clone(&state.storage),
        (*state.secret_manager).clone(),
    );
    *state.runtime_provider.write().unwrap() = Arc::new(RetryProvider::new(
        recording,
        RetryConfig {
            max_retries: 0,
            ..Default::default()
        },
    ));
    seed_history(&storage, session_id, 90).await;
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();

    let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(turn.state, TurnState::Failed);
    let response = crate::server::build_router(state)
        .oneshot(
            axum::http::Request::builder()
                .uri(format!("/api/turns/{}/context", turn.id))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let report: TurnContextResponse = serde_json::from_slice(&bytes).unwrap();
    let report = report.report;
    let call = report
        .compaction_applied
        .iter()
        .flat_map(|record| &record.calls)
        .find(|call| call.stage == SuccessionStage::Summary)
        .expect("failed summary recorded");
    let first_sent = requests.try_recv().expect("summary request sent");
    assert_eq!(call.request.as_ref().unwrap()["body"], first_sent);
    assert_eq!(call.model, "served-snapshot");
    assert_eq!((call.input_tokens, call.output_tokens), (Some(37), Some(0)));
    assert!(
        call.failure_reason
            .as_ref()
            .unwrap()
            .contains("summary failed upstream")
    );
    assert!(matches!(
        report.turn_graph.unwrap().succession,
        SuccessionAccount::Configured {
            served: None,
            summary_failed: true,
            ..
        },
    ));
}
