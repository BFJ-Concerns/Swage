//! The runtime's summaries as the person, the provider and the turn graph see them.

use std::sync::Arc;
use std::time::Duration;

use swage_core::ChatMessage;
use swage_protocol::client::settings::CompactionThresholdConfig;
use swage_provider::LlmProvider;
use swage_storage::model::TurnState;
use swage_storage::store::{
    AuditStore, ContextSnapshotStore, MessageStore, ThreadStore, TurnStore,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::test_support::{
    SUCCESSOR_SUMMARY, SummarisingCapturingProvider, only_snapshot_records, run_continue_turn,
    seed_history,
};
use crate::state::AppState;
use crate::test_support::{
    MockProvider, MockStorage, make_state_with_config_and_storage,
    make_state_with_provider_and_root, make_state_with_storage, provider_witness_chunks,
};

/// Seed enough history to cross the compaction threshold on the next turn.
async fn seed_history_over_threshold(
    state: &AppState,
    storage: &MockStorage,
    session_id: Uuid,
) -> Uuid {
    let mut config = state.active_config();
    config.runtime.context.compaction_threshold = Some(CompactionThresholdConfig::Messages(32));
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    seed_history(storage, session_id, 101).await
}

#[tokio::test]
async fn assembly_leaves_the_count_and_instruction_selection_to_the_runtime() {
    use swage_context::{element::ContextElement, history::HistoryElement, report::AssemblyOutput};
    use swage_storage::TopicStore;

    let storage = Arc::new(MockStorage::new());
    let (requests, mut pending) = mpsc::unbounded_channel();
    let provider = Arc::new(SummarisingCapturingProvider {
        hold: Some(requests),
        hold_counts: true,
        ..Default::default()
    });
    let (state, session_id) =
        make_state_with_provider_and_root(provider, storage.clone(), None).await;
    let topic_id = storage.general_scope().await.unwrap().id;
    let mut config = state.active_config();
    config.runtime.context.compaction_threshold = Some(CompactionThresholdConfig::Tokens(1));
    config.experimentation.locations.insert(
        crate::experimentation::LOCATION_SUCCESSION_SUMMARY_PROMPT.into(),
        swage_config::model::ExperimentLocationConfig {
            enabled: true,
            forced_variant: Some("unregistered".into()),
        },
    );
    let history = vec![
        ChatMessage::new(swage_core::Role::User, "earlier"),
        ChatMessage::new(swage_core::Role::User, "continue"),
    ];
    let mut assemble = |_: &[Box<dyn ContextElement>]| -> AssemblyOutput {
        panic!("ordinary compaction must not reassemble the turn")
    };
    let output = AssemblyOutput::new_unchecked(history.clone(), Default::default());
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        super::apply_succession(
            super::SuccessionTurn {
                state: &state,
                graph: &state.turn_graph.active(),
                config: &config,
                context: &crate::plugin::slot::slot_context(
                    Some(session_id),
                    "gateway",
                    std::path::Path::new("/work"),
                ),
                topic_id,
                session_id,
                turn_id: Uuid::new_v4(),
                diagnosis_thread: None,
                focus: None,
                variables: &Default::default(),
                tokeniser: &crate::turn::assembly_tokeniser(&config),
                stop: None,
                failures: None,
            },
            vec![Box::new(HistoryElement::new(history))],
            output,
            &mut assemble,
        ),
    )
    .await
    .expect("assembly finishes without a provider response")
    .unwrap();
    assert_eq!(outcome.output.messages.len(), 2);
    assert!(outcome.output.report.compaction_applied.is_empty());
    assert!(pending.try_recv().is_err());
    let step = outcome.compaction_summariser.expect("the captured step");
    let refusal = step.wording().await.unwrap_err();
    assert!(refusal.contains("unregistered"));
}

#[tokio::test]
async fn continuity_messages_route_records_the_summary_and_its_cost() {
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
                // Keep the recorded usage and thinking, with a summary in
                // the form the conversation now asks for.
                let mut response: serde_json::Value = serde_json::from_str(include_str!("../../../../swage-provider/tests/fixtures/claude-succession-response.json")).unwrap();
                response["content"][1]["text"] = serde_json::json!(SUCCESSOR_SUMMARY);
                Json(response).into_response()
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
        seed_history_over_threshold(&state, &storage, session_id).await;
        run_continue_turn(&state, session_id).await;

        let records = only_snapshot_records(&*storage.db.lock().await);
        assert_eq!(records.len(), 1, "one summary: {records:?}");
        assert_eq!(records[0]["actual_strategy"], "succession", "{records:?}");
        assert_eq!(records[0]["calls"][0]["to_conversation_model"], true);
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

#[tokio::test]
async fn removing_the_graph_step_leaves_the_runtime_its_own_summariser() {
    use swage_protocol::client::turn_graph::{RevisionActivation, StepFiller, TurnGraph, TurnSlot};
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(SummarisingCapturingProvider::default()),
        Arc::clone(&storage),
        None,
    )
    .await;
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
    seed_history_over_threshold(&state, &storage, session_id).await;

    run_continue_turn(&state, session_id).await;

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
    assert_eq!(
        report["compaction_applied"][0]["actual_strategy"],
        "succession"
    );
    drop(db);
    assert!(
        summary_instruction_draws(&storage, session_id)
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn a_summary_is_counted_once_and_uses_the_sessions_instruction_variant() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(SummarisingCapturingProvider::default()),
        Arc::clone(&storage),
        None,
    )
    .await;
    let thread_id = seed_history_over_threshold(&state, &storage, session_id).await;

    run_continue_turn(&state, session_id).await;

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
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["element"], "history");
    assert_eq!(records[0]["actual_strategy"], "succession");
    assert!(records[0]["messages_removed"].as_u64().unwrap() > 0);
    let calls = records[0]["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["stage"], "summary");
    assert!(calls[0]["duration_ms"].is_u64());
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

#[tokio::test]
async fn the_same_step_writes_each_stretch_and_the_joint_account() {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider::default());
    let (state, session_id) =
        make_state_with_provider_and_root(provider.clone(), storage.clone(), None).await;
    let thread_id = seed_history_over_threshold(&state, &storage, session_id).await;
    run_continue_turn(&state, session_id).await;
    let first = storage.conversation_stretches(thread_id).await.unwrap();
    assert_eq!(first.len(), 1);
    assert!(first[0].account.is_none());

    seed_history(&storage, session_id, 40).await;
    run_continue_turn(&state, session_id).await;
    let stretches = storage.conversation_stretches(thread_id).await.unwrap();
    assert_eq!(stretches.len(), 2);
    assert_eq!(stretches[0].summary, first[0].summary);
    assert_eq!(stretches[1].account.as_deref(), Some(SUCCESSOR_SUMMARY));
    assert_eq!(
        summary_instruction_draws(&storage, session_id).await.len(),
        1
    );
    let events = storage
        .list_audit_events_by_session(session_id)
        .await
        .unwrap();
    for (stretch, expected) in stretches.iter().zip([1, 2]) {
        let visits = events.iter().filter(|event| {
            event.event_kind == "turn_graph_step"
                && event.metadata["turn_id"] == stretch.turn_id.to_string()
                && event.metadata["site"] == "compaction"
                && event.metadata["outcome"] == "completed"
        });
        assert_eq!(visits.count(), expected);
    }
    let asked = provider.asked.lock().unwrap();
    assert_eq!(asked.len(), 3);
    for request in asked.iter() {
        let effort = request.effort.as_ref().expect("the step's effort");
        assert_eq!(effort.requested, swage_core::Effort::Off);
    }
    let text = |index: usize| swage_core::transcript_for_model_context(&asked[index].messages);
    assert!(text(0).contains("history message 99"));
    assert!(!text(1).contains("history message 99"));
    assert_eq!(text(2).matches(SUCCESSOR_SUMMARY).count(), 2);
    assert!(!text(2).contains("history message"));
}

/// What was asked for a summary and an account under each wording can be
/// told apart afterwards, from the turn's own record.
#[tokio::test]
async fn a_compaction_records_the_words_it_was_made_with() {
    let mut asked = Vec::new();
    for (forced, wording) in [
        (None, "summary-and-account"),
        (Some("single-summary"), "single-summary"),
    ] {
        let storage = Arc::new(MockStorage::new());
        let provider = Arc::new(SummarisingCapturingProvider::default());
        let (state, session_id) =
            make_state_with_provider_and_root(provider.clone(), storage.clone(), None).await;
        let mut config = state.active_config();
        if let Some(variant) = forced {
            config.experimentation.locations.insert(
                crate::experimentation::LOCATION_SUCCESSION_SUMMARY_PROMPT.into(),
                swage_config::model::ExperimentLocationConfig {
                    enabled: true,
                    forced_variant: Some(variant.into()),
                },
            );
        }
        state.replace_runtime(
            config,
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
        );
        let thread_id = seed_history_over_threshold(&state, &storage, session_id).await;
        run_continue_turn(&state, session_id).await;
        seed_history(&storage, session_id, 40).await;
        run_continue_turn(&state, session_id).await;

        let turns = storage.list_turns_by_thread(thread_id).await.unwrap();
        assert_eq!(turns.len(), 2);
        for turn in turns {
            let db = storage.db.lock().await;
            let (report, _) = db.snapshots.get(&turn.id).expect("the turn's report");
            let report: serde_json::Value = serde_json::from_str(report).unwrap();
            assert_eq!(report["compaction_applied"][0]["wording"], wording);
        }
        let requests = provider.asked.lock().unwrap();
        asked.push(
            requests
                .iter()
                .map(|request| request.messages[0].text_content())
                .collect::<Vec<_>>(),
        );
    }
    let [new, old] = asked.as_slice() else {
        unreachable!()
    };
    assert_ne!(new[0], old[0]);
    assert_ne!(
        new[1], new[2],
        "a summary and an account are asked for apart"
    );
    assert_eq!(old[1], old[2], "one instruction served both");
}

/// A compacted conversation whose work then keeps failing opens with both
/// what was saved of it and the review of the failures, each by a name of
/// its own, and the review's notes are written with what was saved in view.
#[tokio::test]
async fn a_review_of_failures_stands_apart_from_the_conversations_summary() {
    use swage_context::succession::wording::{EARLIER_HEADING, REVIEW_HEADING};
    const SAVED: &str = "Details: The greenhouse is on the south side.";
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider {
        first_reply: Some(SAVED),
        ..Default::default()
    });
    let (state, session_id) =
        make_state_with_provider_and_root(provider.clone(), storage.clone(), None).await;
    let thread_id = seed_history_over_threshold(&state, &storage, session_id).await;
    run_continue_turn(&state, session_id).await;
    super::degradation_tests::seed_three_failed_reads(&storage, thread_id).await;
    seed_history(&storage, session_id, 8).await;
    let compacted_with = provider.asked.lock().unwrap().len();
    run_continue_turn(&state, session_id).await;

    let asked = provider.asked.lock().unwrap();
    let with_the_summary = asked[compacted_with..]
        .iter()
        .filter(|request| {
            request
                .messages
                .iter()
                .any(|m| m.text_content().contains(SAVED))
        })
        .count();
    assert_eq!(with_the_summary, 1, "the notes' writer alone is given it");

    let streamed = provider.streamed.lock().unwrap();
    let messages = &streamed.last().unwrap().messages;
    let section = |heading: &str| {
        assert!(!heading.trim().is_empty());
        messages
            .iter()
            .filter(|m| m.role() == swage_core::Role::System)
            .map(|m| m.text_content())
            .find(|text| text.contains(heading))
            .unwrap_or_else(|| panic!("missing {heading} in {messages:?}"))
    };
    let history = section(EARLIER_HEADING);
    let review = section(REVIEW_HEADING);
    assert_ne!(history, review);
    assert_eq!(history.matches(SAVED).count(), 1);
    assert!(!review.contains(SAVED));
    assert_eq!(
        review.matches(SUCCESSOR_SUMMARY).count(),
        2,
        "the notes and what went wrong"
    );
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
    seed_history(&storage, session_id, 101).await;

    run_continue_turn(&state, session_id).await;

    assert!(only_snapshot_records(&*storage.db.lock().await).is_empty());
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
    config.runtime.context.compaction_threshold = Some(CompactionThresholdConfig::Tokens(4_000));
    let (state, session_id) =
        make_state_with_config_and_storage(provider_witness_chunks(), config, Arc::clone(&storage))
            .await;
    *state.runtime_provider.write().unwrap() =
        Arc::new(crate::completion_record::RecordingProvider::new(
            Arc::new(
                MockProvider::new(provider_witness_chunks())
                    .with_completion_text(SUCCESSOR_SUMMARY),
            ),
            Arc::clone(&state.storage),
            (*state.secret_manager).clone(),
        ));
    seed_history(&storage, session_id, 600).await;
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
    run_continue_turn(&state, session_id).await;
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
async fn an_unflagged_refusal_is_recorded_and_the_original_messages_stay() {
    let storage = Arc::new(MockStorage::new());
    let refusal = "I can't write the account from here.";
    let provider = Arc::new(SummarisingCapturingProvider {
        reply: Some(refusal),
        ..Default::default()
    });
    let (state, session_id) =
        make_state_with_provider_and_root(provider.clone(), storage.clone(), None).await;
    let thread = seed_history_over_threshold(&state, &storage, session_id).await;
    run_continue_turn(&state, session_id).await;

    assert!(
        storage
            .conversation_stretches(thread)
            .await
            .unwrap()
            .is_empty()
    );
    let records = only_snapshot_records(&*storage.db.lock().await);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["messages_removed"], 0);
    assert!(records[0]["failure_reason"].is_string());
    let call = &records[0]["calls"][0];
    assert_eq!(call["response"], refusal);
    assert!(call["failure_reason"].is_string());
    let sent =
        swage_core::transcript_for_model_context(&provider.streamed.lock().unwrap()[0].messages);
    assert!(sent.contains("history message 0") && sent.contains("history message 100"));
    assert!(!sent.contains(refusal));
}

#[tokio::test]
async fn a_failed_summary_is_recorded_once() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(MockProvider::with_failing_completions(
            provider_witness_chunks(),
        )),
        Arc::clone(&storage),
        None,
    )
    .await;
    seed_history_over_threshold(&state, &storage, session_id).await;

    run_continue_turn(&state, session_id).await;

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
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["element"], "history");
    assert_ne!(records[0]["actual_strategy"], "succession");
    assert_eq!(records[0]["calls"].as_array().unwrap().len(), 1);
    assert!(
        records[0]["failure_reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("completions are down")),
        "{records:?}"
    );
}

#[tokio::test]
async fn a_message_threshold_keeps_the_pending_request_and_rendered_briefing() {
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
    config.runtime.context.compaction_threshold = Some(CompactionThresholdConfig::Messages(16));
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

    run_continue_turn(&state, session_id).await;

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
    let pending = streamed[0].messages.last().unwrap();
    assert!(pending.is_from_person());
    assert_eq!(pending.text_content().lines().next(), Some("continue"));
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
    let storage = Arc::new(MockStorage::new());
    storage.fail_snapshot_writes();
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(SummarisingCapturingProvider::default()),
        Arc::clone(&storage),
        None,
    )
    .await;
    seed_history_over_threshold(&state, &storage, session_id).await;

    run_continue_turn(&state, session_id).await;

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
                if body["stream"] == true {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        Json(serde_json::json!({
                            "error": {"message": "reply unavailable"}
                        })),
                    );
                }
                sent.send(body).unwrap();
                (
                    axum::http::StatusCode::OK,
                    Json(serde_json::json!({
                        "model": "served-snapshot",
                        "status": "failed",
                        "error": {"message": "summary failed upstream"},
                        "usage": {"input_tokens": 37, "output_tokens": 0},
                    })),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });

    let storage = Arc::new(MockStorage::new());
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.context.compaction_threshold = Some(CompactionThresholdConfig::Tokens(4_000));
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
    seed_history(&storage, session_id, 600).await;
    run_continue_turn(&state, session_id).await;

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
