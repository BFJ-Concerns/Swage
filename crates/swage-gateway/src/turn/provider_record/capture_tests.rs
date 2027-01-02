use std::sync::Arc;

use swage_agent::fixtures::TraceRecorder;
use swage_core::{FinishReason, Role, StreamChunk};
use swage_provider::LlmProvider;
use swage_storage::model::{NewTurn, TurnState};
use swage_storage::store::ContextSnapshotStore;
use swage_tool::session_policy::TurnAttendance;
use tokio::sync::{Mutex, mpsc};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    HeldStore, MockStorage, MultiRoundMockProvider, Started, make_state_with_session,
    make_state_with_storage, provider_witness_chunks, save_login, snapshot_turn,
};
use crate::turn::ServerEvent;
use crate::turn::live_turn::unwatched;
use crate::turn::{
    TurnInput, delegation_snapshot_recorder_for_state, process_turn,
    process_turn_with_existing_turn,
};

#[test]
fn provider_response_witness_is_appended_without_content_fields() {
    let mut report = TurnReport::new(serde_json::json!({}));
    append_provider_visible_response(
        &mut report,
        2,
        swage_core::ProviderResponseWitness {
            http_status: 200,
            request_id: Some("req-123".into()),
            model: None,
            terminal_event: Some("message_stop".into()),
            stop_reason: Some("end_turn".into()),
            usage: Some(swage_core::TokenUsage::new(9, 0)),
            content_blocks: vec![swage_core::ProviderContentBlockWitness {
                block_type: "thinking".into(),
                count: 1,
                bytes: 42,
            }],
        },
    );

    let response = &report.value()["provider_visible"]["responses"][0];
    assert_eq!(response["round"], 2);
    assert_eq!(response["witness"]["request_id"], "req-123");
    assert_eq!(response["witness"]["content_blocks"][0]["bytes"], 42);
    assert!(response["witness"].get("content").is_none());
    assert!(response["witness"].get("thinking").is_none());
}

#[tokio::test]
async fn ordinary_and_delegated_snapshot_paths_record_provider_events_identically() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let ordinary_turn_id = Uuid::new_v4();
    let delegated_turn_id = snapshot_turn(&state, session_id).await;
    let mut ordinary_report = TurnReport::new(serde_json::json!({"assembly": "same input"}));
    let delegated_report = serde_json::json!({"assembly": "same input"});

    let witness = swage_core::ProviderResponseWitness {
        http_status: 200,
        request_id: Some("request-3".into()),
        model: None,
        terminal_event: Some("message_stop".into()),
        stop_reason: Some("end_turn".into()),
        usage: Some(swage_core::TokenUsage::new(11, 7)),
        content_blocks: vec![swage_core::ProviderContentBlockWitness {
            block_type: "text".into(),
            count: 1,
            bytes: 7,
        }],
    };
    let expected_provider_visible = serde_json::json!({
        "requests": [{
            "round": 3,
            "request": {"messages": ["same request"]},
        }],
        "responses": [{
            "round": 3,
            "witness": witness,
        }],
        "reasoning": [{
            "round": 3,
            "content": "same reasoning",
            "details": {"source": "provider"},
        }],
    });

    for event in [
        AgentEvent::ProviderRequestPrepared {
            turn_id: ordinary_turn_id,
            round: 3,
            at: chrono::Utc::now(),
            request: serde_json::json!({"messages": ["same request"]}),
        },
        AgentEvent::ProviderResponseCaptured {
            turn_id: ordinary_turn_id,
            round: 3,
            witness: witness.clone(),
        },
        AgentEvent::ProviderReasoningCaptured {
            turn_id: ordinary_turn_id,
            round: 3,
            content: "same reasoning".into(),
            details: Some(serde_json::json!({"source": "provider"})),
        },
    ] {
        apply_provider_snapshot_event(
            &state,
            &mut ordinary_report,
            event,
            ProviderSnapshotCapturePath::Ordinary,
        )
        .await;
    }

    storage
        .store_snapshot(delegated_turn_id, &delegated_report.to_string())
        .await
        .expect("seed delegated snapshot");
    let recorder = delegation_snapshot_recorder_for_state(state.clone(), unwatched(&state));
    for event in [
        AgentEvent::ProviderRequestPrepared {
            turn_id: delegated_turn_id,
            round: 3,
            at: chrono::Utc::now(),
            request: serde_json::json!({"messages": ["same request"]}),
        },
        AgentEvent::ProviderResponseCaptured {
            turn_id: delegated_turn_id,
            round: 3,
            witness,
        },
        AgentEvent::ProviderReasoningCaptured {
            turn_id: delegated_turn_id,
            round: 3,
            content: "same reasoning".into(),
            details: Some(serde_json::json!({"source": "provider"})),
        },
    ] {
        recorder
            .record_event(session_id, event)
            .await
            .expect("record delegated provider event");
    }
    recorder.child_settled(session_id, delegated_turn_id).await;
    let delegated_report: serde_json::Value = serde_json::from_str(
        &storage
            .get_snapshot(delegated_turn_id)
            .await
            .expect("read delegated snapshot")
            .expect("delegated snapshot"),
    )
    .expect("delegated snapshot JSON");

    assert_eq!(
        ordinary_report.value()["provider_visible"],
        expected_provider_visible
    );
    assert_eq!(
        delegated_report["provider_visible"],
        expected_provider_visible
    );
}

/// Provider stop reasons and succession call texts are masked of registered
/// secret values, and left out when the secrets cannot be read.
#[tokio::test]
async fn provider_reply_texts_are_masked_or_left_out() {
    use swage_protocol::client::context::{
        AssemblyReport, CompactionRecord, SuccessionCall, SuccessionStage,
    };

    let storage = Arc::new(MockStorage::new());
    let (state, _session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let secret = "sk-stop-reason-secret";
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Stop reason test secret".into(),
            material_kind: "plugin_secret".into(),
            owner_kind: "service".into(),
            backend_kind: "managed".into(),
            scope_kind: "plugin".into(),
            scope_id: Some("stop-reason-test".into()),
            metadata: None,
            value: Some(secret.into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    let witness_event = || AgentEvent::ProviderResponseCaptured {
        turn_id: Uuid::new_v4(),
        round: 1,
        witness: swage_core::ProviderResponseWitness {
            http_status: 200,
            model: Some(format!("served-{secret}")),
            stop_reason: Some(format!("blocked because of {secret}")),
            ..Default::default()
        },
    };
    let report = || {
        let mut report = AssemblyReport::default();
        report.compaction_applied.push(CompactionRecord {
            element: "history".into(),
            requested_strategy: "succession".into(),
            actual_strategy: "none".into(),
            messages_removed: 0,
            tokens_before: 0,
            tokens_after: 0,
            source_message_range: None,
            budget: None,
            failure_reason: None,
            focus: None,
            calls: vec![SuccessionCall {
                stage: SuccessionStage::Reader,
                model: "m".into(),
                input_tokens: Some(0),
                output_tokens: Some(0),
                cost: None,
                report: Some(format!("reader {secret}")),
                failure_reason: Some("filtered".into()),
                request: Some(serde_json::json!({ "messages": [{ "content": secret }] })),
                response: Some(format!("echo {secret}")),
                provider_stop_reason: Some(format!("blocked because of {secret}")),
                duration_ms: None,
            }],
            diagnosis: Some(swage_protocol::client::context::DiagnosisRecord {
                signal: "retry".into(),
                walls: vec![],
                notes: Some(format!("notes {secret}")),
                synthesis: Some(format!("synthesis {secret}")),
                reused_from_turn: None,
            }),
            duration_ms: None,
        });
        report
    };

    let mut masked = report();
    redact_report_texts(&state, &mut masked).await;
    let call = &masked.compaction_applied[0].calls[0];
    assert_eq!(
        call.provider_stop_reason.as_deref(),
        Some("blocked because of [REDACTED_SECRET]")
    );
    assert_eq!(call.report.as_deref(), Some("reader [REDACTED_SECRET]"));
    let diagnosis = masked.compaction_applied[0].diagnosis.as_ref().unwrap();
    assert_eq!(diagnosis.notes.as_deref(), Some("notes [REDACTED_SECRET]"));
    assert_eq!(
        diagnosis.synthesis.as_deref(),
        Some("synthesis [REDACTED_SECRET]")
    );
    assert!(!serde_json::to_string(&masked).unwrap().contains(secret));

    let mut visible = TurnReport::new(serde_json::json!({}));
    apply_provider_snapshot_event(
        &state,
        &mut visible,
        witness_event(),
        ProviderSnapshotCapturePath::Ordinary,
    )
    .await;
    assert_eq!(
        visible.value()["provider_visible"]["responses"][0]["witness"]["model"],
        "served-[REDACTED_SECRET]"
    );
    assert_eq!(
        visible.value()["provider_visible"]["responses"][0]["witness"]["stop_reason"],
        "blocked because of [REDACTED_SECRET]"
    );

    storage.fail_secret_reads();
    let mut visible = TurnReport::new(serde_json::json!({}));
    apply_provider_snapshot_event(
        &state,
        &mut visible,
        witness_event(),
        ProviderSnapshotCapturePath::Ordinary,
    )
    .await;
    assert!(visible.value()["provider_visible"]["responses"][0]["witness"]["model"].is_null());
    assert!(
        visible.value()["provider_visible"]["responses"][0]["witness"]["stop_reason"].is_null()
    );
    assert_eq!(
        visible.value()["provider_visible"]["capture_errors"][0]["kind"],
        "secret_redaction_unavailable"
    );

    let mut omitted = report();
    redact_report_texts(&state, &mut omitted).await;
    let call = &omitted.compaction_applied[0].calls[0];
    assert_eq!(call.provider_stop_reason, None);
    assert_eq!(call.response, None);
    assert_eq!(call.request, None);
    assert!(!serde_json::to_string(&omitted).unwrap().contains(secret));
}

/// The request an attempt was recorded with when it left stays in the record
/// when its settlement cannot be redacted: the failure is named beside it,
/// and the redacted request already held is not replaced with nothing.
#[tokio::test]
async fn a_settlement_that_cannot_be_redacted_keeps_the_request_recorded_when_it_left() {
    use swage_protocol::client::context::{
        ProviderAttemptDestination, ProviderAttemptOutcome, ProviderAttemptRecord,
    };

    let storage = Arc::new(MockStorage::new());
    let (state, _session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let secret = "registered-destination-token";
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Destination token".into(),
            material_kind: "plugin_secret".into(),
            owner_kind: "service".into(),
            backend_kind: "managed".into(),
            scope_kind: "plugin".into(),
            scope_id: Some("destination-test".into()),
            metadata: None,
            value: Some(secret.into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    let turn_id = Uuid::new_v4();
    let mut report = TurnReport::new(serde_json::json!({}));
    let request = serde_json::json!({ "path": "/v1/messages", "body": { "model": "m" } });
    let mut record = ProviderAttemptRecord {
        id: "attempt-1".into(),
        round: 2,
        attempt: 1,
        provider_id: None,
        contributed_output: false,
        contributed_reply: false,
        reply_undecided: false,
        provider: "anthropic".into(),
        model_id: format!("served-{secret}"),
        route_id: "direct".into(),
        destination: Some(ProviderAttemptDestination {
            url: format!("https://proxy.example/v1/messages?key={secret}"),
        }),
        request: Some(request.clone()),
        started_at_ms: 1,
        ended_at_ms: None,
        outcome: ProviderAttemptOutcome::Outstanding,
        usage: None,
        error: None,
    };
    apply_provider_snapshot_event(
        &state,
        &mut report,
        AgentEvent::ProviderAttempt {
            turn_id,
            record: record.clone(),
        },
        ProviderSnapshotCapturePath::Ordinary,
    )
    .await;

    assert_eq!(
        report.value()["provider_attempts"][0]["destination"]["url"],
        "https://proxy.example/v1/messages?key=[REDACTED_SECRET]"
    );
    assert!(!report.value().to_string().contains(secret));

    assert_eq!(
        report.value()["provider_attempts"][0]["model_id"],
        "served-[REDACTED_SECRET]"
    );
    storage.fail_secret_reads();
    record.ended_at_ms = Some(2);
    record.outcome = ProviderAttemptOutcome::Succeeded;
    apply_provider_snapshot_event(
        &state,
        &mut report,
        AgentEvent::ProviderAttempt { turn_id, record },
        ProviderSnapshotCapturePath::Ordinary,
    )
    .await;

    assert_eq!(
        report.value()["provider_visible"]["requests"][0]["request"],
        request
    );
    assert_eq!(
        report.value()["provider_attempts"][0]["model_id"],
        "[REDACTED_SECRET]"
    );
    assert!(!report.value().to_string().contains(secret));
    assert_eq!(report.value()["provider_attempts"][0]["request"], request);
    assert!(report.value()["provider_attempts"][0]["destination"].is_null());
    assert_eq!(
        report.value()["provider_attempts"][0]["outcome"],
        "succeeded"
    );
    assert_eq!(
        report.value()["provider_visible"]["capture_errors"],
        serde_json::json!([{ "round": 2, "kind": "secret_redaction_unavailable" }])
    );
}

#[tokio::test]
async fn ordinary_and_delegated_snapshot_paths_fail_closed_with_their_audit_wording() {
    let recorder = TraceRecorder::default();

    recorder
        .capture(async {
            let storage = Arc::new(MockStorage::new());
            let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
            let ordinary_turn_id = Uuid::new_v4();
            let delegated_turn_id = snapshot_turn(&state, session_id).await;
            let mut ordinary_report =
                TurnReport::new(serde_json::json!({"assembly": "same input"}));
            let delegated_report = serde_json::json!({"assembly": "same input"});
            let expected_provider_visible = serde_json::json!({
                "capture_errors": [{
                    "round": 4,
                    "kind": "secret_redaction_unavailable",
                }],
            });

            storage
                .store_snapshot(delegated_turn_id, &delegated_report.to_string())
                .await
                .expect("seed delegated snapshot");
            storage.fail_secret_reads();

            apply_provider_snapshot_event(
                &state,
                &mut ordinary_report,
                AgentEvent::ProviderRequestPrepared {
                    turn_id: ordinary_turn_id,
                    round: 4,
                    at: chrono::Utc::now(),
                    request: serde_json::json!({"messages": ["secret request"]}),
                },
                ProviderSnapshotCapturePath::Ordinary,
            )
            .await;
            delegation_snapshot_recorder_for_state(state.clone(), unwatched(&state))
                .record_event(
                    session_id,
                    AgentEvent::ProviderRequestPrepared {
                        turn_id: delegated_turn_id,
                        round: 4,
                        at: chrono::Utc::now(),
                        request: serde_json::json!({"messages": ["secret request"]}),
                    },
                )
                .await
                .expect("record delegated redaction failure");
            let delegated_report: serde_json::Value = serde_json::from_str(
                &storage
                    .get_snapshot(delegated_turn_id)
                    .await
                    .expect("read delegated snapshot")
                    .expect("delegated snapshot"),
            )
            .expect("delegated snapshot JSON");

            assert_eq!(
                ordinary_report.value()["provider_visible"],
                expected_provider_visible
            );
            assert_eq!(
                delegated_report["provider_visible"],
                expected_provider_visible
            );
            assert!(ordinary_report.value()["provider_visible"]["requests"].is_null());
            assert!(delegated_report["provider_visible"]["requests"].is_null());
        })
        .await;

    let messages = recorder.messages();
    assert!(messages.iter().any(|event| {
        event.message()
            == Some(
                "provider-visible request capture omitted because secret redaction was unavailable",
            )
    }));
    assert!(messages.iter().any(|event| {
        event.message() == Some("delegated provider-visible request capture omitted because secret redaction was unavailable")
    }));
}

#[tokio::test]
async fn provider_response_event_persists_witness_through_gateway_turn() {
    let (state, session_id) = make_state_with_session(provider_witness_chunks()).await;
    let (tx, _rx) = mpsc::unbounded_channel();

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
    .expect("turn should complete");

    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = state.storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let snapshot = state
        .storage
        .get_snapshot(turn.id)
        .await
        .unwrap()
        .expect("provider response event should persist a snapshot");
    let snapshot: serde_json::Value = serde_json::from_str(&snapshot).unwrap();
    let response = &snapshot["provider_visible"]["responses"][0];
    assert_eq!(response["round"], 1);
    assert_eq!(response["witness"]["request_id"], "req-123");
}

#[tokio::test]
async fn provider_response_snapshot_failure_records_reconstruction_gap() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_snapshot_writes();
    let (state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    let (tx, _rx) = mpsc::unbounded_channel();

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
    .expect("a recorded reconstruction gap should allow the turn to complete");

    let db = storage.db.lock().await;
    assert!(db.audit_events.iter().any(|event| {
        event.event_kind == "turn_record_degraded"
            && event.metadata["record"] == "provider_response_witness"
    }));
}

#[tokio::test]
async fn existing_placeholder_turn_receives_provider_visible_snapshot() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Async answer".to_string(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_session(chunks).await;
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("session should have a thread");
    let placeholder = state
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Pending,
            user_input: Some("Async hello".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create placeholder turn");
    let (tx, _rx) = mpsc::unbounded_channel();

    process_turn_with_existing_turn(
        &state,
        session_id,
        Some(thread.id),
        "Async hello".to_string(),
        Some(crate::turn_queue::TurnEventReader::new(
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::Recorded(placeholder.id),
        TurnAttendance::Attended,
    )
    .await
    .expect("placeholder turn should complete");

    let turns = state
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("list turns");
    assert_eq!(turns.len(), 1, "existing placeholder must be reused");
    assert_eq!(turns[0].id, placeholder.id);
    assert_eq!(turns[0].state, TurnState::Completed);
    assert_eq!(turns[0].assistant_response.as_deref(), Some("Async answer"));

    let snapshot = state
        .storage
        .get_snapshot(placeholder.id)
        .await
        .expect("get snapshot")
        .expect("provider-visible snapshot should be persisted on placeholder turn");
    let parsed: serde_json::Value =
        serde_json::from_str(&snapshot).expect("snapshot should be valid JSON");
    let provider_request = &parsed["provider_visible"]["requests"][0];
    assert_eq!(provider_request["round"], serde_json::json!(1));
    assert!(
        provider_request["request"]["body"]["messages"].is_array(),
        "provider-visible request should be attached to the reused turn"
    );
}

#[tokio::test]
async fn provider_reasoning_is_persisted_in_context_snapshot_not_visible_response() {
    let chunks = vec![
        StreamChunk::Reasoning {
            content: "private thought".to_string(),
            details: Some(serde_json::json!({"kind": "summary"})),
        },
        StreamChunk::Delta {
            content: "Visible answer".to_string(),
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
        "Hello".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let messages = state
        .storage
        .list_messages_by_thread(threads[0].id)
        .await
        .unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Assistant && message.content == "Visible answer"),
        "visible assistant transcript should contain only visible content"
    );
    assert!(
        messages
            .iter()
            .all(|message| !message.content.contains("private thought")),
        "reasoning side channel must not be persisted as transcript text"
    );

    let turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    let snapshot = state
        .storage
        .get_snapshot(turns[0].id)
        .await
        .expect("get_snapshot should succeed")
        .expect("snapshot should be persisted");
    let parsed: serde_json::Value =
        serde_json::from_str(&snapshot).expect("snapshot should be valid JSON");
    let reasoning = &parsed["provider_visible"]["reasoning"][0];
    assert_eq!(reasoning["round"], serde_json::json!(1));
    assert_eq!(reasoning["content"], "private thought");
    assert_eq!(reasoning["details"]["kind"], "summary");
}

#[tokio::test]
async fn secret_refs_stay_out_of_snapshots_and_persisted_tool_arguments() {
    let secret_value = "host-only-secret";
    let round_2 = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_session(vec![]).await;
    let secret = state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Turn secret".into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some(secret_value.into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    // One that asks first would wait for somebody to say yes.
    let mut config = state.active_config();
    config.permission_preset =
        swage_protocol::client::permission::PermissionPreset::TakesWhatItNeeds;
    state.replace_runtime(
        config,
        Arc::new(MultiRoundMockProvider::new(vec![
            vec![
                StreamChunk::ToolUse {
                    call_id: "secret-call".into(),
                    name: "secret_echo".into(),
                    arguments: serde_json::json!({
                        "secret": secret.reference
                    }),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            round_2.clone(),
        ])) as Arc<dyn LlmProvider>,
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
            crate::turn::test_support::SecretEchoTool,
        ) as Arc<dyn crate::tool::Tool>]),
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Use the governed secret".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turns = state
        .storage
        .list_turns_by_thread(threads[0].id)
        .await
        .unwrap();
    let tool_calls = state
        .storage
        .list_tool_calls_by_turn(turns[0].id)
        .await
        .unwrap();
    let snapshot = state
        .storage
        .get_snapshot(turns[0].id)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(tool_calls.len(), 1);
    assert!(tool_calls[0].arguments.contains("secret://"));
    assert!(!tool_calls[0].arguments.contains(secret_value));
    assert!(!snapshot.contains(secret_value));
}

#[tokio::test]
async fn provider_visible_capture_fails_closed_when_secret_inventory_is_unavailable() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Safe response".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(chunks, Arc::clone(&storage)).await;
    let secret_value = "must-not-reach-context-snapshot";
    state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Snapshot guard".into(),
            material_kind: "provider_secret".into(),
            owner_kind: "provider".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some(secret_value.into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .expect("create managed secret");
    storage.fail_secret_reads();

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        format!("Never persist {secret_value}"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("redaction degradation should not abort the model turn");

    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .expect("list threads")
        .into_iter()
        .next()
        .expect("session should have a thread");
    let turn = state
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("list turns")
        .into_iter()
        .next()
        .expect("turn should exist");
    let snapshot = state
        .storage
        .get_snapshot(turn.id)
        .await
        .expect("get snapshot")
        .expect("safe degradation marker should be persisted");
    let parsed: serde_json::Value =
        serde_json::from_str(&snapshot).expect("snapshot should remain valid JSON");

    assert!(!snapshot.contains(secret_value));
    assert_eq!(
        parsed["provider_visible"]["capture_errors"][0]["kind"],
        "secret_redaction_unavailable"
    );
    assert_eq!(
        parsed["provider_visible"]["capture_errors"][0]["round"],
        serde_json::json!(1)
    );
}

#[tokio::test]
async fn streaming_reasoning_and_usage_deltas_do_not_rewrite_snapshot_or_tokens_per_chunk() {
    let mut chunks = Vec::new();
    for i in 0..100 {
        chunks.push(StreamChunk::Reasoning {
            content: format!("w{i} "),
            details: None,
        });
        chunks.push(StreamChunk::Usage(swage_core::TokenUsage::new(
            if i == 0 { 100 } else { 0 },
            1,
        )));
    }
    chunks.push(StreamChunk::Delta {
        content: "Final answer".into(),
    });
    chunks.push(StreamChunk::Done {
        finish_reason: None,
    });

    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(chunks, Arc::clone(&storage)).await;
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Reason at length",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    assert!(
        storage.snapshot_write_count() <= 6,
        "reasoning deltas must not trigger per-chunk snapshot rewrites (saw {} writes)",
        storage.snapshot_write_count()
    );
    assert!(
        storage.update_tokens_count() <= 2,
        "streaming usage deltas must batch per round instead of committing per chunk (saw {} writes)",
        storage.update_tokens_count()
    );

    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .expect("list threads")
        .into_iter()
        .next()
        .expect("thread");
    let turn = state
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("list turns")
        .into_iter()
        .next()
        .expect("turn");
    assert_eq!(turn.input_tokens, Some(100));
    assert_eq!(turn.output_tokens, Some(100));

    let snapshot = state
        .storage
        .get_snapshot(turn.id)
        .await
        .expect("get snapshot")
        .expect("snapshot exists");
    let parsed: serde_json::Value = serde_json::from_str(&snapshot).expect("valid snapshot JSON");
    let reasoning = parsed["provider_visible"]["reasoning"]
        .as_array()
        .expect("reasoning array");
    assert_eq!(
        reasoning.len(),
        1,
        "same-round plain reasoning deltas should coalesce into one entry"
    );
    let expected: String = (0..100).map(|i| format!("w{i} ")).collect();
    assert_eq!(reasoning[0]["content"], expected);
}

/// Project what `event_tx` was sent of a turn whose runtime has returned.
async fn project_sent_events(
    state: &crate::state::AppState,
    session_id: Uuid,
    turn_id: Uuid,
    event_tx: mpsc::UnboundedSender<AgentEvent>,
    event_rx: mpsc::UnboundedReceiver<AgentEvent>,
) {
    // A listener still owns a sender after the runtime has returned.
    let (views, _) = mpsc::unbounded_channel();
    project_runtime(state, session_id, turn_id, event_rx, views, async {}).await;
    assert!(event_tx.is_closed());
}

/// Project a turn's events, showing `ws_tx` what its views are sent, until
/// `runtime` has returned.
async fn project_runtime(
    state: &crate::state::AppState,
    session_id: Uuid,
    turn_id: Uuid,
    event_rx: mpsc::UnboundedReceiver<AgentEvent>,
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    runtime: impl Future<Output = ()> + Send + 'static,
) -> Option<String> {
    project_run(state, session_id, turn_id, None, event_rx, ws_tx, runtime).await
}

/// The same, where the turn may be a worker's in a workflow run.
async fn project_run(
    state: &crate::state::AppState,
    session_id: Uuid,
    turn_id: Uuid,
    workflow_run_id: Option<Uuid>,
    event_rx: mpsc::UnboundedReceiver<AgentEvent>,
    ws_tx: mpsc::UnboundedSender<ServerEvent>,
    runtime: impl Future<Output = ()> + Send + 'static,
) -> Option<String> {
    let report_json = serde_json::json!({
        "assembly_name": "default",
        "elements": [],
        "total_tokens": 0,
        "compaction_applied": [],
        "warnings": [],
        "errors": [],
        "declared_omissions": [],
        "provider_attempts": [],
        "duration": { "secs": 0, "nanos": 0 }
    });
    let assembly_report: swage_protocol::client::context::AssemblyReport =
        serde_json::from_value(report_json.clone()).expect("assembly report");
    let activity = crate::lifecycle::ActivityTracker::new();
    let pricing = swage_config::PricingConfig::default();
    let wording = crate::turn::TurnFailureWording::new("mock", None);
    let projection = crate::turn::projection::project_agent_events(
        state,
        crate::turn::projection::TurnProjection {
            corrections: None,
            session_id,
            workflow_run_id,
            prepared_turn_id: turn_id,
            report: TurnReport::new(report_json),
            recording: state.record_writes.token(),
            assembly_report: &assembly_report,
            ws_tx: &ws_tx,
            activity_tracker: &activity,
            pricing_config: &pricing,
            model_name: "mock",
            initial_model: None,
            failure_wording: &wording,
            workflow_observer: None,
        },
        event_rx,
        tokio::spawn(runtime),
    );
    let (projected, joined) = tokio::time::timeout(std::time::Duration::from_secs(5), projection)
        .await
        .expect("the projection ends with the runtime");
    joined.unwrap();
    projected.record_integrity_lost
}

/// There need not be another provider request or journal entry for the
/// entire wait. Keep the worker paused until the board's socket gets the
/// signal to read the new receipt, including on the way out of a wait.
#[tokio::test]
async fn a_worker_wait_updates_the_live_board_before_any_more_work() {
    use crate::websocket::{ServerEvent, work_surface::work_surface_signal};
    use swage_core::ApprovalTimeoutPolicy;
    let (state, session_id) = make_state_with_session(vec![]).await;
    let turn_id = snapshot_turn(&state, session_id).await;
    let run = Uuid::new_v4();
    let broadcast = state.broadcast.clone();
    let (tx, rx) = mpsc::unbounded_channel();
    let worker = tokio::spawn(async move {
        let change = async |event| {
            let mut channel = broadcast.subscribe();
            tx.send(event).unwrap();
            loop {
                let event = channel.recv().await.unwrap();
                if let Some(ServerEvent::WorkflowRunUpdated { run_id }) =
                    work_surface_signal(&event)
                {
                    assert_eq!(run_id, run);
                    break;
                }
            }
        };
        let ask = |approval_id| AgentEvent::ApprovalRequired {
            approval_id,
            turn_id,
            agent_id: "editor".into(),
            subject: crate::turn::test_support::tool_question("echo"),
            alternatives: vec![],
            offered: vec![swage_protocol::client::question::AnswerScope::Once],
            tool_name: Some("echo".into()),
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow echo?".into(),
            context: None,
            timeout_at: None,
            timeout_policy: ApprovalTimeoutPolicy::Reject,
        };
        let approval_id = Uuid::new_v4();
        change(ask(approval_id)).await;
        change(AgentEvent::ApprovalConfirmed {
            approval_id,
            decision: swage_agent::approval::ApprovalDecisionValue::Approved,
            reason: None,
        })
        .await;
        let approval_id = Uuid::new_v4();
        change(ask(approval_id)).await;
        change(AgentEvent::ApprovalExpired {
            approval_id,
            timeout_policy: ApprovalTimeoutPolicy::Reject,
        })
        .await;
        let delegate = || AgentEvent::DelegationStarted {
            target_agent_id: "checker".into(),
            task: "Check proofs".into(),
        };
        for success in [true, false] {
            change(delegate()).await;
            change(AgentEvent::DelegationCompleted {
                target_agent_id: "checker".into(),
                success,
                incomplete_reason: None,
            })
            .await;
        }
        // A detached helper returns the call without completing the work.
        change(delegate()).await;
        change(AgentEvent::ToolEnd {
            call_id: "delegate".into(),
            tool_name: "delegate".into(),
            status: "success".into(),
            result: serde_json::json!({}),
            admitted_as: None,
            execution: None,
            duration_ms: None,
        })
        .await;
        42
    });
    let (views, _) = mpsc::unbounded_channel();
    let worker = async { assert_eq!(worker.await.unwrap(), 42) };
    project_run(&state, session_id, turn_id, Some(run), rx, views, worker).await;
}

/// A turn on a real store, with the value its one request holds.
struct Late {
    storage: Arc<swage_storage::SqliteStorage>,
    state: crate::state::AppState,
    session_id: Uuid,
    turn_id: Uuid,
}

impl Late {
    const VALUE: &'static str = "token-given-with-the-answer";

    async fn new() -> Arc<Self> {
        Self::on(swage_storage::SqliteStorage::in_memory().unwrap()).await
    }

    async fn on(storage: swage_storage::SqliteStorage) -> Arc<Self> {
        let storage = Arc::new(storage);
        let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
            vec![],
            Arc::clone(&storage),
            None,
        )
        .await;
        let turn_id = snapshot_turn(&state, session_id).await;
        Arc::new(Self {
            storage,
            state,
            session_id,
            turn_id,
        })
    }

    fn request(&self) -> [AgentEvent; 2] {
        let turn_id = self.turn_id;
        [
            AgentEvent::TurnStarted { turn_id },
            AgentEvent::ProviderRequestPrepared {
                turn_id,
                round: 1,
                at: chrono::Utc::now(),
                request: serde_json::json!({"messages": [Self::VALUE]}),
            },
        ]
    }

    async fn stored(&self) -> String {
        let stored = self.storage.get_snapshot(self.turn_id).await.unwrap();
        stored.unwrap_or_default()
    }

    async fn request_stored(&self) {
        while !self.stored().await.contains(Self::VALUE) {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// The request is on disk, with the value in it, before the value is
    /// known to be a secret.
    async fn register_once_stored(&self) {
        self.request_stored().await;
        swage_storage::SecretStore::registered_secret_values(self.storage.as_ref())
            .keep_given(Self::VALUE);
    }

    async fn assert_masked(&self) {
        let stored = self.stored().await;
        assert!(!stored.contains(Self::VALUE));
        let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
        assert_eq!(
            stored["provider_visible"]["requests"][0]["request"]["messages"][0],
            "[REDACTED_SECRET]"
        );
    }

    async fn project(
        &self,
        event_rx: mpsc::UnboundedReceiver<AgentEvent>,
        views: mpsc::UnboundedSender<ServerEvent>,
        runtime: impl Future<Output = ()> + Send + 'static,
    ) {
        let (session, turn) = (self.session_id, self.turn_id);
        project_runtime(&self.state, session, turn, event_rx, views, runtime).await;
    }
}

fn completed(turn_id: Uuid) -> AgentEvent {
    AgentEvent::TurnCompleted {
        incomplete_reason: None,
        incomplete_account: None,
        turn_id,
        input_tokens: None,
        output_tokens: None,
        cached_input: Default::default(),
        tool_calls_count: 0,
        structured_output: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_registered_until_the_runtime_returns_leaves_the_turns_report() {
    // A runtime can close its channel some time before it returns.
    for closes_early in [false, true] {
        let turn = Late::new().await;
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let runtime = {
            let turn = Arc::clone(&turn);
            async move {
                for event in turn.request() {
                    event_tx.send(event).unwrap();
                }
                let held = if closes_early {
                    drop(event_tx);
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    None
                } else {
                    Some(event_tx)
                };
                turn.register_once_stored().await;
                drop(held);
            }
        };
        let (views, _) = mpsc::unbounded_channel();
        turn.project(event_rx, views, runtime).await;
        turn.assert_masked().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_is_told_a_turn_completed_finds_its_report_masked() {
    let turn = Late::new().await;
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (views, mut shown) = mpsc::unbounded_channel();
    let runtime = {
        let turn = Arc::clone(&turn);
        async move {
            for event in turn.request() {
                event_tx.send(event).unwrap();
            }
            turn.register_once_stored().await;
            event_tx.send(completed(turn.turn_id)).unwrap();
            // The runtime has more to do, so nothing after it has been stored.
            while !matches!(
                shown.recv().await.unwrap(),
                ServerEvent::TurnComplete { .. }
            ) {}
            turn.assert_masked().await;
        }
    };
    turn.project(event_rx, views, runtime).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_last_request_whose_write_failed_is_stored_before_the_turn_is_said_to_be_complete() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let turn_id = snapshot_turn(&state, session_id).await;
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (views, mut shown) = mpsc::unbounded_channel();
    storage.fail_snapshot_writes();
    let runtime = {
        let storage = Arc::clone(&storage);
        async move {
            let send = |event| event_tx.send(event).unwrap();
            send(AgentEvent::TurnStarted { turn_id });
            send(AgentEvent::ProviderRequestPrepared {
                turn_id,
                round: 1,
                at: chrono::Utc::now(),
                request: serde_json::json!({"messages": ["the last"]}),
            });
            while storage.snapshot_write_count() < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            storage.allow_snapshot_writes();
            send(completed(turn_id));
            while !matches!(
                shown.recv().await.unwrap(),
                ServerEvent::TurnComplete { .. }
            ) {}
            let stored = storage.get_snapshot(turn_id).await.unwrap().unwrap();
            let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
            assert_eq!(
                stored["provider_visible"]["requests"][0]["request"]["messages"][0],
                "the last"
            );
        }
    };
    project_runtime(&state, session_id, turn_id, event_rx, views, runtime).await;
}

/// A failing ending or final report write must not escalate to failing the
/// turn, even when audit writes fail alongside it.
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_ending_or_final_report_write_does_not_fail_the_turn() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let turn_id = snapshot_turn(&state, session_id).await;
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (views, mut shown) = mpsc::unbounded_channel();
    let runtime = {
        let storage = Arc::clone(&storage);
        async move {
            event_tx.send(AgentEvent::TurnStarted { turn_id }).unwrap();
            event_tx
                .send(AgentEvent::ProviderRequestPrepared {
                    turn_id,
                    round: 1,
                    at: chrono::Utc::now(),
                    request: serde_json::json!({"messages": ["stored"]}),
                })
                .unwrap();
            // Counting an attempt comes before its being stored.
            while !request_stored(&storage, turn_id).await {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            let stored = storage.snapshot_write_count();
            storage.fail_snapshot_writes();
            storage.fail_audit_writes();
            event_tx.send(completed(turn_id)).unwrap();
            while !matches!(
                shown.recv().await.unwrap(),
                ServerEvent::TurnComplete { .. }
            ) {}
            assert!(storage.snapshot_write_count() > stored, "the ending wrote");
        }
    };
    let lost = project_runtime(&state, session_id, turn_id, event_rx, views, runtime).await;
    assert_eq!(lost, None);
    assert!(request_stored(&storage, turn_id).await);
}

async fn request_stored(storage: &MockStorage, turn_id: Uuid) -> bool {
    let report = storage.get_snapshot(turn_id).await.unwrap();
    report.is_some_and(|report| {
        let report: serde_json::Value = serde_json::from_str(&report).unwrap();
        report["provider_visible"]["requests"][0]["request"]["messages"]
            == serde_json::json!(["stored"])
    })
}

/// The turn has ended in the store and its runtime has returned, with the
/// value saved in between. Swage stops before or after any write the turn still
/// makes: of its last request, its ending, or the last of its report.
#[tokio::test(flavor = "multi_thread")]
async fn a_report_whose_last_write_is_interrupted_is_finished_by_the_next_start() {
    use swage_storage::TurnStore;

    let directory = tempfile::tempdir().unwrap();
    let mut left_to_mask = 0;
    for writes in 0.. {
        let path = directory.path().join(format!("{writes}.db"));
        let turn = Late::on(swage_storage::SqliteStorage::open(&path).unwrap()).await;
        let turn_id = turn.turn_id;
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        for event in turn.request() {
            event_tx.send(event).unwrap();
        }
        let (may_return, told) = tokio::sync::oneshot::channel::<()>();
        let (views, _) = mpsc::unbounded_channel();
        let mut projection = Box::pin(turn.project(event_rx, views, async move {
            told.await.unwrap();
        }));
        tokio::select! {
            () = &mut projection => unreachable!("its runtime has yet to return"),
            () = turn.request_stored() => {}
        }
        turn.storage
            .update_turn_state(turn_id, swage_storage::TurnState::Completed)
            .await
            .unwrap();
        save_login(&turn.state, Late::VALUE).await;

        let mut held = HeldStore::hold(&turn.storage).await;
        event_tx
            .send(AgentEvent::ProviderRequestPrepared {
                turn_id,
                round: 2,
                at: chrono::Utc::now(),
                request: serde_json::json!({"messages": [Late::VALUE, "the last"]}),
            })
            .unwrap();
        event_tx.send(completed(turn_id)).unwrap();
        may_return.send(()).unwrap();
        let finished = held.let_through(writes, &mut projection).await;
        drop(projection);
        drop(held);

        let marked = turn.storage.unfinished_snapshots().await.unwrap() == [turn_id];
        let holds_value = turn.stored().await.contains(Late::VALUE);
        assert!(marked || !holds_value, "stopped after {writes} writes");
        left_to_mask += usize::from(holds_value);

        let storage = Started::on(&path).await.settled().await;
        let ended = storage.get_turn(turn_id).await.unwrap().unwrap().state;
        assert_eq!(ended, swage_storage::TurnState::Completed);
        let next = Late {
            storage,
            state: turn.state.clone(),
            ..*turn
        };
        next.assert_masked().await;
        if finished {
            assert!(!marked);
            assert!(next.stored().await.contains("the last"));
            break;
        }
    }
    assert!(left_to_mask > 0, "no stop came while the value was on disk");
}

/// The value comes after the turn's ending is stored. Then the runtime
/// returns and Swage is stopped, while the store keeps the last request
/// waiting. Nothing of this process is there after its shutdown.
#[tokio::test(flavor = "multi_thread")]
async fn a_shutdown_waits_for_a_report_behind_an_event_still_being_handled() {
    use futures::poll;
    use swage_storage::TurnStore;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("swage.db");
    let turn = Late::on(swage_storage::SqliteStorage::open(&path).unwrap()).await;
    let turn_id = turn.turn_id;
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    for event in turn.request() {
        event_tx.send(event).unwrap();
    }
    let (may_return, told) = tokio::sync::oneshot::channel::<()>();
    let (returning, returned) = tokio::sync::oneshot::channel::<()>();
    let runtime = async move {
        let _gone_with_the_runtime = returning;
        told.await.unwrap();
    };
    let (views, _) = mpsc::unbounded_channel();
    let mut projection = Box::pin(turn.project(event_rx, views, runtime));
    tokio::select! {
        () = &mut projection => unreachable!("its runtime has yet to return"),
        () = turn.request_stored() => {}
    }
    turn.storage
        .update_turn_state(turn_id, swage_storage::TurnState::Completed)
        .await
        .unwrap();

    let held = HeldStore::hold(&turn.storage).await;
    event_tx
        .send(AgentEvent::ProviderRequestPrepared {
            turn_id,
            round: 2,
            at: chrono::Utc::now(),
            request: serde_json::json!({"messages": ["the last"]}),
        })
        .unwrap();
    // It takes the event up, and waits for the store.
    assert!(poll!(projection.as_mut()).is_pending());
    swage_storage::SecretStore::registered_secret_values(turn.storage.as_ref())
        .keep_given(Late::VALUE);
    may_return.send(()).unwrap();
    returned.await.unwrap_err();

    let mut shutdown = Box::pin(crate::shutdown::shutdown_active_turns(&turn.state));
    assert!(poll!(shutdown.as_mut()).is_pending());
    drop(held);
    let mut projected = false;
    loop {
        tokio::select! {
            biased;
            () = &mut shutdown => break,
            () = &mut projection, if !projected => projected = true,
        }
    }
    drop(projection);

    let reopened = swage_storage::SqliteStorage::open(&path).unwrap();
    let stored = reopened.get_snapshot(turn_id).await.unwrap().unwrap();
    assert!(!stored.contains(Late::VALUE));
    assert!(stored.contains("the last"));
    assert!(reopened.unfinished_snapshots().await.unwrap().is_empty());
}

#[tokio::test]
async fn projection_defers_snapshot_writes_across_multiple_reasoning_events() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let turn_id = snapshot_turn(&state, session_id).await;
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    for i in 0..50 {
        event_tx
            .send(AgentEvent::ProviderReasoningCaptured {
                turn_id,
                round: 1,
                content: format!("chunk-{i} "),
                details: None,
            })
            .unwrap();
    }
    event_tx
        .send(AgentEvent::ProviderRoundSettled {
            turn_id,
            round: 1,
            at: chrono::Utc::now(),
            outcome: swage_agent::ProviderRoundOutcome::Responded { tool_calls: 0 },
        })
        .unwrap();
    project_sent_events(&state, session_id, turn_id, event_tx, event_rx).await;

    assert_eq!(
        storage.snapshot_write_count(),
        1,
        "50 reasoning events should flush as a single snapshot write on round settlement"
    );
    let stored = storage.get_snapshot(turn_id).await.unwrap().unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    let reasoning = stored["provider_visible"]["reasoning"]
        .as_array()
        .expect("reasoning array");
    assert_eq!(reasoning.len(), 1);
    let expected: String = (0..50).map(|i| format!("chunk-{i} ")).collect();
    assert_eq!(reasoning[0]["content"], expected);
}

#[tokio::test]
async fn a_helpers_reasoning_is_recorded_by_its_end_without_a_write_for_each_piece() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let turn_id = snapshot_turn(&state, session_id).await;
    let recorder = delegation_snapshot_recorder_for_state(state.clone(), unwatched(&state));
    recorder
        .record(session_id, turn_id, &serde_json::json!({}))
        .await
        .unwrap();
    let before = storage.snapshot_write_count();
    for i in 0..50 {
        let event = AgentEvent::ProviderReasoningCaptured {
            turn_id,
            round: 1,
            content: format!("chunk-{i} "),
            details: None,
        };
        recorder.record_event(session_id, event).await.unwrap();
    }
    recorder.child_settled(session_id, turn_id).await;

    assert_eq!(storage.snapshot_write_count() - before, 1);
    let stored = storage.get_snapshot(turn_id).await.unwrap().unwrap();
    let stored: serde_json::Value = serde_json::from_str(&stored).unwrap();
    let expected: String = (0..50).map(|i| format!("chunk-{i} ")).collect();
    assert_eq!(
        stored["provider_visible"]["reasoning"][0]["content"],
        expected
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_recorded_late_keeps_the_times_it_was_sent_and_answered() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let (state, session_id) =
        crate::test_support::make_state_with_storage_and_root(vec![], storage, None).await;
    let turn_id = snapshot_turn(&state, session_id).await;
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let sent = chrono::DateTime::from_timestamp_millis(1_700_000_000_123).unwrap();
    let answered = sent + chrono::Duration::seconds(7);
    for event in [
        AgentEvent::ProviderRequestPrepared {
            turn_id,
            round: 0,
            at: sent,
            request: serde_json::json!({"messages": []}),
        },
        AgentEvent::ProviderRoundSettled {
            turn_id,
            round: 0,
            at: answered,
            outcome: swage_agent::ProviderRoundOutcome::Responded { tool_calls: 0 },
        },
    ] {
        event_tx.send(event).unwrap();
    }

    project_sent_events(&state, session_id, turn_id, event_tx, event_rx).await;

    let rounds = state.storage.list_provider_rounds_by_turn(turn_id).await;
    let round = &rounds.unwrap()[0];
    assert_eq!(round.started_at, sent);
    assert_eq!(round.completed_at, Some(answered));
}
