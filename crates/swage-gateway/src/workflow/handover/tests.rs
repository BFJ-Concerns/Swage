use std::sync::Arc;

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, WorkflowBudget, WorkflowRunHandover,
};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, SqliteStorage, Storage, TopicStore, WorkflowStore,
};
use swage_workflow::{AgentCallRequest, journal_args_hash};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::budget::TERMINAL_BUDGET_SEQUENCE;
use crate::workflow::engine_supervision::launch_existing_run;
use crate::workflow::journal::is_positional_journal_entry;
use crate::workflow::resumption::resume_owed_workflow_runs;
use crate::workflow::run_projection::get_run;
use crate::workflow::start::{source_hash, start_inline_run};
use crate::workflow::test_support::{
    ScriptedRecordingProvider, WorkflowTestApi, scripted_text_output, wait_for_run_state,
    wait_for_terminal, workflow_journey, workflow_worker_test_config,
};

struct OrderedFailingProvider {
    storage: Arc<SqliteStorage>,
    run_id: Arc<tokio::sync::OnceCell<Uuid>>,
    concurrent_entered: Arc<Notify>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for OrderedFailingProvider {
    fn model_id(&self) -> &str {
        "ordered-failing-model"
    }

    async fn complete(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    async fn complete_with_tools(
        &self,
        _request: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    fn stream(
        &self,
        request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        let is_terminal_call = request
            .messages
            .iter()
            .flat_map(|message| message.content())
            .any(|part| {
                matches!(part, swage_core::ContentPart::Text { text } if text.contains("terminal call fails first"))
            });
        let storage = Arc::clone(&self.storage);
        let run_id = Arc::clone(&self.run_id);
        let concurrent_entered = Arc::clone(&self.concurrent_entered);
        Box::pin(futures::stream::once(async move {
            if is_terminal_call {
                concurrent_entered.notified().await;
            } else {
                concurrent_entered.notify_one();
                loop {
                    let Some(run_id) = run_id.get() else {
                        tokio::task::yield_now().await;
                        continue;
                    };
                    let terminal_settled = storage
                        .list_workflow_journal(*run_id)
                        .await
                        .expect("failure ordering journal")
                        .iter()
                        .any(|entry| {
                            entry.request["label"] == "terminal call" && entry.status == "failed"
                        });
                    if terminal_settled {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
            swage_core::StreamChunk::Error {
                message: if is_terminal_call {
                    "terminal call provider failure".into()
                } else {
                    "later concurrent provider failure".into()
                },
            }
        }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn exhausted_schema_agent_call_completes_without_a_durable_handover() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(
            (0..3)
                .map(|_| {
                    vec![swage_core::StreamChunk::Done {
                        finish_reason: None,
                    }]
                })
                .collect::<Vec<_>>(),
        )),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let source = r#"
        await postEvent("operator.escalation", { decisionQueued: true });
        const grounding = await deliverEvents(1);
        return await agent(`make the lead decision from ${JSON.stringify(grounding)}`, {
            agent: "gateway",
            label: "lead segment 3",
            maxAttempts: 3,
            schema: {
                type: "object",
                required: ["decision"],
                properties: { decision: { type: "string" } }
            }
        });
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start inline run");

    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed");
    assert_eq!(run.final_output, Some(Value::Null));
    assert!(run.handover.is_none());
    assert!(run.error_message.is_none());

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let failed_call = journal
        .iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("failed agent call");
    assert_eq!(failed_call.status, "failed");
    assert!(
        failed_call
            .error_message
            .as_deref()
            .is_some_and(|error| error.starts_with("SchemaExhaustedError:"))
    );

    let events = storage
        .list_workflow_run_events(started.id)
        .await
        .expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "operator.escalation");
    assert!(events[0].delivered_at.is_some());
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);
    assert!(provider.requests.lock().expect("requests")[0]
        .messages
        .iter()
        .flat_map(|message| message.content())
        .any(|part| matches!(part, swage_core::ContentPart::Text { text } if text.contains(r#""delivered":1"#))));

    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(detail.run.final_output, Some(Value::Null));
    assert!(detail.run.handover.is_none());
    assert_eq!(detail.journal.len(), journal.len());
    assert_eq!(detail.wake_metrics.events_pending, 0);

    assert_eq!(resume_owed_workflow_runs(&state).await, 0);
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);
    assert_eq!(
        storage
            .get_workflow_run(started.id)
            .await
            .expect("run")
            .expect("present")
            .state,
        "completed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ordinary_failed_agent_call_keeps_interrupted_handover_event_accounting() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(vec![vec![
            swage_core::StreamChunk::Error {
                message: "ordinary provider failure".into(),
            },
        ]])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        crate::workflow::test_support::fallback_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let source = r#"
        await postEvent("operator.escalation", { decisionQueued: true });
        const grounding = await deliverEvents(1);
        try {
            await agent("select the lead", {agent: "missing-lead"});
            throw new Error("the missing lead was admitted");
        } catch (error) {
            if (error.name !== "AgentCallError") throw error;
        }
        try {
            await agent("select the over-budget model", {model: "pinned"});
            throw new Error("the over-budget call was admitted");
        } catch (error) {
            if (error.name !== "BudgetExceededError") throw error;
        }
        await agent(`make the lead decision from ${JSON.stringify(grounding)}`, {
            agent: "gateway",
            model: "fallback",
            label: "lead segment 3",
            maxAttempts: 1,
        });
        return "unexpected";
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                per_route: [(
                    "primary-route".into(),
                    swage_protocol::client::workflow::WorkflowRouteBudget {
                        max_total_tokens: Some(0),
                        ..Default::default()
                    },
                )]
                .into(),
                ..Default::default()
            }),
        }),
    )
    .await
    .expect("start inline run");

    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "failed");
    assert_eq!(run.final_output, None);
    let handover = run
        .handover
        .unwrap_or_else(|| panic!("durable handover; terminal error: {:?}", run.error_message));
    assert_eq!(handover["classification"], "interrupted");
    assert_eq!(handover["failed_call"]["kind"], "agent_call");
    assert_eq!(handover["failed_call"]["label"], "lead segment 3");
    let call_error = handover["failed_call"]["error"]
        .as_str()
        .expect("failed call error");
    assert!(call_error.starts_with("AgentCallError:"));
    let terminal_error = run.error_message.as_deref().expect("terminal error");
    assert_eq!(
        terminal_error.matches(call_error).count(),
        1,
        "{terminal_error}"
    );
    assert!(!terminal_error.contains("AgentCallError: AgentCallError:"));

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let failed_call = journal
        .iter()
        .find(|entry| entry.request["label"] == "lead segment 3")
        .expect("failed agent call");
    assert_eq!(failed_call.status, "failed");
    assert_eq!(
        handover["failed_call"]["journal_entry_id"],
        failed_call.id.to_string()
    );
    assert_eq!(handover["failed_call"]["seq"], failed_call.seq);
    let last_positional_seq = journal
        .iter()
        .filter(|entry| is_positional_journal_entry(entry))
        .map(|entry| entry.seq)
        .max()
        .expect("positional journal entry");
    assert_eq!(
        handover["last_journal_seq"], last_positional_seq,
        "the terminal budget audit record is not a replay position"
    );
    assert_ne!(last_positional_seq, TERMINAL_BUDGET_SEQUENCE);

    let events = storage
        .list_workflow_run_events(started.id)
        .await
        .expect("events");
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "operator.escalation");
    assert!(events[0].delivered_at.is_some());
    assert_eq!(handover["events_delivered_to_failed_call"], 1);
    assert_eq!(handover["events_pending"], 0);
    assert_eq!(handover["events"][0]["id"], events[0].id.to_string());
    assert_eq!(
        handover["events"][0]["delivery"],
        "delivered_to_failed_call"
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
    assert!(provider.requests.lock().expect("requests")[0]
        .messages
        .iter()
        .flat_map(|message| message.content())
        .any(|part| matches!(part, swage_core::ContentPart::Text { text } if text.contains(r#""delivered":1"#))));

    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(detail.run.final_output, None);
    let typed_handover = detail
        .run
        .handover
        .expect("typed handover at the client surface");
    assert!(matches!(
        typed_handover,
        WorkflowRunHandover::Interrupted { .. }
    ));
    assert_eq!(
        serde_json::to_value(&typed_handover).expect("handover value"),
        handover
    );
    assert_eq!(detail.journal.len(), journal.len());
    assert_eq!(detail.wake_metrics.events_pending, 0);

    assert_eq!(resume_owed_workflow_runs(&state).await, 0);
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        run.state,
        "failed",
        "tool-only failure must stay primary: {:?}; requests: {}",
        run.error_message,
        provider.requests.lock().expect("requests").len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_failures_attribute_handover_to_the_terminal_call() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let run_id = Arc::new(tokio::sync::OnceCell::new());
        let root = tempfile::tempdir().expect("isolated workflow root");
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(OrderedFailingProvider {
                storage: Arc::clone(&storage),
                run_id: Arc::clone(&run_id),
                concurrent_entered: Arc::new(Notify::new()),
            }),
            workflow_worker_test_config(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let source = r#"
        const terminalCall = agent("terminal call fails first", {
            agent: "gateway",
            label: "terminal call",
            maxAttempts: 1,
        });
        const concurrentCall = agent("concurrent call fails later", {
            agent: "gateway",
            label: "later concurrent call",
            maxAttempts: 1,
        });
        // Both failures settle before the script propagates the terminal one.
        await Promise.allSettled([terminalCall, concurrentCall]);
        await terminalCall;
    "#;
        let api = WorkflowTestApi::start(state.clone()).await;
        let started = api
            .start_inline(
                topic.id,
                StartInlineWorkflowRunRequest {
                    source: source.into(),
                    args: Value::Null,
                    budget: Some(WorkflowBudget {
                        max_agent_calls: None,
                        per_route: Default::default(),
                        max_total_tokens: None,
                        reserved_closing_tokens: None,
                        max_concurrent_agent_calls: Some(2),
                    }),
                },
            )
            .await;
        run_id.set(started.id).expect("fixture run identity");

        wait_for_run_state(&storage, started.id, "failed").await;

        let run = storage
            .get_workflow_run(started.id)
            .await
            .expect("run")
            .expect("present");
        let handover = run.handover.expect("attributed terminal handover");
        let journal = storage
            .list_workflow_journal(started.id)
            .await
            .expect("journal");
        let failed_call_error = handover["failed_call"]["error"]
            .as_str()
            .expect("attributed call error");
        let terminal_error = run.error_message.as_deref().expect("terminal error");
        let terminal_call = journal
            .iter()
            .find(|entry| entry.request["label"] == "terminal call")
            .expect("terminal failed call");
        let concurrent_call = journal
            .iter()
            .find(|entry| entry.request["label"] == "later concurrent call")
            .expect("other concurrent failed call");
        assert_eq!(run.state, "failed");
        assert_eq!(terminal_call.status, "failed");
        assert_eq!(concurrent_call.status, "failed");
        assert!(
            concurrent_call
                .error_message
                .as_deref()
                .is_some_and(|error| error.contains("later concurrent provider failure")),
            "second provider failure settles before script rejection"
        );
        assert_eq!(handover["classification"], "interrupted");
        assert_eq!(
            handover["failed_call"]["label"],
            terminal_call.request["label"]
        );
        assert_eq!(
            handover["failed_call"]["journal_entry_id"],
            terminal_call.id.to_string()
        );
        assert_ne!(
            handover["failed_call"]["journal_entry_id"],
            concurrent_call.id.to_string()
        );
        assert_eq!(
            terminal_call.error_message.as_deref(),
            Some(failed_call_error),
            "the handover must retain the known terminal call's failure"
        );
        assert_ne!(
            concurrent_call.error_message.as_deref(),
            Some(failed_call_error),
            "the later concurrent failure must remain distinguishable"
        );
        assert!(terminal_error.contains(failed_call_error));
        assert!(
            !terminal_error.contains(
                concurrent_call
                    .error_message
                    .as_deref()
                    .expect("later concurrent failure text")
            )
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn caught_agent_failure_does_not_blame_the_call_for_a_later_script_error() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(vec![vec![
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ]])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let source = r#"
        try {
            await agent("failure the script handles", {
                agent: "gateway",
                label: "handled call",
                maxAttempts: 1,
                schema: {
                    type: "object",
                    required: ["decision"],
                    properties: { decision: { type: "string" } }
                }
            });
        } catch (_) {}
        throw new Error("later unrelated script failure");
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start inline run");

    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "failed");
    assert!(
        run.error_message
            .as_deref()
            .is_some_and(|error| { error.contains("later unrelated script failure") })
    );
    let handover = run.handover.expect("degraded terminal handover");
    assert_eq!(handover["classification"], "interrupted_unattributed");
    assert!(
        handover.get("failed_call").is_none(),
        "the unattributed shape carries no failed-call identity"
    );
    assert!(
        handover["terminal_error"]
            .as_str()
            .is_some_and(|error| error.contains("later unrelated script failure"))
    );
    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert!(matches!(
        detail.run.handover,
        Some(WorkflowRunHandover::InterruptedUnattributed { .. })
    ));
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_call_reconstruction_failure_still_leaves_a_handover() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"await agent("known failing call", {agent: "gateway", maxAttempts: 1});"#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(WorkflowBudget::default()).expect("budget"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request("known failing call".into())
    };
    let request = serde_json::to_value(request).expect("request");
    let mismatched = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "log".into(),
            args_hash: journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("journal intent");
    storage
        .fail_workflow_journal_entry(mismatched.id, "AgentCallError: terminal failure")
        .await
        .expect("failed journal entry");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    launch_existing_run(state.clone(), run.clone(), source.into(), None)
        .await
        .expect("launch run");
    wait_for_terminal(&state, run.id).await;
    let terminal = storage
        .get_workflow_run(run.id)
        .await
        .expect("run")
        .expect("present");
    let handover = terminal.handover.expect("durable handover");

    assert_eq!(terminal.state, "failed");
    assert_eq!(handover["classification"], "reconstruction_failed");
    assert_eq!(
        handover["failure"],
        "The journal read-back failed for a known agent call."
    );
    assert_eq!(
        handover["failed_call"]["journal_entry_id"],
        mismatched.id.to_string()
    );
    assert_eq!(handover["failed_call"]["seq"], mismatched.seq);
    assert!(
        handover["terminal_error"]
            .as_str()
            .is_some_and(|error| error.contains("AgentCallError: terminal failure"))
    );
    let Json(detail) = get_run(State(state.clone()), Path(run.id))
        .await
        .expect("run detail");
    assert!(matches!(
        detail.run.handover,
        Some(WorkflowRunHandover::ReconstructionFailed { .. })
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn uncaught_recorded_agent_failure_replays_without_provider_work_and_keeps_attribution() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"await agent("known failing call", {agent: "gateway", label: "recorded failure", maxAttempts: 1});"#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(WorkflowBudget::default()).expect("budget"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = serde_json::to_value(AgentCallRequest {
        agent: Some("gateway".into()),
        label: Some("recorded failure".into()),
        ..swage_workflow::fixtures::agent_call_request("known failing call".into())
    })
    .expect("request");
    let failed = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("journal intent");
    let recorded_error = "AgentCallError: recorded provider failure";
    storage
        .fail_workflow_journal_entry(failed.id, recorded_error)
        .await
        .expect("record failure");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::new()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    launch_existing_run(state.clone(), run, source.into(), None)
        .await
        .expect("launch replay");
    wait_for_terminal(&state, failed.run_id).await;
    let terminal = storage
        .get_workflow_run(failed.run_id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(terminal.state, "failed");
    assert!(
        terminal
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains(recorded_error))
    );
    assert!(provider.requests.lock().expect("requests").is_empty());
    let handover = terminal.handover.expect("attributed handover");
    assert_eq!(handover["classification"], "interrupted");
    assert_eq!(handover["failed_call"]["label"], "recorded failure");
    assert_eq!(
        handover["failed_call"]["journal_entry_id"],
        failed.id.to_string()
    );
    assert_eq!(handover["failed_call"]["error"], recorded_error);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_snapshot_led_closing_call_keeps_its_attributed_handover() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
            scripted_text_output("work one"),
            scripted_text_output("work two"),
            vec![swage_core::StreamChunk::Error {
                message: "closing provider failure".into(),
            }],
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let source = r#"
        await agent("work one", {agent: "gateway"});
        await agent("work two", {agent: "gateway"});
        await budgetSnapshot();
        await agent("closing lead segment", {
            agent: "gateway",
            label: "lead segment 4",
            maxAttempts: 1,
        });
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(3),
                per_route: Default::default(),
                max_total_tokens: Some(6),
                reserved_closing_tokens: Some(2),
                max_concurrent_agent_calls: Some(1),
            }),
        }),
    )
    .await
    .expect("start inline run");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "failed");
    let handover = run.handover.expect("attributed terminal handover");
    assert_eq!(handover["classification"], "interrupted");
    assert_eq!(handover["failed_call"]["label"], "lead segment 4");
    let call_error = handover["failed_call"]["error"]
        .as_str()
        .expect("failed call error");
    assert!(call_error.starts_with("AgentCallError:"));
    assert!(
        run.error_message
            .as_deref()
            .is_some_and(|error| error.contains(call_error))
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);
}
