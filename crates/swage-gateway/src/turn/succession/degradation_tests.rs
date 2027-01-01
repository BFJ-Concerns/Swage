//! A thread that keeps hitting walls continues on a diagnosed successor:
//! which recorded failures count as walls, when a diagnosis is written
//! afresh or carried again, and when the thread gets its full history back.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_provider::LlmProvider;
use swage_storage::model::{AppendMessage, TurnState};
use swage_storage::store::{MessageStore, ToolCallStore};
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use super::test_support::{
    SUCCESSOR_SUMMARY, SummarisingCapturingProvider, only_snapshot_records, run_continue_turn,
    seed_history,
};
use super::*;
use crate::subscription::SubscriptionState;
use crate::test_support::{
    InMemoryDb, MockProvider, MockStorage, make_state_with_provider_and_root,
    make_state_with_storage, provider_witness_chunks,
};
use crate::turn::{TurnInput, process_turn};

/// A finished earlier turn in `thread_id`, its tool calls recorded with the
/// given status and, when `provider_failed`, a provider round that failed.
/// Returns the turn's id and its tool calls' record ids.
async fn seed_finished_turn(
    storage: &MockStorage,
    thread_id: Uuid,
    state: swage_storage::TurnState,
    calls: &[(&str, serde_json::Value, &str)],
    provider_failed: bool,
) -> (Uuid, Vec<Uuid>) {
    use swage_storage::{ProviderRoundStore, ToolCallStore, TurnStore};
    let turn = storage
        .create_turn(swage_storage::NewTurn {
            thread_id,
            agent_id: "gateway".to_string(),
            state,
            user_input: Some("try again".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("seed an earlier turn");
    let mut call_ids = Vec::new();
    for (position, (tool, arguments, status)) in calls.iter().enumerate() {
        let call = storage
            .create_tool_call(swage_storage::NewToolCall {
                execution: None,
                turn_id: turn.id,
                agent_id: "gateway".to_string(),
                call_id: format!("call-{position}"),
                tool: tool.to_string(),
                arguments: arguments.to_string(),
                result: Some("no such file".to_string()),
                model_result: None,
                status: Some(status.to_string()),
                duration_ms: Some(1),
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                position: position as i32,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .expect("seed a tool call");
        call_ids.push(call.id);
    }
    let outcome = if provider_failed {
        serde_json::json!({"outcome": "failed", "message": "rate limited"})
    } else {
        serde_json::json!({"outcome": "responded", "tool_calls": calls.len()})
    };
    storage
        .open_provider_round(turn.id, 1, chrono::Utc::now(), outcome)
        .await
        .expect("seed a provider round");
    (turn.id, call_ids)
}

#[tokio::test]
async fn rejected_and_interrupted_calls_are_not_walls() {
    let storage = Arc::new(MockStorage::new());
    let (_state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    let thread_id = seed_history(&storage, session_id, 2).await;
    let missing = serde_json::json!({"path": "notes/missing.md"});
    for status in [
        "rejected",
        "interrupted",
        "rejected",
        "interrupted",
        "success",
    ] {
        seed_finished_turn(
            &storage,
            thread_id,
            swage_storage::TurnState::Completed,
            &[
                ("file_read", missing.clone(), status),
                ("file_read", missing.clone(), status),
            ],
            false,
        )
        .await;
    }
    assert_eq!(
        recent_degradation(storage.as_ref(), thread_id)
            .await
            .map(|degradation| degradation.signal),
        None,
        "the user's rejections and the host's interruptions are not the agent stuck"
    );
    seed_finished_turn(
        &storage,
        thread_id,
        swage_storage::TurnState::Completed,
        &[
            ("file_read", missing.clone(), "error"),
            ("file_read", missing.clone(), "error"),
            ("file_read", missing.clone(), "error"),
        ],
        false,
    )
    .await;
    assert_eq!(
        recent_degradation(storage.as_ref(), thread_id)
            .await
            .map(|degradation| degradation.signal),
        Some(WallSignal::RepeatedFailingCall {
            tool: "file_read".to_string(),
            failures: errors(3),
        }),
        "failed executions of the same call are"
    );
}

/// `count` calls that all ran and ended in an error.
pub(super) fn errors(count: usize) -> Failures {
    Failures { count, not_run: 0 }
}

/// The limit on a running turn counts a call Swage refuses, so the replay
/// that explains the failures later counts it too.
#[tokio::test]
async fn calls_swage_refused_count_beside_those_that_failed() {
    let storage = Arc::new(MockStorage::new());
    let (_state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    let thread_id = seed_history(&storage, session_id, 2).await;
    let deploy = serde_json::json!({"command": "deploy"});
    seed_finished_turn(
        &storage,
        thread_id,
        TurnState::Completed,
        &[
            ("shell", deploy.clone(), "blocked"),
            ("shell", deploy.clone(), "rejected"),
            ("shell", deploy.clone(), "refused"),
            ("shell", deploy.clone(), "error"),
        ],
        false,
    )
    .await;
    assert_eq!(
        recent_degradation(storage.as_ref(), thread_id)
            .await
            .map(|degradation| degradation.signal),
        Some(WallSignal::RepeatedFailingCall {
            tool: "shell".to_string(),
            failures: Failures {
                count: 3,
                not_run: 2,
            },
        }),
        "the person's no is the one call of the four that counts nothing"
    );
}

/// A call that worked is a fresh start wherever its turn ended, so no later
/// account says that nothing succeeded between the failures around it.
#[tokio::test]
async fn a_success_in_a_stopped_or_refused_turn_starts_the_count_afresh() {
    for state in [TurnState::Cancelled, TurnState::Refused] {
        let storage = Arc::new(MockStorage::new());
        let (_state, session_id) =
            make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
        let thread_id = seed_history(&storage, session_id, 2).await;
        let check = |status| [("shell", serde_json::json!({"command": "make test"}), status)];
        for (state, status) in [
            (TurnState::Completed, "error"),
            (TurnState::Completed, "error"),
            (state.clone(), "success"),
            (TurnState::Completed, "error"),
        ] {
            seed_finished_turn(&storage, thread_id, state, &check(status), false).await;
        }
        assert_eq!(
            recent_degradation(storage.as_ref(), thread_id)
                .await
                .map(|degradation| degradation.signal),
            None,
            "{state:?}"
        );
    }
}

#[tokio::test]
async fn repairing_tests_keeps_history_until_a_new_loop_starts() {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider::default());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&storage),
        None,
    )
    .await;
    let thread = seed_history(&storage, session_id, 8).await;
    let check = (
        "shell",
        serde_json::json!({"command": "make test"}),
        "error",
    );
    for n in 0..3 {
        seed_finished_turn(
            &storage,
            thread,
            TurnState::Failed,
            &[
                check.clone(),
                (
                    "file_edit",
                    serde_json::json!({"path": format!("test-{n}")}),
                    "success",
                ),
                check.clone(),
            ],
            false,
        )
        .await;
    }
    run_continue_turn(&state, session_id).await;
    assert_eq!(provider.completions.load(Ordering::Relaxed), 0);
    assert!(streamed_text(&provider).contains("history message 0"));

    let (_, ids) = seed_finished_turn(
        &storage,
        thread,
        TurnState::Completed,
        &[
            ("shell", check.1.clone(), "success"),
            check.clone(),
            check.clone(),
            check,
        ],
        false,
    )
    .await;
    let diagnosis = recent_degradation(storage.as_ref(), thread)
        .await
        .expect("a new loop");
    let mut expected: Vec<_> = ids[1..]
        .iter()
        .map(|id| format!("tool_call:{id}"))
        .collect();
    expected.sort();
    assert_eq!(diagnosis.walls, expected);
    assert_eq!(
        diagnosis.signal,
        WallSignal::RepeatedFailingCall {
            tool: "shell".into(),
            failures: errors(3)
        }
    );
}

#[tokio::test]
async fn a_diagnosis_sent_and_saved_after_a_repair_counts_only_later_failures() {
    for repeated in [true, false] {
        let storage = Arc::new(MockStorage::new());
        let provider = Arc::new(SummarisingCapturingProvider::default());
        let (state, session) = make_state_with_provider_and_root(
            Arc::clone(&provider) as Arc<dyn LlmProvider>,
            Arc::clone(&storage),
            None,
        )
        .await;
        let thread = seed_history(&storage, session, 8).await;
        let read = |n, status| {
            (
                "file_read",
                serde_json::json!({"path": format!("private-note-{n}")}),
                status,
            )
        };
        seed_finished_turn(
            &storage,
            thread,
            TurnState::Failed,
            &[read(0, "blocked")],
            false,
        )
        .await;
        let (turn, first) = seed_finished_turn(
            &storage,
            thread,
            TurnState::Completed,
            &[
                read(0, "error"),
                read(0, "success"),
                read(0, "error"),
                read(0, "rejected"),
                read(0, "cancelled"),
                read(0, "interrupted"),
            ],
            false,
        )
        .await;
        // A nested call succeeded, but the read that asked for it failed.
        storage
            .create_tool_call(swage_storage::NewToolCall {
                execution: None,
                turn_id: turn,
                agent_id: "gateway".into(),
                call_id: "nested".into(),
                parent_call_id: Some("call-2".into()),
                tool: "file_stat".into(),
                arguments: "{}".into(),
                result: Some("exists".into()),
                model_result: None,
                status: Some("success".into()),
                duration_ms: Some(1),
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                position: 6,
                display_summary: None,
            })
            .await
            .unwrap();
        let (more, expected) = if repeated {
            (
                vec![read(0, "error"); 2],
                WallSignal::RepeatedFailingCall {
                    tool: "file_read".into(),
                    failures: errors(3),
                },
            )
        } else {
            (
                (1..=4)
                    .map(|n| read(n, if n == 4 { "blocked" } else { "error" }))
                    .collect(),
                WallSignal::RepeatedFailures {
                    // Nothing from before the success, whichever way it ended.
                    failed_calls: Failures {
                        count: 5,
                        not_run: 1,
                    },
                    failed_turns: 0,
                },
            )
        };
        let (_, later) =
            seed_finished_turn(&storage, thread, TurnState::Completed, &more, false).await;
        let mut evidence = vec![format!("tool_call:{}", first[2])];
        evidence.extend(later.iter().map(|id| format!("tool_call:{id}")));
        evidence.sort();
        assert_eq!(
            recent_degradation(storage.as_ref(), thread)
                .await
                .unwrap()
                .signal,
            expected
        );

        run_continue_turn(&state, session).await;
        let records = only_snapshot_records(&*storage.db.lock().await);
        let diagnosis = &records[0]["diagnosis"];
        assert_eq!(diagnosis["walls"], serde_json::json!(evidence));
        let signal = diagnosis["signal"].as_str().unwrap();
        assert!(!signal.is_empty() && !signal.contains("private-note"));
        let requests = provider.asked.lock().unwrap();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request
                    .messages
                    .iter()
                    .any(|message| message.text_content().contains(signal)))
                .count(),
            1,
            "only the diagnosis writer needs the recorded failures"
        );
    }
}

#[tokio::test]
async fn switching_off_diagnosis_keeps_history_even_for_a_loop() {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider::default());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&storage),
        None,
    )
    .await;
    let mut config = state.active_config();
    config.runtime.context.diagnose_failures = false;
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    let thread = seed_history(&storage, session_id, 8).await;
    seed_three_failed_reads(&storage, thread).await;
    run_continue_turn(&state, session_id).await;
    assert_eq!(provider.completions.load(Ordering::Relaxed), 0);
    assert!(streamed_text(&provider).contains("history message 0"));
}

/// Three turns that each failed the same read, so the detector fires;
/// returns the walls they recorded, as the diagnosis names them.
pub(super) async fn seed_three_failed_reads(storage: &MockStorage, thread_id: Uuid) -> Vec<String> {
    let missing = serde_json::json!({"path": "notes/missing.md"});
    let mut walls = Vec::new();
    for _ in 0..3 {
        let (_, calls) = seed_finished_turn(
            storage,
            thread_id,
            swage_storage::TurnState::Completed,
            &[("file_read", missing.clone(), "error")],
            false,
        )
        .await;
        walls.extend(calls.iter().map(|id| format!("tool_call:{id}")));
    }
    walls.sort();
    walls
}

const PRIOR_DIAGNOSIS: &str = "Reading notes/missing.md fails because the file does not exist.";
const PRIOR_NOTES: &str = "You were asked to tidy the notes folder.";

/// Record in `turn_id`'s assembly report that it ran on a degradation
/// successor answering `walls` with `PRIOR_DIAGNOSIS`, after `PRIOR_NOTES`
/// when `with_notes`, over the first `summarised` messages.
async fn seed_diagnosed_report(
    storage: &MockStorage,
    turn_id: Uuid,
    walls: Vec<String>,
    summarised: usize,
    with_notes: bool,
) {
    use swage_protocol::client::context::{CompactionRecord, DiagnosisRecord};
    use swage_storage::ContextSnapshotStore;
    let record = CompactionRecord {
        element: "history".to_string(),
        requested_strategy: "succession-degradation".to_string(),
        actual_strategy: "succession".to_string(),
        messages_removed: summarised,
        tokens_before: 100,
        tokens_after: 40,
        source_message_range: Some((0, summarised)),
        budget: None,
        failure_reason: None,
        focus: None,
        calls: Vec::new(),
        diagnosis: Some(DiagnosisRecord {
            signal: "The `file_read` tool failed three times.".to_string(),
            walls,
            synthesis: Some(PRIOR_DIAGNOSIS.to_string()),
            notes: with_notes.then(|| PRIOR_NOTES.to_string()),
            reused_from_turn: None,
        }),
        duration_ms: None,
    };
    storage
        .store_snapshot(
            turn_id,
            &serde_json::json!({ "compaction_applied": [record] }).to_string(),
        )
        .await
        .expect("seed the diagnosed turn's report");
}

/// The compaction records of the one snapshot not seeded as `earlier`'s.
fn records_of_the_turn_after(db: &InMemoryDb, earlier: Uuid) -> Vec<serde_json::Value> {
    let (report_json, _) = db
        .snapshots
        .iter()
        .find(|(turn_id, _)| **turn_id != earlier)
        .map(|(_, snapshot)| snapshot)
        .expect("the turn's context snapshot");
    let report: serde_json::Value = serde_json::from_str(report_json).expect("report JSON");
    report["compaction_applied"]
        .as_array()
        .expect("compaction records")
        .clone()
}

fn streamed_text(provider: &SummarisingCapturingProvider) -> String {
    provider.streamed.lock().expect("streamed requests")[0]
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn a_turn_whose_walls_are_unchanged_carries_the_previous_diagnosis_again() {
    carries_the_previous_diagnosis_again(false).await;
}

/// A turn stopped before its context was put together ran on no diagnosis,
/// and does not hide the one before it.
#[tokio::test]
async fn a_turn_stopped_at_its_start_leaves_the_previous_diagnosis_to_be_carried() {
    carries_the_previous_diagnosis_again(true).await;
}

async fn carries_the_previous_diagnosis_again(stopped_since: bool) {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider::default());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&storage),
        None,
    )
    .await;
    let thread_id = seed_history(&storage, session_id, 8).await;
    let walls = seed_three_failed_reads(&storage, thread_id).await;
    // The previous turn ran on a diagnosis of these walls and hit none.
    let (diagnosed, _) = seed_finished_turn(
        &storage,
        thread_id,
        swage_storage::TurnState::Completed,
        &[],
        false,
    )
    .await;
    seed_diagnosed_report(&storage, diagnosed, walls.clone(), 6, true).await;

    if stopped_since {
        seed_finished_turn(&storage, thread_id, TurnState::Cancelled, &[], false).await;
    }

    run_continue_turn(&state, session_id).await;

    assert_eq!(
        provider.completions.load(Ordering::SeqCst),
        0,
        "the diagnosis and its notes are carried again; nothing is sent"
    );
    let records = records_of_the_turn_after(&*storage.db.lock().await, diagnosed);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["requested_strategy"], "succession-degradation");
    assert_eq!(records[0]["actual_strategy"], "succession");
    assert_eq!(records[0]["messages_removed"], 6, "the previous split");
    let diagnosis = &records[0]["diagnosis"];
    assert_eq!(diagnosis["reused_from_turn"], diagnosed.to_string());
    assert_eq!(diagnosis["synthesis"], PRIOR_DIAGNOSIS);
    assert_eq!(diagnosis["notes"], PRIOR_NOTES);
    assert_eq!(records[0]["calls"], serde_json::json!([]));
    assert!(diagnosis.get("calls").is_none());
    assert_eq!(diagnosis["walls"], serde_json::json!(walls));
    let text = streamed_text(&provider);
    assert!(
        text.contains(&format!("{PRIOR_NOTES}\n\n{PRIOR_DIAGNOSIS}")),
        "the successor carries the notes, then the diagnosis: {text}"
    );
    assert!(
        text.contains("history message 6") && !text.contains("history message 5"),
        "everything since the previous split is kept: {text}"
    );
}

/// A diagnosis recorded without the notes written beside it cannot be
/// carried whole, so the turn reads its history afresh.
#[tokio::test]
async fn a_diagnosis_recorded_without_its_notes_is_written_afresh() {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider::default());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&storage),
        None,
    )
    .await;
    let thread_id = seed_history(&storage, session_id, 8).await;
    let walls = seed_three_failed_reads(&storage, thread_id).await;
    let (diagnosed, _) = seed_finished_turn(
        &storage,
        thread_id,
        swage_storage::TurnState::Completed,
        &[],
        false,
    )
    .await;
    seed_diagnosed_report(&storage, diagnosed, walls, 6, false).await;

    run_continue_turn(&state, session_id).await;

    assert_eq!(
        provider.completions.load(Ordering::SeqCst),
        5,
        "three readers, the synthesis and the notes"
    );
    let records = records_of_the_turn_after(&*storage.db.lock().await, diagnosed);
    assert_eq!(records[0]["actual_strategy"], "succession", "{records:?}");
    assert!(records[0]["diagnosis"]["reused_from_turn"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn checks_on_both_diagnosis_models_belong_to_the_turns_session() {
    use axum::{Json, Router, routing::post};
    use serde_json::{Value, json};
    let _home = crate::test_support::SwageHomeGuard::new();
    let endpoint = Router::new().route("/v1/chat/completions", post(|Json(request): Json<Value>| async move {
        Json(json!({"id":"diagnosis", "model":request["model"],
            "choices":[{"index":0,"message":{"role":"assistant","content":"Notes"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}))
    }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, endpoint).await.unwrap() });
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(SummarisingCapturingProvider::default()),
        storage.clone(),
        None,
    )
    .await;
    let mut config = state.active_config();
    config.providers.entries.insert(
        "diagnosis".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            base_url: Some(url),
            ..Default::default()
        },
    );
    for key in ["reader", "synthesis"] {
        config.models.entries.insert(
            key.into(),
            swage_config::ModelEndpointConfig {
                provider_id: "diagnosis".into(),
                model_id: key.into(),
                ..Default::default()
            },
        );
    }
    config.runtime.context.diagnosis_reader_model = Some("reader".into());
    config.runtime.context.diagnosis_synthesis_model = Some("synthesis".into());
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    let thread = seed_history(&storage, session_id, 8).await;
    seed_three_failed_reads(&storage, thread).await;
    state.model_checks.start();
    run_continue_turn(&state, session_id).await;
    state.model_checks.drained().await;
    crate::completion_record::completion_records_written(std::time::Duration::from_secs(5)).await;
    server.abort();
    let db = storage.db.lock().await;
    for model in ["reader", "synthesis"] {
        let checks = db
            .model_calls
            .iter()
            .filter(|record| {
                record.call.model == model && record.call.purpose.as_deref() == Some("model_check")
            })
            .collect::<Vec<_>>();
        assert!(!checks.is_empty(), "no checks on {model}");
        assert!(
            checks
                .iter()
                .all(|record| record.session_id == Some(session_id))
        );
    }
}

#[tokio::test]
async fn a_turn_whose_walls_changed_is_diagnosed_afresh_on_the_configured_models() {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider::default());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&storage),
        None,
    )
    .await;
    let mut config = state.active_config();
    config.providers.entries.insert(
        "mock".to_string(),
        swage_config::ProviderEndpointConfig::default(),
    );
    config.models.entries.insert(
        "cheap-reader".to_string(),
        swage_config::ModelEndpointConfig {
            provider_id: "mock".to_string(),
            model_id: "vendor/cheap-reader-1".to_string(),
            aliases: vec!["reader".to_string()],
            ..Default::default()
        },
    );
    config.runtime.context.diagnosis_reader_model = Some("reader".to_string());
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
    );
    let thread_id = seed_history(&storage, session_id, 8).await;
    let walls = seed_three_failed_reads(&storage, thread_id).await;
    // The previous turn ran on a diagnosis of those walls, then failed the
    // same read again: a wall the diagnosis never saw.
    let (diagnosed, again) = seed_finished_turn(
        &storage,
        thread_id,
        swage_storage::TurnState::Completed,
        &[(
            "file_read",
            serde_json::json!({"path": "notes/missing.md"}),
            "error",
        )],
        false,
    )
    .await;
    seed_diagnosed_report(&storage, diagnosed, walls.clone(), 6, true).await;

    run_continue_turn(&state, session_id).await;

    let records = records_of_the_turn_after(&*storage.db.lock().await, diagnosed);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["actual_strategy"], "succession");
    assert_eq!(
        records[0]["messages_removed"], 8,
        "a fresh diagnosis keeps only the newest message"
    );
    let diagnosis = &records[0]["diagnosis"];
    assert_eq!(diagnosis["reused_from_turn"], serde_json::Value::Null);
    assert_eq!(diagnosis["synthesis"], SUCCESSOR_SUMMARY);
    let mut now = walls;
    now.push(format!("tool_call:{}", again[0]));
    now.sort();
    assert_eq!(diagnosis["walls"], serde_json::json!(now));
    let calls: Vec<(&str, &str)> = records[0]["calls"]
        .as_array()
        .expect("the diagnosis calls")
        .iter()
        .map(|call| {
            (
                call["stage"].as_str().expect("stage"),
                call["model"].as_str().expect("model"),
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("reader", "vendor/cheap-reader-1"),
            ("reader", "vendor/cheap-reader-1"),
            ("reader", "vendor/cheap-reader-1"),
            ("synthesis", "mock-summarising-capturing"),
            ("summary", "mock-summarising-capturing"),
        ],
        "the readers go to the configured alias's model, the synthesis to the session's"
    );
    let text = streamed_text(&provider);
    assert!(text.contains(SUCCESSOR_SUMMARY) && !text.contains(PRIOR_DIAGNOSIS));
}

#[tokio::test]
async fn a_turn_whose_window_no_longer_shows_a_wall_gets_its_full_history() {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider::default());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&storage),
        None,
    )
    .await;
    let thread_id = seed_history(&storage, session_id, 8).await;
    let walls = seed_three_failed_reads(&storage, thread_id).await;
    let (diagnosed, _) = seed_finished_turn(
        &storage,
        thread_id,
        swage_storage::TurnState::Completed,
        &[],
        false,
    )
    .await;
    seed_diagnosed_report(&storage, diagnosed, walls, 6, true).await;
    // Three clean turns later the first failed read has left the window of
    // six, and two identical failures are not a wall.
    for _ in 0..3 {
        seed_finished_turn(
            &storage,
            thread_id,
            swage_storage::TurnState::Completed,
            &[],
            false,
        )
        .await;
    }
    let unsuccessed: Vec<(swage_core::Role, String)> = storage
        .list_messages_by_thread(thread_id)
        .await
        .expect("the thread's history")
        .into_iter()
        .map(|message| (message.role, message.content))
        .chain([(swage_core::Role::User, "continue".to_string())])
        .collect();

    run_continue_turn(&state, session_id).await;

    let records = records_of_the_turn_after(&*storage.db.lock().await, diagnosed);
    assert!(records.is_empty(), "{records:?}");
    let conversation: Vec<(swage_core::Role, String)> =
        provider.streamed.lock().expect("streamed requests")[0]
            .messages
            .iter()
            .filter(|message| message.role() != swage_core::Role::System)
            // Each turn's opening carries the time it began.
            .map(|message| (message.role(), crate::test_support::said(message)))
            .collect();
    assert_eq!(
        conversation, unsuccessed,
        "every history message returns, in order and verbatim, then the new input"
    );
    let text = streamed_text(&provider);
    assert!(
        !text.contains(PRIOR_DIAGNOSIS),
        "without the diagnosis: {text}"
    );
}

/// Each writer passes on what it was sent in place of notes, so what reaches
/// the successor is what the product sent: a reader reports its part
/// whole, the notes are every report, and a summary from the messages is
/// those messages. The synthesis names the failure and nothing else.
#[derive(Default)]
struct TranscriptSummarisingProvider(SummarisingCapturingProvider);

#[async_trait]
impl LlmProvider for TranscriptSummarisingProvider {
    fn model_id(&self) -> &str {
        "transcript-summary"
    }
    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        let material = request
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        let between = |open: &str, close: &str| {
            material
                .split_once(open)
                .and_then(|(_, rest)| rest.rsplit_once(close))
                .map(|(inner, _)| inner.to_owned())
        };
        let summary = if material.contains("<recorded_failures>") {
            "The missing-file reads failed repeatedly.".to_owned()
        } else {
            between("<conversation_part>\n", "\n</conversation_part>")
                .or_else(|| between("<part_report>\n", "\n</part_report>"))
                .or_else(|| {
                    between(
                        "<conversation_to_summarise>\n",
                        "\n</conversation_to_summarise>",
                    )
                })
                .expect("a reader's, the notes' or a summary's request")
        };
        Ok(CompletionResponse {
            content: summary,
            usage: Some(swage_core::TokenUsage::new(10, 10)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }
    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("turns stream")
    }
    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        self.0.stream(request)
    }
}

#[tokio::test]
async fn continuity_degradation_successor_keeps_established_facts_beside_the_diagnosis() {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(TranscriptSummarisingProvider::default());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&storage),
        None,
    )
    .await;
    let thread_id = seed_history(&storage, session_id, 8).await;
    storage
        .append_message(swage_storage::fixtures::append_message(
            thread_id,
            swage_core::Role::User,
            "CHECKS: compile passed; render passed; fixture validated. Current work: dashboard.",
        ))
        .await
        .unwrap();
    let (validated_turn, calls) = seed_finished_turn(
        &storage,
        thread_id,
        TurnState::Completed,
        &[(
            "file_write",
            serde_json::json!({"path": "fixture"}),
            "success",
        )],
        false,
    )
    .await;
    storage
        .update_tool_call_result(
            calls[0],
            "FIXTURE_WRITTEN_AND_VALIDATED",
            "FIXTURE_WRITTEN_AND_VALIDATED",
            "success",
            1,
            false,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    storage
        .append_message(AppendMessage {
            turn_id: Some(validated_turn),
            origin: swage_storage::MessageOrigin::Assistant,
            ..swage_storage::fixtures::append_message(
                thread_id,
                swage_core::Role::Assistant,
                "Fixture work completed.",
            )
        })
        .await
        .unwrap();
    for index in 0..5 {
        seed_finished_turn(
            &storage,
            thread_id,
            TurnState::Completed,
            &[(
                "file_read",
                serde_json::json!({"path": format!("missing-{index}")}),
                "error",
            )],
            false,
        )
        .await;
    }
    run_continue_turn(&state, session_id).await;
    let records = only_snapshot_records(&*storage.db.lock().await);
    assert_eq!(records[0]["requested_strategy"], "succession-degradation");
    assert_eq!(records[0]["actual_strategy"], "succession");
    let text = streamed_text(&provider.0);
    assert!(
        text.contains(
            "CHECKS: compile passed; render passed; fixture validated. Current work: dashboard."
        ),
        "established work must reach the successor independently of its diagnosis: {text}"
    );
    assert!(text.contains("The missing-file reads failed repeatedly."));
    assert!(
        text.contains("FIXTURE_WRITTEN_AND_VALIDATED"),
        "completed tool outcome: {text}"
    );
    run_continue_turn(&state, session_id).await;
    let requests = provider.0.streamed.lock().unwrap();
    let next = requests[1]
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        next.contains("CHECKS: compile passed; render passed; fixture validated."),
        "reused diagnosis must retain established work: {next}"
    );
    assert!(
        next.contains("FIXTURE_WRITTEN_AND_VALIDATED"),
        "reused diagnosis must retain completed tool outcomes: {next}"
    );
}

#[tokio::test]
async fn a_thread_that_keeps_failing_the_same_call_continues_on_a_diagnosed_successor() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    let thread_id = seed_history(&storage, session_id, 8).await;
    let missing = serde_json::json!({"path": "notes/missing.md"});
    for _ in 0..3 {
        seed_finished_turn(
            &storage,
            thread_id,
            swage_storage::TurnState::Completed,
            &[("file_read", missing.clone(), "error")],
            false,
        )
        .await;
    }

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
    let (report, _) = db.snapshots.values().next().unwrap();
    let report: serde_json::Value = serde_json::from_str(report).unwrap();
    assert!(report["turn_graph"]["succession"]["served"].is_null());
    let records = only_snapshot_records(&db);
    assert_eq!(records.len(), 1, "one degradation pass: {records:?}");
    assert_eq!(records[0]["requested_strategy"], "succession-degradation");
    assert_eq!(records[0]["actual_strategy"], "succession");
    // 8 seeded messages plus the turn's own: all but the newest summarised.
    assert_eq!(records[0]["messages_removed"], 8);
}

#[tokio::test]
async fn a_diagnosis_that_cannot_be_written_is_recorded_and_the_turn_goes_on() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(MockProvider::with_failing_completions(
            provider_witness_chunks(),
        )),
        Arc::clone(&storage),
        None,
    )
    .await;
    let thread_id = seed_history(&storage, session_id, 8).await;
    let missing = serde_json::json!({"path": "notes/missing.md"});
    for _ in 0..3 {
        seed_finished_turn(
            &storage,
            thread_id,
            swage_storage::TurnState::Completed,
            &[("file_read", missing.clone(), "error")],
            false,
        )
        .await;
    }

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
    .expect("the turn runs on its first assembly");

    let db = storage.db.lock().await;
    let records = only_snapshot_records(&db);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["requested_strategy"], "succession-degradation");
    assert_eq!(records[0]["actual_strategy"], "none");
    assert_eq!(records[0]["messages_removed"], 0);
    let diagnosis = &records[0]["diagnosis"];
    assert_eq!(diagnosis["synthesis"], serde_json::Value::Null);
    let calls = records[0]["calls"]
        .as_array()
        .expect("the succession calls");
    assert_eq!(calls.len(), 3, "every reader that was sent: {calls:?}");
    assert!(
        calls
            .iter()
            .all(|call| call["stage"] == "reader" && call["failure_reason"].is_string()),
        "each with why it failed: {calls:?}"
    );
}

#[tokio::test]
async fn provider_failures_are_not_walls_so_no_diagnosis_runs() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    let thread_id = seed_history(&storage, session_id, 8).await;
    for _ in 0..5 {
        seed_finished_turn(
            &storage,
            thread_id,
            swage_storage::TurnState::Failed,
            &[],
            true,
        )
        .await;
    }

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
    let records = only_snapshot_records(&db);
    assert!(
        records.is_empty(),
        "five turns failed at the provider, which is transport trouble: {records:?}"
    );
}

#[tokio::test]
async fn turns_that_failed_on_their_own_are_walls() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) =
        make_state_with_storage(provider_witness_chunks(), Arc::clone(&storage)).await;
    let thread_id = seed_history(&storage, session_id, 8).await;
    for _ in 0..5 {
        seed_finished_turn(
            &storage,
            thread_id,
            swage_storage::TurnState::Failed,
            &[],
            false,
        )
        .await;
    }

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
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["requested_strategy"], "succession-degradation");
}

/// What a turn sends about a stored session of 935 tool calls, grouped by
/// the gateway's own history builder into one message pair per provider
/// round, before and in its first request: every completion its
/// preparation made, then the turn's own request.
async fn sent_for_a_935_call_session(
    stalled: bool,
) -> (
    Vec<CompletionRequest>,
    CompletionRequest,
    Vec<String>,
    Vec<serde_json::Value>,
) {
    let storage = Arc::new(MockStorage::new());
    let provider = Arc::new(SummarisingCapturingProvider::default());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::clone(&provider) as Arc<dyn LlmProvider>,
        Arc::clone(&storage),
        None,
    )
    .await;
    // Nine turns of three rounds hold the 935 calls; two turns' reads are
    // large and hold most of the history's size.
    let (thread_id, markers) =
        super::test_support::seed_tool_heavy_session(&storage, session_id, 9, 3, 935, |turn| {
            if matches!(turn, 6 | 7) { 100 } else { 3 }
        })
        .await;
    if stalled {
        seed_three_failed_reads(&storage, thread_id).await;
    } else {
        let mut config = state.active_config();
        config.runtime.context.compaction_threshold =
            Some(swage_protocol::client::settings::CompactionThresholdConfig::Messages(40));
        state.replace_runtime(
            config,
            state.active_provider(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
        );
    }

    run_continue_turn(&state, session_id).await;

    let asked = provider.asked.lock().expect("asked").clone();
    let streamed = provider.streamed.lock().expect("streamed")[0].clone();
    let records = only_snapshot_records(&*storage.db.lock().await);
    (asked, streamed, markers, records)
}

/// A stalled session of 935 calls is read once: each stored request,
/// result and reply reaches exactly one of the pass's five completions —
/// a reader — and the turn's own request carries the notes, not the
/// messages. The readers share it by size, though a round's calls and
/// results cannot be parted, and the pass records each call's and its own
/// duration.
#[tokio::test]
async fn a_stalled_935_call_session_is_sent_once_and_shared_by_size() {
    let (asked, streamed, markers, records) = sent_for_a_935_call_session(true).await;

    assert_eq!(asked.len(), READER_COUNT + 2, "readers, synthesis, notes");
    let instruction = |request: &CompletionRequest| request.messages[0].text_content();
    let (readers, writers): (Vec<_>, Vec<_>) = asked
        .iter()
        .cloned()
        .partition(|request| instruction(request) == READER_INSTRUCTIONS);
    assert_eq!(readers.len(), READER_COUNT);
    assert_eq!(
        super::test_support::times_sent(&readers, &markers),
        vec![1; markers.len()],
        "every stored message reaches exactly one reader"
    );
    assert_eq!(
        super::test_support::times_sent(&writers, &markers),
        vec![0; markers.len()],
        "the synthesis and the notes are written from the reports alone"
    );
    assert_eq!(
        super::test_support::times_sent(std::slice::from_ref(&streamed), &markers),
        vec![0; markers.len()],
        "the turn continues from the notes, not the messages"
    );
    let tokeniser = TiktokenTokeniser::new("claude-sonnet-4-20250514");
    let sizes: Vec<usize> = readers
        .iter()
        .map(|request| tokeniser.count_messages(&request.messages[1..]))
        .collect();
    let total: usize = sizes.iter().sum();
    assert!(
        sizes.iter().all(|size| size * 2 < total),
        "no reader is sent half of what the readers share: {sizes:?}"
    );

    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["actual_strategy"], "succession");
    assert!(records[0]["duration_ms"].is_u64());
    let calls = records[0]["calls"].as_array().expect("calls");
    assert_eq!(calls.len(), READER_COUNT + 2);
    assert!(
        calls.iter().all(|call| call["duration_ms"].is_u64()),
        "{calls:?}"
    );
}

/// The same session over an ordinary message-count threshold is sent once
/// as well. The writer may need several portions to read the history.
/// Every original message goes to the writer or the turn once.
#[tokio::test]
async fn a_935_call_session_over_its_threshold_is_sent_once() {
    let (asked, streamed, markers, records) = sent_for_a_935_call_session(false).await;

    let summarised = super::test_support::times_sent(&asked, &markers);
    let kept = super::test_support::times_sent(std::slice::from_ref(&streamed), &markers);
    assert!(
        summarised
            .iter()
            .zip(&kept)
            .all(|(summary, turn)| summary + turn == 1),
        "each stored message is sent once, to the summary or the turn: {summarised:?} {kept:?}"
    );
    assert!(summarised.contains(&1));
    assert!(
        streamed
            .messages
            .iter()
            .any(|message| message.is_from_person()
                && message.text_content().lines().next() == Some("continue"))
    );
    assert_eq!(records[0]["actual_strategy"], "succession", "{records:?}");
    assert!(records[0]["duration_ms"].is_u64());
}
