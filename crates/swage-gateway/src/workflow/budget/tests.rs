use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, StartWorkflowRunRequest, WorkflowBudget, WorkflowBudgetLedger,
    WorkflowCallUsage, WorkflowJournalEntryKind, WorkflowJournalEntryStatus, WorkflowJournalResult,
    WorkflowRouteBudget, WorkflowRunEnding, WorkflowRunState, WorkflowUsageUnavailableReason,
};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, NewWorkflowScript, SessionStore, SqliteStorage,
    Storage, TopicStore, TurnStore, WorkflowJournalRecord, WorkflowStore,
};
use swage_workflow::{AgentCallRequest, AgentCallResult, journal_args_hash};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{
    LiveBudgetReading, TERMINAL_BUDGET_SEQUENCE, fallback_spent_from_journal,
    terminal_budget_accounting_from_journal, terminal_budget_reading, validate_budget,
};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::websocket::ServerEvent;
use crate::workflow::agent_call::resolve_agent_admission;
use crate::workflow::command_loop::{
    PARK_TIMER_THRESHOLD_MS, run_host_commands, run_host_commands_with_budget,
};
use crate::workflow::host::{HostCommand, HostCommandAdmission};
use crate::workflow::resumption::resume_run;
use crate::workflow::run_projection::get_run;
use crate::workflow::start::{source_hash, start_inline_run, start_saved_run};
use crate::workflow::test_support::{
    ScriptedRecordingProvider, dispatch_attempt, fallback_test_config, scripted_text_output,
    scripted_text_output_with_usage, terminal_account_of, wait_for_terminal, worker_turn,
};

#[tokio::test]
async fn declared_model_fallback_keeps_explicit_route_unknown_usage_gate() {
    let budget = WorkflowBudget {
        per_route: [("explicit".into(), Default::default())].into(),
        ..Default::default()
    };
    let mut accounting = super::RouteTokenBudgetState::default();
    accounting.note_unavailable_usage();
    accounting.ledger_mut("explicit").note_unavailable_usage();
    let admission = super::RouteAdmission {
        specialist: false,
        budget: Arc::new(budget),
        accounting: Arc::new(Mutex::new(accounting)),
    };

    let explicit = admission
        .admit(Some("explicit"), &super::CallSpend::default(), None, None)
        .await
        .unwrap_err();
    assert!(explicit.to_string().contains("BudgetUsageUnavailableError"));
    admission
        .admit(
            Some("unconfigured"),
            &super::CallSpend::default(),
            None,
            None,
        )
        .await
        .unwrap();
}

/// A fallback can choose a ledger other than the one that admitted
/// the first attempt. Its closing tokens still belong to the script.
#[tokio::test]
async fn a_specialist_fallback_cannot_spend_another_routes_closing_tokens() {
    let budget = WorkflowBudget {
        per_route: [(
            "closing".into(),
            WorkflowRouteBudget {
                max_total_tokens: Some(10),
                reserved_closing_tokens: Some(10),
            },
        )]
        .into(),
        ..Default::default()
    };
    let mut accounting = super::RouteTokenBudgetState::default();
    accounting.ledger_mut("closing").closing_limit = Some(10);
    let mut admission = super::RouteAdmission {
        specialist: true,
        budget: Arc::new(budget),
        accounting: Arc::new(Mutex::new(accounting)),
    };
    let spend = super::CallSpend::default();
    admission
        .admit(Some("other"), &spend, None, None)
        .await
        .unwrap();
    assert!(
        admission
            .admit(Some("closing"), &spend, None, None)
            .await
            .is_err()
    );
    admission.specialist = false;
    admission
        .admit(Some("closing"), &spend, None, None)
        .await
        .unwrap();
}

#[test]
fn budget_reserve_requires_a_total_token_ceiling() {
    let error = validate_budget(&WorkflowBudget {
        max_agent_calls: None,
        per_route: Default::default(),
        max_total_tokens: None,
        reserved_closing_tokens: Some(1),
        max_concurrent_agent_calls: None,
    })
    .expect_err("reserve without ceiling must be rejected");

    assert!(matches!(
        error.cause(),
        Some(swage_core::GatewayError::ValidationError(message))
            if message == "reserved_closing_tokens requires max_total_tokens"
    ));
}

#[test]
fn budget_reserve_cannot_exceed_total_token_ceiling() {
    let error = validate_budget(&WorkflowBudget {
        max_agent_calls: None,
        per_route: Default::default(),
        max_total_tokens: Some(10),
        reserved_closing_tokens: Some(11),
        max_concurrent_agent_calls: None,
    })
    .expect_err("reserve above ceiling must be rejected");

    assert!(matches!(
        error.cause(),
        Some(swage_core::GatewayError::ValidationError(message))
            if message == "reserved_closing_tokens cannot exceed max_total_tokens"
    ));
}

struct SettlementProvider {
    calls: AtomicUsize,
    pending_call_started: Arc<Notify>,
}

struct PendingWorkingProvider {
    calls: AtomicUsize,
    pending_calls: usize,
    pending_call_started: Arc<Notify>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for SettlementProvider {
    fn model_id(&self) -> &str {
        "settlement-model"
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
        _request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Box::pin(futures::stream::iter([
                swage_core::StreamChunk::Delta {
                    content: "settled".into(),
                },
                swage_core::StreamChunk::Usage(swage_core::TokenUsage::new(300_000, 100_000)),
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ]))
        } else {
            self.pending_call_started.notify_one();
            Box::pin(futures::stream::pending())
        }
    }
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for PendingWorkingProvider {
    fn model_id(&self) -> &str {
        "pending-working-model"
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
        _request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) < self.pending_calls {
            self.pending_call_started.notify_one();
            Box::pin(futures::stream::pending())
        } else {
            Box::pin(futures::stream::iter(scripted_text_output(
                "closing report",
            )))
        }
    }
}

struct WorkingBudgetScaffold {
    storage: Arc<SqliteStorage>,
    topic_id: Uuid,
    run_id: Uuid,
    state: AppState,
    pending_call_started: Arc<Notify>,
}

impl WorkingBudgetScaffold {
    async fn new(pending_calls: usize) -> Self {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let run = storage
            .create_workflow_run(NewWorkflowRun {
                source_hash: source_hash("return null"),
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            })
            .await
            .expect("run");
        let pending_call_started = Arc::new(Notify::new());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(PendingWorkingProvider {
                calls: AtomicUsize::new(0),
                pending_calls,
                pending_call_started: Arc::clone(&pending_call_started),
            }),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        Self {
            storage,
            topic_id: topic.id,
            run_id: run.id,
            state,
            pending_call_started,
        }
    }

    fn spawn(
        self,
        budget: WorkflowBudget,
        replay: Vec<WorkflowJournalRecord>,
        agent_calls: u32,
        spent_tokens: u64,
    ) -> (
        mpsc::UnboundedSender<HostCommand>,
        Arc<Notify>,
        tokio::task::JoinHandle<()>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(run_host_commands(
            self.state,
            self.run_id,
            self.topic_id,
            vec![],
            vec![],
            None,
            None,
            budget,
            replay,
            Arc::new(AtomicU32::new(agent_calls)),
            Arc::new(StdMutex::new(LiveBudgetReading {
                spent: spent_tokens,
                ..Default::default()
            })),
            Arc::new(Mutex::new(std::collections::HashMap::new())),
            CancellationToken::new(),
            PARK_TIMER_THRESHOLD_MS,
            rx,
        ));
        (tx, self.pending_call_started, task)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn configured_working_budget_admits_both_parallel_calls() {
    let scaffold = WorkingBudgetScaffold::new(2).await;
    let (tx, pending_call_started, task) = scaffold.spawn(
        WorkflowBudget {
            max_agent_calls: Some(2),
            per_route: Default::default(),
            max_total_tokens: Some(1_000),
            reserved_closing_tokens: Some(100),
            max_concurrent_agent_calls: Some(2),
        },
        vec![],
        0,
        0,
    );
    let request = |prompt: &str| AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request(prompt.into())
    };
    let first_cancellation = CancellationToken::new();
    let (first_reply, first_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("parallel one"),
        cancellation: first_cancellation.clone(),
        reply: first_reply,
    })
    .expect("first parallel call");
    pending_call_started.notified().await;

    let second_cancellation = CancellationToken::new();
    let (second_reply, second_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("parallel two"),
        cancellation: second_cancellation.clone(),
        reply: second_reply,
    })
    .expect("second parallel call");
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        pending_call_started.notified(),
    )
    .await
    .expect("both configured parallel calls reach the provider");

    first_cancellation.cancel();
    second_cancellation.cancel();
    assert!(first_receive.await.expect("first reply").is_err());
    assert!(second_receive.await.expect("second reply").is_err());
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn token_reservation_refuses_a_concurrent_call_at_admission() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::PendingProvider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: None,
            per_route: Default::default(),
            max_total_tokens: Some(1_000_000),
            reserved_closing_tokens: None,
            max_concurrent_agent_calls: Some(2),
        },
        vec![],
        Arc::new(AtomicU32::new(0)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let request = AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request("hold capacity".into())
    };
    let first_cancellation = CancellationToken::new();
    let (first_reply, first_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request.clone(),
        cancellation: first_cancellation.clone(),
        reply: first_reply,
    })
    .expect("first call");
    let second_cancellation = CancellationToken::new();
    let (second_reply, second_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request.clone(),
        cancellation: second_cancellation.clone(),
        reply: second_reply,
    })
    .expect("second call");
    let (third_reply, third_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request,
        cancellation: CancellationToken::new(),
        reply: third_reply,
    })
    .expect("third call");
    assert_eq!(
        third_receive.await.expect("reply").expect_err("refused"),
        "BudgetExceededError: token limit reached".into()
    );
    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let refusal = journal
        .iter()
        .find(|entry| entry.seq == 2)
        .expect("refusal is durable before its reply");
    assert_eq!(refusal.status, "failed");
    assert_eq!(
        refusal.error_message.as_deref(),
        Some("BudgetExceededError: token limit reached")
    );
    first_cancellation.cancel();
    second_cancellation.cancel();
    let first_error = first_receive
        .await
        .expect("first reply")
        .expect_err("cancelled after admission");
    let second_error = second_receive
        .await
        .expect("second reply")
        .expect_err("cancelled after admission");
    assert!(!first_error.to_string().starts_with("BudgetExceededError:"));
    assert!(!second_error.to_string().starts_with("BudgetExceededError:"));
    let settled_journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("settled journal");
    assert_eq!(settled_journal.len(), 3);
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn token_reservation_settlement_releases_estimate_and_retains_actual_spend() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let pending_call_started = Arc::new(Notify::new());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(SettlementProvider {
            calls: AtomicUsize::new(0),
            pending_call_started: Arc::clone(&pending_call_started),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let spent = Arc::default();
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: None,
            per_route: Default::default(),
            max_total_tokens: Some(1_000_000),
            reserved_closing_tokens: None,
            max_concurrent_agent_calls: Some(2),
        },
        vec![],
        Arc::new(AtomicU32::new(0)),
        Arc::clone(&spent),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let request = AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request("account usage".into())
    };
    let (first_reply, first_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request.clone(),
        cancellation: CancellationToken::new(),
        reply: first_reply,
    })
    .expect("settling call");
    let settled = first_receive
        .await
        .expect("first reply")
        .expect("first call");
    assert_eq!(settled.usage.known_total(), Some(400_000));
    assert_eq!(spent.lock().unwrap().spent, 400_000);

    let pending_cancellation = CancellationToken::new();
    let (second_reply, second_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request.clone(),
        cancellation: pending_cancellation.clone(),
        reply: second_reply,
    })
    .expect("call admitted after settlement");
    pending_call_started.notified().await;
    let (third_reply, third_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request,
        cancellation: CancellationToken::new(),
        reply: third_reply,
    })
    .expect("call competing with retained spend");
    assert_eq!(
        third_receive
            .await
            .expect("third reply")
            .expect_err("refused")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    pending_cancellation.cancel();
    assert!(second_receive.await.expect("second reply").is_err());
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn in_flight_working_reservations_do_not_consume_the_closing_partition() {
    let scaffold = WorkingBudgetScaffold::new(2).await;
    let (tx, pending_call_started, task) = scaffold.spawn(
        WorkflowBudget {
            max_agent_calls: Some(3),
            per_route: Default::default(),
            max_total_tokens: Some(6),
            reserved_closing_tokens: Some(2),
            max_concurrent_agent_calls: Some(4),
        },
        vec![],
        0,
        2,
    );
    let request = |prompt: &str| AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request(prompt.into())
    };
    let first_cancellation = CancellationToken::new();
    let (first_reply, first_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("working one"),
        cancellation: first_cancellation.clone(),
        reply: first_reply,
    })
    .expect("first working call");
    pending_call_started.notified().await;
    let second_cancellation = CancellationToken::new();
    let (second_reply, second_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("working two"),
        cancellation: second_cancellation.clone(),
        reply: second_reply,
    })
    .expect("second working call");
    pending_call_started.notified().await;

    let (transition_reply, transition_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("cross working boundary"),
        cancellation: CancellationToken::new(),
        reply: transition_reply,
    })
    .expect("wind-down transition");
    assert_eq!(
        transition_receive
            .await
            .expect("transition reply")
            .expect_err("working allowance exhausted")
            .to_string(),
        "BudgetWindDownError: working token allowance exhausted"
    );

    let (closing_reply, closing_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("closing report"),
        cancellation: CancellationToken::new(),
        reply: closing_reply,
    })
    .expect("closing call");
    assert_eq!(
        closing_receive
            .await
            .expect("closing reply")
            .expect("closing capacity remains")
            .output,
        Value::String("closing report".into())
    );

    first_cancellation.cancel();
    second_cancellation.cancel();
    assert!(first_receive.await.expect("first working reply").is_err());
    assert!(second_receive.await.expect("second working reply").is_err());
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn replayed_in_flight_working_reservations_leave_the_closing_partition_available() {
    let scaffold = WorkingBudgetScaffold::new(2).await;
    let storage = Arc::clone(&scaffold.storage);
    let run_id = scaffold.run_id;
    let request = |prompt: &str| AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request(prompt.into())
    };
    for (seq, prompt) in [(0, "working one"), (1, "working two")] {
        let request_json = serde_json::to_value(request(prompt)).expect("working request");
        storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id,
                seq,
                kind: "agent_call".into(),
                args_hash: journal_args_hash(&request_json),
                request: request_json,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("started working call");
    }
    let transition_request = request("cross working boundary");
    let transition_json = serde_json::to_value(&transition_request).expect("transition request");
    let transition = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id,
            seq: 2,
            kind: "wind_down".into(),
            args_hash: journal_args_hash(&transition_json),
            request: transition_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("wind-down intent");
    storage
        .complete_workflow_journal_entry(
            transition.id,
            serde_json::json!({
                "spent": 0,
                "remaining": 0,
                "working_remaining": 0,
                "closing_remaining": 2,
                "winding_down": true,
            }),
        )
        .await
        .expect("wind-down transition");
    let replay = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let (tx, pending_call_started, task) = scaffold.spawn(
        WorkflowBudget {
            max_agent_calls: Some(3),
            per_route: Default::default(),
            max_total_tokens: Some(6),
            reserved_closing_tokens: Some(2),
            max_concurrent_agent_calls: Some(4),
        },
        replay,
        2,
        0,
    );
    let first_cancellation = CancellationToken::new();
    let (first_reply, first_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("working one"),
        cancellation: first_cancellation.clone(),
        reply: first_reply,
    })
    .expect("first replayed working call");
    pending_call_started.notified().await;
    let second_cancellation = CancellationToken::new();
    let (second_reply, second_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("working two"),
        cancellation: second_cancellation.clone(),
        reply: second_reply,
    })
    .expect("second replayed working call");
    pending_call_started.notified().await;

    let (transition_reply, transition_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: transition_request,
        cancellation: CancellationToken::new(),
        reply: transition_reply,
    })
    .expect("replay wind-down transition");
    assert_eq!(
        transition_receive
            .await
            .expect("transition reply")
            .expect_err("recorded wind-down signal")
            .to_string(),
        "BudgetWindDownError: working token allowance exhausted"
    );

    let (closing_reply, closing_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("closing report"),
        cancellation: CancellationToken::new(),
        reply: closing_reply,
    })
    .expect("closing call");
    assert_eq!(
        closing_receive
            .await
            .expect("closing reply")
            .expect("closing capacity remains")
            .output,
        Value::String("closing report".into())
    );

    first_cancellation.cancel();
    second_cancellation.cancel();
    assert!(first_receive.await.expect("first working reply").is_err());
    assert!(second_receive.await.expect("second working reply").is_err());
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn replayed_started_calls_hold_token_reservations_until_settlement() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request("resume work".into())
    };
    let request_json = serde_json::to_value(&request).expect("request");
    for seq in 0..2 {
        storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq,
                kind: "agent_call".into(),
                args_hash: journal_args_hash(&request_json),
                request: request_json.clone(),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("started call");
    }
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::PendingProvider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: None,
            per_route: Default::default(),
            max_total_tokens: Some(1_000_000),
            reserved_closing_tokens: None,
            max_concurrent_agent_calls: Some(2),
        },
        replay,
        Arc::new(AtomicU32::new(2)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let first_cancellation = CancellationToken::new();
    let (first_reply, first_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request.clone(),
        cancellation: first_cancellation.clone(),
        reply: first_reply,
    })
    .expect("first replay");
    let second_cancellation = CancellationToken::new();
    let (second_reply, second_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request.clone(),
        cancellation: second_cancellation.clone(),
        reply: second_reply,
    })
    .expect("second replay");
    let (third_reply, third_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request,
        cancellation: CancellationToken::new(),
        reply: third_reply,
    })
    .expect("new call");
    assert_eq!(
        third_receive
            .await
            .expect("third reply")
            .expect_err("refused")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    first_cancellation.cancel();
    second_cancellation.cancel();
    assert!(first_receive.await.expect("first reply").is_err());
    assert!(second_receive.await.expect("second reply").is_err());
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_latches_wind_down_only_after_a_started_working_call_settles() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let working_request = AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request("resume working call".into())
    };
    let working_json = serde_json::to_value(&working_request).expect("working request");
    storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&working_json),
            request: working_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("started working call");
    let snapshot_request = serde_json::json!({ "budget": "snapshot" });
    let snapshot = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "budget".into(),
            args_hash: journal_args_hash(&snapshot_request),
            request: snapshot_request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("snapshot intent");
    storage
        .complete_workflow_journal_entry(
            snapshot.id,
            serde_json::json!({
                "spent": 0,
                "remaining": 4,
                "working_remaining": 0,
                "closing_remaining": 2,
                "winding_down": true,
            }),
        )
        .await
        .expect("snapshot transition");
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output("resumed work"),
            scripted_text_output("closing report"),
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
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: Some(3),
            per_route: Default::default(),
            max_total_tokens: Some(6),
            reserved_closing_tokens: Some(2),
            max_concurrent_agent_calls: Some(1),
        },
        replay,
        Arc::new(AtomicU32::new(1)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let (work_reply, work_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: working_request,
        cancellation: CancellationToken::new(),
        reply: work_reply,
    })
    .expect("replay working call");
    // The script read its budget with the call in flight, or the reading
    // could not have finished first.
    let (snapshot_reply, snapshot_receive) = oneshot::channel();
    tx.send(HostCommand::BudgetSnapshot {
        reply: snapshot_reply,
    })
    .expect("replay snapshot");
    assert_eq!(
        work_receive
            .await
            .expect("working reply")
            .expect("working result")
            .output,
        Value::String("resumed work".into())
    );
    assert_eq!(
        snapshot_receive
            .await
            .expect("snapshot reply")
            .expect("snapshot result")["winding_down"],
        true
    );
    let closing_request = AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request("closing call".into())
    };
    let (closing_reply, closing_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: closing_request.clone(),
        cancellation: CancellationToken::new(),
        reply: closing_reply,
    })
    .expect("closing call");
    assert_eq!(
        closing_receive
            .await
            .expect("closing reply")
            .expect("closing result")
            .output,
        Value::String("closing report".into())
    );
    let (beyond_reply, beyond_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: closing_request,
        cancellation: CancellationToken::new(),
        reply: beyond_reply,
    })
    .expect("beyond closing call");
    assert_eq!(
        beyond_receive
            .await
            .expect("beyond reply")
            .expect_err("closing capacity exhausted")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    drop(tx);
    task.await.expect("host loop");
    assert_eq!(provider.requests.lock().expect("requests").len(), 2);
}

async fn assert_replayed_wind_down_transition(completed_transition: bool) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = |prompt: &str| AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request(prompt.into())
    };
    let work_request = request("completed work");
    let work_json = serde_json::to_value(&work_request).expect("work request");
    let work = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&work_json),
            request: work_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("work intent");
    storage
        .complete_workflow_journal_entry(
            work.id,
            serde_json::to_value(AgentCallResult {
                output: Value::String("completed work".into()),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 1,
                    output_tokens: 1,
                },
                working_directory: None,
                served_model: None,
                served_family: None,
                provider_route: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
                worktree: None,
            })
            .expect("work result"),
        )
        .await
        .expect("completed work");
    let transition_request = request("cross working boundary");
    let transition_json = serde_json::to_value(&transition_request).expect("transition request");
    let transition = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "wind_down".into(),
            args_hash: journal_args_hash(&transition_json),
            request: transition_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("wind-down intent");
    if completed_transition {
        storage
            .complete_workflow_journal_entry(
                transition.id,
                serde_json::json!({
                    // Model the raced durable reading: the completed work
                    // settled before the transition but was omitted here.
                    "spent": 0,
                    "remaining": 0,
                    "working_remaining": 0,
                    "closing_remaining": 2,
                    "winding_down": true,
                }),
            )
            .await
            .expect("completed wind-down transition");
    }
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "closing report",
        )])),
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
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: Some(3),
            per_route: Default::default(),
            max_total_tokens: Some(6),
            reserved_closing_tokens: Some(2),
            max_concurrent_agent_calls: Some(1),
        },
        replay,
        Arc::new(AtomicU32::new(1)),
        Arc::new(StdMutex::new(LiveBudgetReading {
            spent: 2,
            ..Default::default()
        })),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));

    let (work_reply, work_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: work_request,
        cancellation: CancellationToken::new(),
        reply: work_reply,
    })
    .expect("replay completed work");
    assert_eq!(
        work_receive
            .await
            .expect("work reply")
            .expect("recorded work")
            .output,
        Value::String("completed work".into())
    );
    let (transition_reply, transition_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: transition_request,
        cancellation: CancellationToken::new(),
        reply: transition_reply,
    })
    .expect("replay wind-down transition");
    assert_eq!(
        transition_receive
            .await
            .expect("transition reply")
            .expect_err("working partition exhausted")
            .to_string(),
        "BudgetWindDownError: working token allowance exhausted"
    );
    let closing_request = request("closing report");
    let (closing_reply, closing_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: closing_request.clone(),
        cancellation: CancellationToken::new(),
        reply: closing_reply,
    })
    .expect("closing call");
    assert_eq!(
        closing_receive
            .await
            .expect("closing reply")
            .expect("closing result")
            .output,
        Value::String("closing report".into())
    );
    let (beyond_reply, beyond_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: closing_request,
        cancellation: CancellationToken::new(),
        reply: beyond_reply,
    })
    .expect("past closing call");
    assert_eq!(
        beyond_receive
            .await
            .expect("past closing reply")
            .expect_err("closing partition exhausted")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    drop(tx);
    task.await.expect("host loop");

    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal after replay");
    let transitions = journal
        .iter()
        .filter(|entry| entry.kind == "wind_down")
        .collect::<Vec<_>>();
    assert_eq!(transitions.len(), 1, "transition completes in place");
    assert_eq!(transitions[0].status, "completed");
    if !completed_transition {
        assert_eq!(transitions[0].result.as_ref().unwrap()["spent"], 2);
    }
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_reconstructs_closing_limit_when_transition_reading_omits_settled_work() {
    assert_replayed_wind_down_transition(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_completes_a_started_wind_down_transition_once() {
    assert_replayed_wind_down_transition(false).await;
}

/// A fallback wind-down whose completion did not land is finished against
/// the fallback ledger after a restart, even where the call now resolves
/// to a route with its own budget.
#[tokio::test(flavor = "multi_thread")]
async fn replay_completes_a_fallback_wind_down_on_the_fallback_ledger() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let transition_request = AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request("cross working boundary".into())
    };
    let transition_json = serde_json::to_value(&transition_request).expect("transition request");
    storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "wind_down".into(),
            args_hash: journal_args_hash(&transition_json),
            request: transition_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("fallback wind-down intent");
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::new()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let config = swage_config::ResolvedConfig {
        providers: swage_config::ProviderCatalogConfig {
            default: "alpha-route".into(),
            entries: [(
                "alpha-route".into(),
                swage_config::ProviderEndpointConfig::default(),
            )]
            .into_iter()
            .collect(),
        },
        models: swage_config::ModelCatalogConfig {
            default: "alpha".into(),
            entries: [(
                "alpha".into(),
                swage_config::ModelEndpointConfig {
                    provider_id: "alpha-route".into(),
                    model_id: "alpha".into(),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_total_tokens": 6,
        "reserved_closing_tokens": 2,
        "per_route": {
            "alpha-route": {"max_total_tokens": 10, "reserved_closing_tokens": 3}
        }
    }))
    .expect("route budget");
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget,
        replay,
        Arc::new(AtomicU32::new(0)),
        Arc::new(StdMutex::new(LiveBudgetReading::default())),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: transition_request,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("replay wind-down transition");
    assert_eq!(
        receive
            .await
            .expect("transition reply")
            .expect_err("working partition exhausted")
            .to_string(),
        "BudgetWindDownError: working token allowance exhausted"
    );
    drop(tx);
    task.await.expect("host loop");

    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal after replay");
    let transition = journal
        .iter()
        .find(|entry| entry.kind == "wind_down")
        .expect("wind-down entry");
    assert_eq!(transition.status, "completed");
    let reading = transition.result.as_ref().expect("reading");
    assert_eq!(
        reading["ledger"],
        serde_json::to_value(WorkflowBudgetLedger::Fallback).expect("ledger"),
        "recorded against the ledger whose wind-down began"
    );
    assert_eq!(
        reading["closing_remaining"], 2,
        "the fallback ledger's reserve"
    );
    assert_eq!(reading["closing_limit"], Value::Null);
    assert!(provider.requests.lock().expect("requests").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn replayed_started_closing_call_keeps_its_reserved_partition() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = |prompt: &str| AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request(prompt.into())
    };
    let work_request = request("completed work");
    let work_json = serde_json::to_value(&work_request).expect("work request");
    let work = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&work_json),
            request: work_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("work intent");
    storage
        .complete_workflow_journal_entry(
            work.id,
            serde_json::to_value(AgentCallResult {
                output: Value::String("completed work".into()),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 1,
                    output_tokens: 1,
                },
                working_directory: None,
                served_model: None,
                served_family: None,
                provider_route: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
                worktree: None,
            })
            .expect("work result"),
        )
        .await
        .expect("completed work");
    let snapshot_request = serde_json::json!({ "budget": "snapshot" });
    let snapshot = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "budget".into(),
            args_hash: journal_args_hash(&snapshot_request),
            request: snapshot_request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("snapshot intent");
    storage
        .complete_workflow_journal_entry(
            snapshot.id,
            serde_json::json!({
                "spent": 2,
                "remaining": 2,
                "working_remaining": 0,
                "closing_remaining": 2,
                "winding_down": true,
            }),
        )
        .await
        .expect("snapshot transition");
    let closing_request = request("started closing call");
    let closing_json = serde_json::to_value(&closing_request).expect("closing request");
    storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 2,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&closing_json),
            request: closing_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("started closing call");
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "resumed closing report",
        )])),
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
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: Some(3),
            per_route: Default::default(),
            max_total_tokens: Some(6),
            reserved_closing_tokens: Some(2),
            max_concurrent_agent_calls: Some(1),
        },
        replay,
        Arc::new(AtomicU32::new(2)),
        Arc::new(StdMutex::new(LiveBudgetReading {
            spent: 2,
            ..Default::default()
        })),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let (work_reply, work_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: work_request,
        cancellation: CancellationToken::new(),
        reply: work_reply,
    })
    .expect("completed work replay");
    assert_eq!(
        work_receive
            .await
            .expect("work reply")
            .expect("work result")
            .output,
        Value::String("completed work".into())
    );
    let (snapshot_reply, snapshot_receive) = oneshot::channel();
    tx.send(HostCommand::BudgetSnapshot {
        reply: snapshot_reply,
    })
    .expect("snapshot replay");
    snapshot_receive
        .await
        .expect("snapshot reply")
        .expect("snapshot result");
    let (closing_reply, closing_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: closing_request,
        cancellation: CancellationToken::new(),
        reply: closing_reply,
    })
    .expect("closing replay");
    assert_eq!(
        closing_receive
            .await
            .expect("closing reply")
            .expect("closing result")
            .output,
        Value::String("resumed closing report".into())
    );
    let (beyond_reply, beyond_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        resolved_working_directory: None,
        request: request("past closing partition"),
        cancellation: CancellationToken::new(),
        reply: beyond_reply,
    })
    .expect("beyond closing call");
    assert_eq!(
        beyond_receive
            .await
            .expect("beyond reply")
            .expect_err("closing capacity exhausted")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    drop(tx);
    task.await.expect("host loop");
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        1,
        "completed provider work was not duplicated"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_run_excludes_journalled_refusal_from_agent_call_count() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = "try {
            await agent('must not execute', {agent: 'gateway', maxAttempts: 1});
            throw new Error('the recorded refusal was lost');
        } catch (error) {
            if (error.name !== 'BudgetExceededError') throw error;
        }
        return await agent('does execute', {agent: 'gateway'});";
    let budget = WorkflowBudget {
        max_agent_calls: Some(1),
        per_route: Default::default(),
        max_total_tokens: Some(1_000_000),
        reserved_closing_tokens: None,
        max_concurrent_agent_calls: Some(4),
    };
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(&budget).expect("budget"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = AgentCallRequest {
        agent: Some("gateway".into()),
        ..swage_workflow::fixtures::agent_call_request("must not execute".into())
    };
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("interrupt run");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![
            swage_core::StreamChunk::Delta {
                content: "admitted".into(),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    super::record_agent_budget_refusal(
        &state,
        run.id,
        0,
        &request,
        "BudgetExceededError: agent call limit reached",
    )
    .await
    .expect("refuse call");
    let refused = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal")
        .remove(0);
    let _resumed = resume_run(State(state.clone()), Path(run.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, run.id).await;
    let resumed = storage
        .get_workflow_run(run.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        resumed.state, "completed",
        "resume failed: {:?}",
        resumed.error_message
    );
    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    assert_eq!(journal.len(), 3);
    assert_eq!(journal[0].id, refused.id);
    assert_eq!(journal[1].kind, "agent_call");
    assert_eq!(journal[1].status, "completed");
}

#[tokio::test(flavor = "multi_thread")]
async fn inline_run_without_reserve_keeps_hard_ceiling_behaviour() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(
            ["one", "two", "three"].map(scripted_text_output),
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
        for (let i = 0; i < 3; i += 1) await agent(`work ${i}`, {agent: "gateway"});
        try { await agent("past ceiling", {agent: "gateway"}); }
        catch (error) { return error.name; }
        return "unexpected";
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: None,
                per_route: Default::default(),
                max_total_tokens: Some(6),
                reserved_closing_tokens: None,
                max_concurrent_agent_calls: Some(4),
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
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    assert_eq!(
        run.final_output,
        Some(serde_json::json!("BudgetExceededError"))
    );
    assert_eq!(run.budget["reserved_closing_tokens"], Value::Null);
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    assert!(!journal.iter().any(|entry| entry.kind == "wind_down"));
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .expect("terminal budget entry");
    let reading = terminal.result.as_ref().expect("terminal budget reading");
    assert_eq!(reading["spent"], 6);
    assert_eq!(reading["remaining"], 0);
    assert!(reading["closing_remaining"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
async fn budget_snapshot_funds_the_following_closing_segment_from_the_reserve() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(
            ["work one", "work two", "the real closing report"].map(scripted_text_output),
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
        await agent("work one", {agent: "gateway"});
        await agent("work two", {agent: "gateway"});
        const beforeClosing = await budgetSnapshot();
        const closingReport = await agent("closing lead segment", {
            agent: "gateway",
            label: "lead segment 4",
        });
        const afterClosing = await budgetSnapshot();
        return {
            stopped_reason: "wind-down",
            closing_report: closingReport,
            before_closing: beforeClosing,
            after_closing: afterClosing,
        };
    "#;
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "snapshot-led closing segment".into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(3),
                per_route: Default::default(),
                max_total_tokens: Some(8),
                reserved_closing_tokens: Some(4),
                max_concurrent_agent_calls: Some(1),
            }),
        }),
    )
    .await
    .expect("start saved run");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let output = run.final_output.as_ref().expect("real closing output");
    assert_eq!(output["stopped_reason"], "wind-down");
    assert_eq!(output["closing_report"], "the real closing report");
    assert_eq!(output["before_closing"]["winding_down"], true);
    assert_eq!(output["before_closing"]["working_remaining"], 0);
    assert_eq!(output["before_closing"]["closing_remaining"], 4);
    assert_eq!(output["after_closing"]["closing_remaining"], 2);
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("terminal budget journal");
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .expect("terminal budget entry");
    let reading = terminal.result.as_ref().expect("terminal budget reading");
    assert_eq!(reading["spent"], 6);
    assert_eq!(reading["remaining"], 2);
    assert_eq!(reading["closing_remaining"], 2);

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _ = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;
    let replayed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(replayed.state, "completed");
    assert_eq!(replayed.final_output.as_ref(), Some(output));
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn finalisation_replaces_an_old_terminal_budget_reading() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(
            ["working one", "working two", "closing report"].map(scripted_text_output),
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
        await agent("working one", {agent: "gateway"});
        await agent("working two", {agent: "gateway"});
        try { await agent("cross working boundary", {agent: "gateway"}); } catch (_) {}
        return await agent("closing report", {agent: "gateway"});
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(4),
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

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("independent journal read-back");
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .expect("terminal budget entry");
    assert_eq!(terminal.status, "completed");
    assert_eq!(terminal.result.as_ref().unwrap()["closing_remaining"], 0);
    assert_eq!(terminal.result.as_ref().unwrap()["spent"], 6);
    assert_eq!(terminal.result.as_ref().unwrap()["remaining"], 0);
    let terminal_id = terminal.id;

    // The stored entry deliberately disagrees with the engine. Finalisation
    // must store the engine reading even when no new calls settled.
    storage
        .with_conn(move |connection| {
            connection.execute_batch(&format!(
                "UPDATE workflow_journal SET result_json = '{{\"spent\":6,\"remaining\":0,\"closing_remaining\":99,\"usage_unavailable_calls\":0}}' WHERE id = '{terminal_id}';"
            ))?;
            Ok(())
        })
        .await
        .expect("replace stored terminal reading");
    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _ = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;

    let bad_entry_id = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal after replay")
        .into_iter()
        .find(|entry| entry.kind == "agent_call")
        .expect("agent call beside terminal reading")
        .id;
    storage
        .with_conn(move |connection| {
            connection.execute_batch(&format!(
                "UPDATE workflow_journal SET result_json = '{{\"input_tokens\":\"invalid\"}}' WHERE id = '{bad_entry_id}';"
            ))?;
            Ok(())
        })
        .await
        .expect("replace one stored result with an invalid shape");

    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("get run");
    let invalid = detail
        .journal
        .iter()
        .find(|entry| entry.id == bad_entry_id)
        .expect("invalid entry remains in run detail");
    assert_eq!(invalid.result, None);
    let replayed = detail
        .journal
        .iter()
        .find(|entry| entry.kind == WorkflowJournalEntryKind::TerminalBudget)
        .expect("projected terminal budget entry");
    assert!(matches!(
        replayed.result,
        Some(WorkflowJournalResult::TerminalBudget {
            closing_remaining: Some(0),
            ..
        })
    ));
    assert_eq!(
        detail
            .journal
            .iter()
            .filter(|entry| entry.kind == WorkflowJournalEntryKind::TerminalBudget)
            .count(),
        1
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_ending_write_settles_nothing_until_it_is_written_with_the_old_budget_intent() {
    let (state, storage) = crate::workflow::test_support::workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "return { settled: true };";
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = route_test_request("an unfinished worker", Some("alpha"));
    journal_routed_agent_call(&storage, run.id, 0, &request, "alpha-route", None).await;
    let old_budget = storage
        .create_workflow_journal_intent(super::terminal_budget_intent(run.id))
        .await
        .expect("terminal intent left by an older gateway");
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER reject_terminal_budget_completion
                 BEFORE UPDATE OF status ON workflow_journal
                 WHEN OLD.kind = 'terminal_budget' AND NEW.status = 'completed'
                 BEGIN SELECT RAISE(FAIL, 'injected terminal audit failure'); END;",
            )
        })
        .await
        .expect("interrupt finalisation after worker settlement");

    let mut events = state.broadcast.subscribe();
    crate::workflow::engine_supervision::launch_existing_run(
        state.clone(),
        run.clone(),
        source.into(),
        None,
    )
    .await
    .expect("launch");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            match events.recv().await {
                Ok(crate::websocket::ServerEvent::WorkflowRunUpdated { run_id })
                    if run_id == run.id => {}
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(error) => panic!("broadcast closed: {error}"),
            }
            let journal = storage.list_workflow_journal(run.id).await.unwrap();
            if journal.len() == 2 {
                return;
            }
        }
    })
    .await
    .expect("open views are told the ending is still being written");
    let settling = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(settling.state, "running");
    assert!(settling.terminal_account.is_none());
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    assert_eq!(journal.len(), 2);
    assert!(journal.iter().all(|entry| entry.status == "started"));

    storage
        .with_conn(|connection| {
            connection.execute_batch("DROP TRIGGER reject_terminal_budget_completion")
        })
        .await
        .expect("restore durable writes");
    wait_for_terminal(&state, run.id).await;

    let run = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    assert_eq!(run.state, "completed");
    assert_eq!(run.final_output, Some(serde_json::json!({"settled": true})));
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    assert_eq!(journal[0].status, "failed");
    let terminal = &journal[1];
    assert_eq!(terminal.id, old_budget.id);
    assert_eq!(terminal.status, "completed");
    assert_eq!(terminal.result.as_ref().unwrap()["spent"], 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumption_refreshes_a_terminal_reading_that_predates_new_worker_spend() {
    let (state, storage) = crate::workflow::test_support::workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let source = "return null;";
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let old_budget = storage
        .create_workflow_journal_intent(super::terminal_budget_intent(run.id))
        .await
        .expect("terminal intent");
    storage
        .complete_workflow_journal_entry(old_budget.id, serde_json::json!({"spent": 0}))
        .await
        .expect("reading left by an interrupted finalisation");
    journal_routed_agent_call(
        &storage,
        run.id,
        0,
        &route_test_request("settled after restart", Some("alpha")),
        "alpha-route",
        Some(3),
    )
    .await;
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .unwrap();
    resume_run(State(state.clone()), Path(run.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, run.id).await;
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    let terminal = journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .unwrap();
    assert_eq!(terminal.id, old_budget.id);
    assert_eq!(terminal.result.as_ref().unwrap()["spent"], 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_workflow_calls_project_recorded_spend_and_resolved_effort() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let mut config = fallback_test_config();
    config
        .models
        .entries
        .get_mut("pinned")
        .unwrap()
        .capabilities
        .effort = Some(swage_core::EffortCapability::None);
    config
        .models
        .entries
        .get_mut("fallback")
        .unwrap()
        .capabilities
        .effort = Some(swage_core::EffortCapability::Levels {
        levels: vec![swage_core::Effort::Low],
        can_disable: false,
    });
    let no_usage = vec![
        swage_core::StreamChunk::Delta {
            content: "not JSON".into(),
        },
        swage_core::StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: StdMutex::new(
            [
                scripted_text_output_with_usage("not JSON", 3, 1),
                no_usage.clone(),
                scripted_text_output_with_usage("not JSON", 2, 1),
                no_usage,
                scripted_text_output_with_usage("not JSON", 0, 0),
            ]
            .into(),
        ),
        requests: StdMutex::new(Vec::new()),
    });
    let inner: Arc<dyn swage_provider::LlmProvider> = provider.clone();
    let recorded_provider = swage_provider::retry::RetryProvider::with_defaults(inner);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(recorded_provider),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let mut events = state.broadcast.subscribe();
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                for (const [label, model, maxAttempts] of [
                    ["known", "pinned", 1], ["unknown", "fallback", 1],
                    ["partial", "pinned", 2], ["zero", "pinned", 1]
                ]) {
                    await agent(label, {
                        label, model, maxAttempts, effort: "high",
                        schema: {type: "object"}
                    });
                }
                return await budgetSnapshot();
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start workflow");
    let read_worker_events = async {
        let mut broadcasts = std::collections::HashMap::new();
        while broadcasts.len() < 4 {
            if let ServerEvent::WorkflowEntryCompleted { event } =
                events.recv().await.expect("workflow broadcast")
                && event.run_id == started.id
                && event.entry.kind == WorkflowJournalEntryKind::AgentCall
            {
                broadcasts.insert(event.entry.id, event.entry);
            }
        }
        broadcasts
    };
    let (_, broadcasts) = tokio::join!(
        wait_for_terminal(&state, started.id),
        tokio::time::timeout(std::time::Duration::from_secs(45), read_worker_events),
    );
    let broadcasts = broadcasts.expect("four worker settlement events");

    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(
        detail.run.state,
        WorkflowRunState::Completed,
        "{:?}",
        detail.run.error_message
    );
    let budget = detail.run.final_output.expect("workflow budget snapshot");
    assert_eq!(budget["spent"], 7);
    assert_eq!(budget["usage_unavailable_calls"], 2);

    for (label, expected_usage, effort) in [
        (
            "known",
            WorkflowCallUsage::RecordedSpend {
                tokens: 4,
                incomplete: false,
            },
            None,
        ),
        (
            "unknown",
            WorkflowCallUsage::Unavailable {
                reason: WorkflowUsageUnavailableReason::CallDidNotSettle,
            },
            Some(swage_core::Effort::Low),
        ),
        (
            "partial",
            WorkflowCallUsage::RecordedSpend {
                tokens: 3,
                incomplete: true,
            },
            None,
        ),
        (
            "zero",
            WorkflowCallUsage::RecordedSpend {
                tokens: 0,
                incomplete: false,
            },
            None,
        ),
    ] {
        let entry = detail
            .journal
            .iter()
            .find(|entry| entry.label.as_deref() == Some(label))
            .expect("worker journal entry");
        assert_eq!(entry.status, WorkflowJournalEntryStatus::Failed);
        let worker = entry.agent_call.as_ref().expect("worker details");
        assert_eq!(worker.usage, expected_usage, "{label}");
        let dispatch = worker.dispatch.as_ref().expect("dispatch");
        assert_eq!(dispatch.requested_effort, Some(swage_core::Effort::High));
        assert_eq!(dispatch.attempts.len(), 1);
        assert!(
            dispatch
                .attempts
                .iter()
                .all(|attempt| attempt.turn_id.is_some() && attempt.effort == effort)
        );
        let broadcast = &broadcasts[&entry.id];
        assert_eq!(broadcast.status, WorkflowJournalEntryStatus::Failed);
        assert_eq!(
            broadcast.agent_call.as_ref().unwrap().usage,
            expected_usage,
            "{label}"
        );
    }

    let requests = provider.requests.lock().expect("provider requests");
    assert_eq!(requests.len(), 5);
    assert_eq!(
        requests[0].effort.as_ref().unwrap().control,
        swage_core::EffortControl::Omitted
    );
    assert_eq!(
        requests[1].effort.as_ref().unwrap().control,
        swage_core::EffortControl::Level {
            level: swage_core::Effort::Low
        }
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn attempt_five_snapshot_enters_wind_down_through_the_consumer_expression() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
            scripted_text_output_with_usage("working segment", 12_000, 164),
            scripted_text_output_with_usage("the real closing report", 2_000, 500),
            scripted_text_output("leaked working capacity"),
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
        await agent("working segment", {agent: "gateway"});
        const snapshot = await budgetSnapshot();
        const closingAllowance = 5000;
        const windingDown =
            snapshot.remaining !== null && snapshot.remaining <= closingAllowance;
        if (!windingDown) throw new Error("consumer did not enter wind-down");
        const closingReport = await agent("closing lead segment", {agent: "gateway"});
        let beyondClosing = null;
        try { await agent("past closing partition", {agent: "gateway"}); }
        catch (error) { beyondClosing = error.name; }
        return {
            stopped_reason: "wind-down",
            closing_report: closingReport,
            beyond_closing: beyondClosing,
            snapshot,
            live_after_closing: budget.remaining(),
            after_closing: await budgetSnapshot(),
        };
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(6),
                per_route: Default::default(),
                max_total_tokens: Some(18_000),
                reserved_closing_tokens: Some(5_000),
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
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let output = run.final_output.expect("real closing output");
    assert_eq!(output["stopped_reason"], "wind-down");
    assert_eq!(output["closing_report"], "the real closing report");
    assert_eq!(output["beyond_closing"], "BudgetExceededError");
    assert_eq!(output["snapshot"]["spent"], 12_164);
    assert_eq!(output["snapshot"]["remaining"], 5_000);
    assert_eq!(output["snapshot"]["working_remaining"], 0);
    assert_eq!(output["snapshot"]["closing_remaining"], 5_000);
    assert_eq!(output["after_closing"]["remaining"], 2_500);
    assert_eq!(
        output["live_after_closing"],
        output["after_closing"]["remaining"]
    );
    assert_eq!(output["after_closing"]["working_remaining"], 0);
    assert_eq!(output["after_closing"]["closing_remaining"], 2_500);
    assert_eq!(provider.requests.lock().expect("requests").len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshot_led_closing_calls_remain_bounded_by_the_closing_partition() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
            scripted_text_output("work one"),
            scripted_text_output("work two"),
            scripted_text_output_with_usage("work three", 2, 1),
            scripted_text_output("closing report"),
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
        await agent("work three", {agent: "gateway"});
        const snapshot = await budgetSnapshot();
        const liveAtWindDown = budget.remaining();
        const closingReport = await agent("closing lead segment", {agent: "gateway"});
        let beyondClosing = null;
        try { await agent("past closing capacity", {agent: "gateway"}); }
        catch (error) { beyondClosing = error.name; }
        return {
            snapshot, liveAtWindDown, closingReport, beyondClosing,
            liveAfterClosing: budget.remaining(),
            finalSnapshot: await budgetSnapshot()
        };
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(5),
                per_route: Default::default(),
                max_total_tokens: Some(10),
                reserved_closing_tokens: Some(3),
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
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let output = run.final_output.expect("output");
    assert_eq!(output["snapshot"]["winding_down"], true);
    assert_eq!(output["snapshot"]["spent"], 7);
    assert_eq!(output["snapshot"]["remaining"], 3);
    assert_eq!(output["liveAtWindDown"], output["snapshot"]["remaining"]);
    assert_eq!(output["snapshot"]["working_remaining"], 0);
    assert_eq!(output["snapshot"]["closing_remaining"], 3);
    assert_eq!(output["closingReport"], "closing report");
    assert_eq!(output["beyondClosing"], "BudgetExceededError");
    assert_eq!(output["finalSnapshot"]["winding_down"], true);
    assert_eq!(output["finalSnapshot"]["spent"], 9);
    assert_eq!(output["finalSnapshot"]["remaining"], 1);
    assert_eq!(
        output["liveAfterClosing"],
        output["finalSnapshot"]["remaining"]
    );
    assert_eq!(output["finalSnapshot"]["working_remaining"], 0);
    assert_eq!(output["finalSnapshot"]["closing_remaining"], 1);
    assert_eq!(provider.requests.lock().expect("requests").len(), 4);
}

#[tokio::test(flavor = "multi_thread")]
async fn saved_run_winds_down_into_reserve_and_replays_the_boundary() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(
            [
                "work one",
                "work two",
                "work three",
                "closing one",
                "closing two",
                "closing three",
            ]
            .map(scripted_text_output),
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
        const burst = [0, 1, 2, 3].map((i) =>
            agentStart(`work ${i}`, {agent: "gateway"})
        );
        const burstResults = await Promise.all(
            burst.map((handle) => handle.result.catch((error) => error.name))
        );
        const signal = burstResults[3];
        const liveAfterRefusal = budget.remaining();
        const snapshot = await budgetSnapshot();
        const closing = [
            await agent("closing one", {agent: "gateway"}),
            await agent("closing two", {agent: "gateway"}),
            await agent("closing three", {agent: "gateway"}),
        ];
        let ceiling = null;
        try { await agent("past full ceiling", {agent: "gateway"}); }
        catch (error) { ceiling = error.name; }
        return {signal, liveAfterRefusal, snapshot, closing, ceiling};
    "#;
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "budget wind-down".into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("script");
    let budget = WorkflowBudget {
        max_agent_calls: None,
        per_route: Default::default(),
        max_total_tokens: Some(14),
        reserved_closing_tokens: Some(8),
        max_concurrent_agent_calls: Some(3),
    };
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: Some(budget.clone()),
        }),
    )
    .await
    .expect("start saved run");
    assert_eq!(started.budget, budget);
    wait_for_terminal(&state, started.id).await;

    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(
        detail.run.state,
        WorkflowRunState::Completed,
        "run error: {:?}",
        detail.run.error_message
    );
    let output = detail.run.final_output.as_ref().expect("output");
    assert_eq!(output["signal"], "BudgetWindDownError");
    assert_eq!(output["liveAfterRefusal"], output["snapshot"]["remaining"]);
    assert_eq!(output["snapshot"]["winding_down"], true);
    assert_eq!(output["snapshot"]["working_remaining"], 0);
    assert_eq!(output["snapshot"]["closing_remaining"], 8);
    assert_eq!(
        output["closing"],
        serde_json::json!(["closing one", "closing two", "closing three"])
    );
    assert_eq!(output["ceiling"], "BudgetExceededError");
    let wind_down = detail
        .journal
        .iter()
        .find(|entry| entry.kind == WorkflowJournalEntryKind::WindDown)
        .expect("wind-down journal entry");
    assert_eq!(wind_down.status, WorkflowJournalEntryStatus::Completed);
    assert!(matches!(
        wind_down.result,
        Some(WorkflowJournalResult::WindDown {
            ledger: WorkflowBudgetLedger::Fallback,
            winding_down: true,
            ..
        })
    ));
    assert_eq!(provider.requests.lock().unwrap().len(), 6);

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _ = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;
    let replayed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        replayed.state, "completed",
        "replay error: {:?}",
        replayed.error_message
    );
    let mut expected = output.clone();
    // The already-journalled snapshot replays verbatim. The live read
    // starts with the closing spend from the first run.
    expected["liveAfterRefusal"] = serde_json::json!(2);
    assert_eq!(replayed.final_output, Some(expected));
    assert_eq!(provider.requests.lock().unwrap().len(), 6);
    assert_eq!(
        storage
            .list_workflow_journal(started.id)
            .await
            .expect("journal")
            .iter()
            .filter(|entry| entry.kind == "wind_down")
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_refusal_transition_only_latches_wind_down_through_a_later_snapshot() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(
            ["work"].map(scripted_text_output),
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
        await agent("work", {agent: "gateway"});
        let refusal = null;
        try { await agent("cross working boundary", {agent: "gateway"}); }
        catch (error) { refusal = error.message; }
        let retriedRefusal = null;
        try { await agent("retry working boundary", {agent: "gateway"}); }
        catch (error) { retriedRefusal = error.message; }
        return {refusal, retriedRefusal, snapshot: await budgetSnapshot()};
    "#;
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "failed wind-down journal".into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("script");
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER reject_wind_down_insert
                 BEFORE INSERT ON workflow_journal
                 WHEN NEW.kind = 'wind_down'
                 BEGIN SELECT RAISE(FAIL, 'injected wind-down persistence failure'); END;",
            )
        })
        .await
        .expect("install failure trigger");

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(2),
                per_route: Default::default(),
                max_total_tokens: Some(4),
                reserved_closing_tokens: Some(2),
                max_concurrent_agent_calls: Some(1),
            }),
        }),
    )
    .await
    .expect("start saved run");
    wait_for_terminal(&state, started.id).await;

    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("run detail");
    let output = detail.run.final_output.expect("output");
    assert!(
        output["refusal"]
            .as_str()
            .is_some_and(|message| message.contains("injected wind-down persistence failure"))
    );
    assert!(
        output["retriedRefusal"]
            .as_str()
            .is_some_and(|message| message.contains("injected wind-down persistence failure"))
    );
    assert_eq!(output["snapshot"]["winding_down"], true);
    assert!(
        detail
            .journal
            .iter()
            .all(|entry| entry.kind != WorkflowJournalEntryKind::WindDown)
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_refusal_transition_completion_does_not_latch_on_replay() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(
            ["work"].map(scripted_text_output),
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
        await agent("work", {agent: "gateway"});
        let refusal = null;
        try { await agent("cross working boundary", {agent: "gateway"}); }
        catch (error) { refusal = error.message; }
        return {refusal, snapshot: await budgetSnapshot()};
    "#;
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "failed wind-down completion".into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("script");
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER reject_wind_down_completion
                 BEFORE UPDATE OF status ON workflow_journal
                 WHEN OLD.kind = 'wind_down' AND OLD.status = 'started'
                      AND NEW.status = 'completed'
                 BEGIN SELECT RAISE(FAIL, 'injected wind-down completion failure'); END;",
            )
        })
        .await
        .expect("install failure trigger");

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(2),
                per_route: Default::default(),
                max_total_tokens: Some(4),
                reserved_closing_tokens: Some(2),
                max_concurrent_agent_calls: Some(1),
            }),
        }),
    )
    .await
    .expect("start saved run");
    wait_for_terminal(&state, started.id).await;
    let first = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    let first_output = first.final_output.expect("output");
    assert!(
        first_output["refusal"]
            .as_str()
            .is_some_and(|message| message.contains("injected wind-down completion failure"))
    );
    assert_eq!(first_output["snapshot"]["winding_down"], true);
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let transition = journal
        .iter()
        .find(|entry| entry.kind == "wind_down")
        .expect("transition entry");
    assert_eq!(transition.status, "failed");
    assert!(
        transition
            .error_message
            .as_deref()
            .is_some_and(|message| message.contains("injected wind-down completion failure"))
    );
    let account = terminal_account_of(&storage, started.id).await;
    // The run caught the refusal and returned, so its account names a
    // return. The `wind_down` entry it left behind never completed, and a
    // failed entry is not the host's record of a crossing.
    assert!(matches!(account.ending, WorkflowRunEnding::Returned));

    storage
        .with_conn(|connection| {
            connection.execute_batch("DROP TRIGGER reject_wind_down_completion;")
        })
        .await
        .expect("remove failure trigger");
    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _ = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;
    let replayed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(replayed.state, "completed");
    assert_eq!(replayed.final_output.as_ref(), Some(&first_output));
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        1,
        "replay does not duplicate completed provider work"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn snapshot_transition_completion_retries_before_latching_on_resume() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(vec![
            scripted_text_output_with_usage("working segment", 1, 2),
            scripted_text_output("closing report"),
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
        await agent("working segment", {agent: "gateway"});
        const snapshot = await budgetSnapshot();
        const closing = await agent("closing report", {agent: "gateway"});
        let beyondClosing = null;
        try { await agent("past closing partition", {agent: "gateway"}); }
        catch (error) { beyondClosing = error.name; }
        return {snapshot, closing, beyondClosing};
    "#;
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "snapshot completion retry".into(),
            description: String::new(),
            source: source.into(),
            delivery_grant: None,
            captured_sources_grant: Default::default(),
            authoring_session_id: None,
            limits_handed_on: None,
            held_by: None,
        })
        .await
        .expect("script");
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER reject_budget_completion
                 BEFORE UPDATE OF status ON workflow_journal
                 WHEN OLD.kind = 'budget' AND OLD.status = 'started'
                      AND NEW.status = 'completed'
                 BEGIN SELECT RAISE(FAIL, 'injected budget completion failure'); END;",
            )
        })
        .await
        .expect("install failure trigger");

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: Some(3),
                per_route: Default::default(),
                max_total_tokens: Some(5),
                reserved_closing_tokens: Some(2),
                max_concurrent_agent_calls: Some(1),
            }),
        }),
    )
    .await
    .expect("start saved run");
    wait_for_terminal(&state, started.id).await;
    let first = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(first.state, "failed");
    assert!(
        first
            .error_message
            .as_deref()
            .is_some_and(|error| error.contains("injected budget completion failure"))
    );
    let first_journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let terminal = first_journal
        .iter()
        .find(|entry| entry.kind == "terminal_budget")
        .expect("failed run terminal budget entry");
    assert_eq!(terminal.status, "completed");
    assert_eq!(terminal.seq, TERMINAL_BUDGET_SEQUENCE);
    let snapshot = first_journal
        .iter()
        .find(|entry| entry.kind == "budget")
        .expect("snapshot intent");
    assert_eq!(snapshot.status, "failed");
    assert!(snapshot.termination.is_some());

    // Recreate the crash window after the completion write failed and
    // before run settlement closed the snapshot. The terminal budget audit
    // can already have landed in that window.
    storage
        .with_conn(|connection| {
            connection.execute_batch("DROP TRIGGER reject_budget_completion;")?;
            connection.execute(
                "UPDATE workflow_journal SET status='started', termination_json=NULL,
                 completed_at=NULL, completed_order=NULL, error_message=NULL WHERE id=?1",
                [snapshot.id.to_string()],
            )
        })
        .await
        .expect("restore the interrupted snapshot intent");
    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _ = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;

    let replayed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        replayed.state, "completed",
        "replay error: {:?}",
        replayed.error_message
    );
    let output = replayed.final_output.expect("output");
    assert_eq!(output["snapshot"]["winding_down"], true);
    assert_eq!(output["snapshot"]["closing_remaining"], 2);
    assert_eq!(output["closing"], "closing report");
    assert_eq!(output["beyondClosing"], "BudgetExceededError");
    let replayed_journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let snapshots = replayed_journal
        .iter()
        .filter(|entry| entry.kind == "budget")
        .collect::<Vec<_>>();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].status, "completed");
    assert_eq!(
        replayed_journal
            .iter()
            .filter(|entry| entry.kind == "terminal_budget")
            .count(),
        1,
        "replay retains the failed-run terminal audit entry without treating it as a script command"
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 2);
}

#[test]
fn live_budget_remaining_reads_the_fallback_allowance_alone() {
    let mut budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_total_tokens": 4,
        "per_route": {
            "alpha-route": {"max_total_tokens": 2},
            "beta-route": {"max_total_tokens": 3}
        }
    }))
    .expect("route budget");
    let mut accounting = super::RouteTokenBudgetState::default();
    accounting.default.spent = 1;
    accounting.ledger_mut("alpha-route").spent = 5;
    let reading = accounting.live_reading(&budget);
    assert_eq!(reading.spent, 6, "spent adds routed spend");
    assert_eq!(
        reading.remaining,
        Some(3),
        "remaining is the fallback ceiling less fallback spend, never added to beta's unused allowance"
    );

    accounting.ledger_mut("alpha-route").usage_unavailable_calls = 1;
    assert_eq!(
        accounting.live_reading(&budget).remaining,
        Some(3),
        "a route's unknown usage leaves the fallback reading known"
    );
    accounting.default.usage_unavailable_calls = 1;
    let reading = accounting.live_reading(&budget);
    assert_eq!(reading.spent, 6, "known spend is still reported");
    assert_eq!(reading.remaining, None);

    accounting.default.usage_unavailable_calls = 0;
    budget.max_total_tokens = None;
    assert_eq!(
        accounting.live_reading(&budget).remaining,
        None,
        "route ceilings alone give the fallback ledger no ceiling"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn route_budgets_isolate_admission_and_journal_their_balances() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output_with_usage("fallback", 1, 0),
            scripted_text_output_with_usage("alpha", 1, 0),
            scripted_text_output_with_usage("beta", 1, 0),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let config = swage_config::ResolvedConfig {
        providers: swage_config::ProviderCatalogConfig {
            default: "alpha-route".into(),
            entries: [
                (
                    "alpha-route".into(),
                    swage_config::ProviderEndpointConfig::default(),
                ),
                (
                    "beta-route".into(),
                    swage_config::ProviderEndpointConfig::default(),
                ),
                (
                    "fallback-route".into(),
                    swage_config::ProviderEndpointConfig::default(),
                ),
            ]
            .into_iter()
            .collect(),
        },
        models: swage_config::ModelCatalogConfig {
            default: "alpha".into(),
            entries: [
                (
                    "alpha".into(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "alpha-route".into(),
                        model_id: "alpha".into(),
                        ..Default::default()
                    },
                ),
                (
                    "beta".into(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "beta-route".into(),
                        model_id: "beta".into(),
                        ..Default::default()
                    },
                ),
                (
                    "fallback".into(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "fallback-route".into(),
                        model_id: "fallback".into(),
                        ..Default::default()
                    },
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        },
        ..Default::default()
    };
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_agent_calls": 5,
        "max_concurrent_agent_calls": 2,
        "max_total_tokens": 4,
        "per_route": {
            "alpha-route": {"max_total_tokens": 2, "reserved_closing_tokens": 1},
            "beta-route": {"max_total_tokens": 3}
        }
    }))
    .expect("route budget contract");
    let source = r#"
        const fallback = await agent("fallback", { model: "fallback", maxAttempts: 1 });
        const fallbackSpent = budget.spent();
        const fallbackRemaining = budget.remaining();
        const alpha = await agent("alpha", { model: "alpha", maxAttempts: 1 });
        const snapshot = await budgetSnapshot();
        let exhausted; try { await agent("alpha again", { model: "alpha", maxAttempts: 1 }); }
        catch (error) { exhausted = error.name; }
        const afterRouteRefusal = await budgetSnapshot();
        const beta = await agent("beta", { model: "beta", maxAttempts: 1 });
        const spentAfterRoutes = budget.spent();
        const remainingAfterRoutes = budget.remaining();
        let unknown; try { await agent("unknown", { model: "missing", maxAttempts: 1 }); }
        catch (error) { unknown = error.name; }
        return {fallback, fallbackSpent, fallbackRemaining, alpha, beta, exhausted, unknown, snapshot, afterRouteRefusal, spentAfterRoutes, remainingAfterRoutes};
    "#;
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(budget),
        }),
    )
    .await
    .expect("start route budget run");
    wait_for_terminal(&state, started.id).await;
    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("run detail");
    let output = detail.run.final_output.expect("output");
    assert_eq!(output["fallback"], "fallback");
    assert_eq!(output["alpha"], "alpha");
    assert_eq!(output["beta"], "beta", "another route remains admissible");
    assert_eq!(output["exhausted"], "BudgetWindDownError");
    assert_eq!(output["afterRouteRefusal"]["winding_down"], false);
    assert_eq!(
        output["afterRouteRefusal"]["remaining"],
        output["fallbackRemaining"]
    );
    assert_eq!(output["fallbackSpent"], 1);
    assert_eq!(output["fallbackRemaining"], 3);
    assert_eq!(output["spentAfterRoutes"], 3);
    assert_eq!(
        output["remainingAfterRoutes"], 3,
        "routed calls leave the fallback allowance, and route allowances are not added to it"
    );
    assert_eq!(
        output["unknown"], "AgentCallError",
        "unknown model is not a budget refusal"
    );
    assert_eq!(output["snapshot"]["per_route"]["alpha-route"]["spent"], 1);
    assert_eq!(
        output["snapshot"]["per_route"]["alpha-route"]["remaining"],
        1
    );
    assert_eq!(
        output["snapshot"]["per_route"]["alpha-route"]["closing_remaining"],
        1
    );
    assert_eq!(output["snapshot"]["per_route"]["beta-route"]["spent"], 0);
    assert_eq!(
        output["snapshot"]["per_route"]["beta-route"]["remaining"],
        3
    );
    assert_eq!(
        output["snapshot"]["per_route"]["beta-route"]["closing_remaining"],
        Value::Null
    );
    let snapshot = detail
        .journal
        .iter()
        .find(|entry| entry.kind == WorkflowJournalEntryKind::Budget)
        .and_then(|entry| entry.result.as_ref())
        .expect("budget snapshot journal result");
    let snapshot = serde_json::to_value(snapshot).expect("snapshot result serialises");
    assert_eq!(snapshot["per_route"]["alpha-route"]["spent"], 1);
    assert_eq!(snapshot["per_route"]["beta-route"]["remaining"], 3);
    let wind_down = detail
        .journal
        .iter()
        .find(|entry| entry.kind == WorkflowJournalEntryKind::WindDown)
        .expect("route wind-down journal");
    assert_eq!(wind_down.status, WorkflowJournalEntryStatus::Completed);
    assert_eq!(wind_down.request["provider_route"], "alpha-route");
    assert!(matches!(
        wind_down.result.as_ref(),
        Some(WorkflowJournalResult::WindDown {
            ledger: WorkflowBudgetLedger::ProviderRoute { provider_route },
            closing_limit: Some(2),
            ..
        }) if provider_route == "alpha-route"
    ));
    let terminal = detail
        .journal
        .iter()
        .find(|entry| entry.kind == WorkflowJournalEntryKind::TerminalBudget)
        .expect("terminal budget journal");
    let Some(WorkflowJournalResult::TerminalBudget { per_route, .. }) = terminal.result.as_ref()
    else {
        panic!("terminal budget result has the expected contract");
    };
    assert_eq!(per_route["alpha-route"].spent, 1);
    assert_eq!(per_route["alpha-route"].remaining, Some(1));
    assert_eq!(per_route["alpha-route"].closing_remaining, Some(1));
    assert_eq!(per_route["beta-route"].spent, 1);
    assert_eq!(per_route["beta-route"].remaining, Some(2));
    assert_eq!(per_route["beta-route"].closing_remaining, None);
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _ = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;
    let replayed = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(replayed.state, "completed", "{:?}", replayed.error_message);
    let output = replayed.final_output.expect("replayed output");
    assert_eq!(
        output["fallbackSpent"], 3,
        "replay starts with settled usage"
    );
    assert_eq!(output["fallbackRemaining"], 3);
    assert_eq!(
        output["spentAfterRoutes"], 3,
        "replayed calls do not charge twice"
    );
    assert_eq!(output["remainingAfterRoutes"], 3);
    assert_eq!(provider.requests.lock().expect("requests").len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn route_admission_uses_the_topic_model_catalogue() {
    let config_root = tempfile::tempdir().expect("config root");
    let topic_config_dir = config_root.path().join("topics/research");
    std::fs::create_dir_all(&topic_config_dir).expect("topic config directory");
    std::fs::write(
        topic_config_dir.join("config.toml"),
        r#"
[models]
default = "topic-model"

[models.entries.topic-model]
provider_id = "topic-route"
model_id = "topic-wire"

[providers]
default = "topic-route"

[providers.entries.topic-route]
protocol = "openai"
"#,
    )
    .expect("topic config");
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = TopicStore::create(
        storage.as_ref(),
        swage_storage::NewTopic {
            name: "research".into(),
            slug: "research".into(),
        },
    )
    .await
    .expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output_with_usage("must not run", 1, 0),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        route_test_config("global-model", "global-route"),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        config_root.path().to_path_buf(),
    );
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "per_route": {
            "global-route": {"max_total_tokens": 5},
            "topic-route": {"max_total_tokens": 0}
        }
    }))
    .expect("route budget");
    assert_eq!(
        resolve_agent_admission(
            &state,
            topic.id,
            &Default::default(),
            &route_test_request("topic default", None),
            None
        )
        .await
        .expect("resolve scoped route")
        .route,
        Some("topic-route".into())
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                try { await agent("topic default", { agent: "gateway" }); }
                catch (error) { return error.name; }
            "#
            .into(),
            args: Value::Null,
            budget: Some(budget),
        }),
    )
    .await
    .expect("start workflow");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(
        run.final_output,
        Some(Value::String("BudgetExceededError".into()))
    );
    assert!(
        provider.requests.lock().expect("requests").is_empty(),
        "the exhausted topic route must refuse before provider work"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_route_keeps_its_recorded_closing_limit() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = |prompt: &str| AgentCallRequest {
        agent: Some("gateway".into()),
        model: Some("alpha".into()),
        ..swage_workflow::fixtures::agent_call_request(prompt.into())
    };
    let journal_request = |request: &AgentCallRequest| {
        let mut value = serde_json::to_value(request).expect("request serialises");
        value["provider_route"] = Value::String("alpha-route".into());
        value
    };
    let working = request("working");
    let working_json = journal_request(&working);
    let working_entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&serde_json::to_value(&working).expect("working request")),
            request: working_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("working entry");
    storage
        .complete_workflow_journal_entry(
            working_entry.id,
            serde_json::to_value(AgentCallResult {
                output: Value::String("working".into()),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 1,
                    output_tokens: 0,
                },
                working_directory: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
                served_model: None,
                served_family: None,
                provider_route: None,
                worktree: None,
            })
            .expect("working result"),
        )
        .await
        .expect("complete working");
    let transition = request("transition");
    let transition_entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "wind_down".into(),
            args_hash: journal_args_hash(
                &serde_json::to_value(&transition).expect("transition request"),
            ),
            request: journal_request(&transition),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("transition entry");
    storage
        .complete_workflow_journal_entry(
            transition_entry.id,
            serde_json::json!({
                "spent": 1,
                "remaining": 0,
                "working_remaining": 0,
                "closing_remaining": 1,
                "closing_limit": 2,
                "winding_down": true,
            }),
        )
        .await
        .expect("complete transition");
    let closing = request("closing");
    let closing_entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 2,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&serde_json::to_value(&closing).expect("closing request")),
            request: journal_request(&closing),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("closing entry");
    storage
        .complete_workflow_journal_entry(
            closing_entry.id,
            serde_json::to_value(AgentCallResult {
                output: Value::String("closing".into()),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 1,
                    output_tokens: 0,
                },
                working_directory: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
                served_model: None,
                served_family: None,
                provider_route: None,
                worktree: None,
            })
            .expect("closing result"),
        )
        .await
        .expect("complete closing");
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "per_route": {"alpha-route": {"max_total_tokens": 2, "reserved_closing_tokens": 1}}
    }))
    .expect("route budget");
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("replay journal");
    let token_budget = Arc::new(Mutex::new(terminal_budget_accounting_from_journal(
        &replay, &budget,
    )));
    assert_eq!(
        token_budget
            .lock()
            .await
            .ledger_mut("alpha-route")
            .closing_limit,
        Some(2),
        "resume restores the route's original closing boundary"
    );
    let config = route_test_config("alpha", "alpha-route");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands_with_budget(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget,
        replay,
        Arc::new(AtomicU32::new(2)),
        Arc::default(),
        token_budget,
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        Arc::new(StdMutex::new(HostCommandAdmission::default())),
        rx,
    ));
    for replayed in [working, transition, closing] {
        let (reply, receive) = oneshot::channel();
        tx.send(HostCommand::Agent {
            request: replayed,
            resolved_working_directory: None,
            cancellation: CancellationToken::new(),
            reply,
        })
        .expect("replay command");
        let _ = receive.await.expect("replay reply");
    }
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: request("after resume"),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("post-resume command");
    assert_eq!(
        receive
            .await
            .expect("post-resume reply")
            .expect_err("route closing capacity is exhausted")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    drop(tx);
    task.await.expect("host task");
    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal after resume");
    assert_eq!(
        journal
            .iter()
            .filter(|entry| entry.kind == "wind_down")
            .count(),
        1,
        "resume does not grant a second closing reserve"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_budget_charges_cut_short_calls_to_their_admission_partition() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run_id = empty_journal_run(&storage, topic.id).await;
    let budget = WorkflowBudget {
        max_total_tokens: Some(20),
        reserved_closing_tokens: Some(10),
        ..Default::default()
    };
    let worker_request = route_test_request("work until stopped", Some("alpha"));
    journal_routed_agent_call(&storage, run_id, 0, &worker_request, "alpha-route", Some(9)).await;
    journal_routed_agent_call(&storage, run_id, 1, &worker_request, "alpha-route", None).await;

    let snapshot_request = serde_json::json!({ "budget": "snapshot" });
    let transition = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id,
            seq: 2,
            kind: "budget".into(),
            args_hash: journal_args_hash(&snapshot_request),
            request: snapshot_request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("snapshot intent");
    storage
        .complete_workflow_journal_entry(
            transition.id,
            serde_json::json!({ "spent": 9, "closing_remaining": 10, "winding_down": true }),
        )
        .await
        .expect("snapshot starts wind-down");
    journal_routed_agent_call(&storage, run_id, 3, &worker_request, "alpha-route", None).await;

    let journal = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let settlements = [(1, 3), (3, 2)]
        .into_iter()
        .map(|(seq, tokens)| {
            let call = journal.iter().find(|entry| entry.seq == seq).unwrap();
            (
                call.id,
                serde_json::json!({
                    "failed_call_spend": super::RecordedCallSpend::from_usage(Some(tokens)),
                }),
            )
        })
        .collect();
    let reading = super::terminal_reading_with_settlements(&journal, &budget, &settlements);
    assert_eq!(reading["spent"], 14);
    assert_eq!(reading["closing_remaining"], 8);
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_route_restores_credit_for_work_settled_after_wind_down() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run_id = empty_journal_run(&storage, topic.id).await;
    let late_request = route_test_request("late working call", Some("alpha"));
    let mut late_json = serde_json::to_value(&late_request).expect("late request");
    late_json["provider_route"] = Value::String("alpha-route".into());
    let late = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(
                &serde_json::to_value(&late_request).expect("late request"),
            ),
            request: late_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("late working intent");
    journal_routed_agent_call(
        &storage,
        run_id,
        1,
        &route_test_request("settled working call", Some("alpha")),
        "alpha-route",
        Some(4),
    )
    .await;
    let transition_request = route_test_request("wind down", Some("alpha"));
    let mut transition_json =
        serde_json::to_value(&transition_request).expect("transition request");
    transition_json["provider_route"] = Value::String("alpha-route".into());
    let transition = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id,
            seq: 2,
            kind: "wind_down".into(),
            args_hash: journal_args_hash(
                &serde_json::to_value(&transition_request).expect("transition request"),
            ),
            request: transition_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("wind-down intent");
    storage
        .complete_workflow_journal_entry(
            transition.id,
            serde_json::json!({
                "spent": 4,
                "remaining": 0,
                "working_remaining": 0,
                "closing_remaining": 2,
                "closing_limit": 6,
                "winding_down": true,
            }),
        )
        .await
        .expect("wind-down completion");
    storage
        .complete_workflow_journal_entry(
            late.id,
            serde_json::to_value(AgentCallResult {
                output: Value::String("late work".into()),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 3,
                    output_tokens: 0,
                },
                working_directory: None,
                served_model: Some("alpha".into()),
                served_family: None,
                provider_route: Some("alpha-route".into()),
                worktree: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
            })
            .expect("late result"),
        )
        .await
        .expect("late settlement");
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "per_route": {
            "alpha-route": {"max_total_tokens": 6, "reserved_closing_tokens": 2}
        }
    }))
    .expect("route budget");
    let journal = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let accounting = terminal_budget_accounting_from_journal(&journal, &budget);
    assert_eq!(accounting.ledgers["alpha-route"].spent, 7);
    assert_eq!(accounting.ledgers["alpha-route"].closing_limit, Some(9));
    assert_eq!(
        terminal_budget_reading(&accounting, &budget)["per_route"]["alpha-route"]["closing_remaining"],
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn replay_completes_a_started_route_wind_down_once() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run_id = empty_journal_run(&storage, topic.id).await;
    let working = route_test_request("working", Some("alpha"));
    journal_routed_agent_call(&storage, run_id, 0, &working, "alpha-route", Some(4)).await;
    let transition = route_test_request("wind down", Some("alpha"));
    let mut transition_json =
        serde_json::to_value(&transition).expect("transition request serialises");
    transition_json["provider_route"] = Value::String("alpha-route".into());
    storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id,
            seq: 1,
            kind: "wind_down".into(),
            args_hash: journal_args_hash(
                &serde_json::to_value(&transition).expect("transition request"),
            ),
            request: transition_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("started route wind-down");
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_concurrent_agent_calls": 1,
        "per_route": {
            "alpha-route": {"max_total_tokens": 8, "reserved_closing_tokens": 4}
        }
    }))
    .expect("route budget");
    let replay = storage
        .list_workflow_journal(run_id)
        .await
        .expect("replay journal");
    let accounting = terminal_budget_accounting_from_journal(&replay, &budget);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(FixedUsageProvider),
        route_test_config("alpha", "alpha-route"),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands_with_budget(
        state,
        run_id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget,
        replay,
        Arc::new(AtomicU32::new(1)),
        Arc::default(),
        Arc::new(Mutex::new(accounting)),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        Arc::new(StdMutex::new(HostCommandAdmission::default())),
        rx,
    ));
    for replayed in [working, transition] {
        let (reply, receive) = oneshot::channel();
        tx.send(HostCommand::Agent {
            request: replayed,
            resolved_working_directory: None,
            cancellation: CancellationToken::new(),
            reply,
        })
        .expect("replay command");
        let _ = receive.await.expect("replay reply");
    }
    let (closing_reply, closing_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: route_test_request("closing report", Some("alpha")),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: closing_reply,
    })
    .expect("closing command");
    closing_receive
        .await
        .expect("closing reply")
        .expect("one closing reserve remains");
    drop(tx);
    task.await.expect("host task");

    let journal = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal after replay");
    let transitions = journal
        .iter()
        .filter(|entry| entry.kind == "wind_down")
        .collect::<Vec<_>>();
    assert_eq!(transitions.len(), 1, "the intent completes in place");
    assert_eq!(transitions[0].status, "completed");
    let reading = transitions[0].result.as_ref().unwrap();
    assert_eq!(
        reading["ledger"],
        serde_json::json!({"kind": "provider_route", "provider_route": "alpha-route"})
    );
    assert_eq!(reading["closing_limit"], 8);
    assert_eq!(
        transitions[0].result.as_ref().unwrap()["closing_remaining"],
        4
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resumed_unconfigured_route_spend_uses_the_fallback_ledger() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = AgentCallRequest {
        agent: Some("gateway".into()),
        model: Some("unconfigured".into()),
        ..swage_workflow::fixtures::agent_call_request("unconfigured route".into())
    };
    let mut journal_request = serde_json::to_value(&request).expect("request serialises");
    journal_request["provider_route"] = Value::String("unconfigured-route".into());
    let entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&serde_json::to_value(&request).expect("request")),
            request: journal_request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("journal entry");
    storage
        .complete_workflow_journal_entry(
            entry.id,
            serde_json::to_value(AgentCallResult {
                output: Value::String("completed".into()),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 5,
                    output_tokens: 0,
                },
                working_directory: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
                served_model: None,
                served_family: None,
                provider_route: None,
                worktree: None,
            })
            .expect("result"),
        )
        .await
        .expect("complete entry");
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_total_tokens": 10,
        "max_concurrent_agent_calls": 1,
        "per_route": {"alpha-route": {"max_total_tokens": 1}}
    }))
    .expect("budget");
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("replay journal");
    assert_eq!(fallback_spent_from_journal(&replay, &budget), 5);
    let accounting = terminal_budget_accounting_from_journal(&replay, &budget);
    assert_eq!(accounting.default.spent, 5);
    assert!(
        !accounting.ledgers.contains_key("unconfigured-route"),
        "an unconfigured route is accounted by the fallback ledger"
    );
    let spent_tokens = Arc::new(StdMutex::new(accounting.live_reading(&budget)));
    let config = route_test_config("unconfigured", "unconfigured-route");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands_with_budget(
        state,
        run.id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget.clone(),
        replay,
        Arc::new(AtomicU32::new(1)),
        Arc::clone(&spent_tokens),
        Arc::new(Mutex::new(accounting)),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        Arc::new(StdMutex::new(HostCommandAdmission::default())),
        rx,
    ));
    let (replay_reply, replay_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: request.clone(),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: replay_reply,
    })
    .expect("replay command");
    replay_receive
        .await
        .expect("replay reply")
        .expect("replayed result");
    assert_eq!(spent_tokens.lock().unwrap().spent, 5);
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request,
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("next command");
    assert_eq!(
        receive
            .await
            .expect("next reply")
            .expect_err("the fallback ceiling is already partly spent")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    drop(tx);
    task.await.expect("host task");
}

fn route_test_config(model: &str, provider_id: &str) -> swage_config::ResolvedConfig {
    swage_config::ResolvedConfig {
        providers: swage_config::ProviderCatalogConfig {
            default: provider_id.into(),
            entries: [(
                provider_id.into(),
                swage_config::ProviderEndpointConfig::default(),
            )]
            .into_iter()
            .collect(),
        },
        models: swage_config::ModelCatalogConfig {
            default: model.into(),
            entries: [(
                model.into(),
                swage_config::ModelEndpointConfig {
                    provider_id: provider_id.into(),
                    model_id: model.into(),
                    ..Default::default()
                },
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        },
        ..Default::default()
    }
}

fn route_test_request(prompt: &str, model: Option<&str>) -> AgentCallRequest {
    AgentCallRequest {
        agent: Some("gateway".into()),
        model: model.map(str::to_string),
        ..swage_workflow::fixtures::agent_call_request(prompt.into())
    }
}

async fn empty_journal_run(storage: &SqliteStorage, topic_id: Uuid) -> Uuid {
    storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic_id)
        })
        .await
        .expect("run")
        .id
}

/// Journals `request` at `seq` on the named route, completing it with the
/// given usage when `completed_tokens` is present and leaving it started
/// otherwise.
async fn journal_routed_agent_call(
    storage: &SqliteStorage,
    run_id: Uuid,
    seq: u64,
    request: &AgentCallRequest,
    route: &str,
    completed_tokens: Option<u64>,
) {
    let request_json = serde_json::to_value(request).expect("request serialises");
    let mut journal_request = request_json.clone();
    journal_request["provider_route"] = Value::String(route.into());
    let entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id,
            seq,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&request_json),
            request: journal_request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("journal entry");
    if let Some(input_tokens) = completed_tokens {
        storage
            .complete_workflow_journal_entry(
                entry.id,
                serde_json::to_value(AgentCallResult {
                    output: Value::String("recorded".into()),
                    usage: WorkflowCallUsage::Known {
                        input_tokens,
                        output_tokens: 0,
                    },
                    working_directory: None,
                    session_id: None,
                    thread_id: None,
                    turn_id: None,
                    served_model: None,
                    served_family: None,
                    provider_route: None,
                    worktree: None,
                })
                .expect("result"),
            )
            .await
            .expect("complete entry");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_does_not_readmit_a_started_route_call_after_later_spend() {
    assert_recovered_route("alpha-route", 4, true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn recovery_reads_the_allowance_of_the_replacement_provider() {
    assert_recovered_route("beta-route", 4, false).await;
    assert_recovered_route("beta-route", 10, true).await;
}

async fn assert_recovered_route(serving_route: &str, limit: u64, dispatch: bool) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run_id = empty_journal_run(&storage, topic.id).await;
    let started_request = route_test_request("interrupted earlier call", Some("alpha"));
    journal_routed_agent_call(&storage, run_id, 0, &started_request, "alpha-route", None).await;
    let completed_request = route_test_request("later completed call", Some("alpha"));
    journal_routed_agent_call(
        &storage,
        run_id,
        1,
        &completed_request,
        serving_route,
        Some(4),
    )
    .await;
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_concurrent_agent_calls": 2,
        "per_route": {serving_route: {"max_total_tokens": limit}}
    }))
    .expect("budget");
    let replay = storage
        .list_workflow_journal(run_id)
        .await
        .expect("replay journal");
    let accounting = Arc::new(Mutex::new(terminal_budget_accounting_from_journal(
        &replay, &budget,
    )));
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            scripted_text_output_with_usage("recovered", 1, 0),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        route_test_config("alpha", serving_route),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands_with_budget(
        state,
        run_id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget,
        replay,
        Arc::new(AtomicU32::new(2)),
        Arc::default(),
        Arc::clone(&accounting),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        Arc::new(StdMutex::new(HostCommandAdmission::default())),
        rx,
    ));
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: started_request,
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("resumed command");
    // The script had both calls in flight, or the later could not have
    // finished first.
    let (reply, recorded) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: completed_request,
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("recorded command");
    recorded
        .await
        .expect("recorded reply")
        .expect("recorded answer");
    let result = receive.await.expect("resumed reply");
    drop(tx);
    task.await.expect("host task");

    let replayed = storage
        .list_workflow_journal(run_id)
        .await
        .expect("replayed journal");
    let mut accounting = accounting.lock().await;
    if dispatch {
        assert_eq!(
            result.unwrap().provider_route.as_deref(),
            Some(serving_route)
        );
        assert_eq!(accounting.ledger_mut(serving_route).spent, 5);
        assert_eq!(replayed[0].status, "completed");
    } else {
        assert_eq!(
            result.unwrap_err().to_string(),
            "BudgetExceededError: token limit reached for provider 'beta-route'"
        );
        assert_eq!(replayed[0].status, "failed");
        assert_eq!(accounting.ledger_mut(serving_route).spent, 4);
    }
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        usize::from(dispatch)
    );
}

/// Emits a fixed usage reading for every call, so a test can spend a
/// route's allowance a known amount at a time.
struct FixedUsageProvider;

#[async_trait::async_trait]
impl swage_provider::LlmProvider for FixedUsageProvider {
    fn model_id(&self) -> &str {
        "fixed-usage-model"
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
        _request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        Box::pin(futures::stream::iter(scripted_text_output_with_usage(
            "route work",
            4,
            0,
        )))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_call_keeps_prior_spend_when_its_model_moves_to_another_route() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run_id = empty_journal_run(&storage, topic.id).await;
    let resumed_request = route_test_request("interrupted call", Some("alpha"));
    journal_routed_agent_call(&storage, run_id, 0, &resumed_request, "alpha-route", None).await;
    // This attempt used the released journal shape, where admission was on
    // the intent. It reported usage before the gateway went away.
    let first = storage.list_workflow_journal(run_id).await.unwrap()[0].id;
    let turn = worker_turn(&storage, topic.id, "interrupted call").await;
    storage.update_tokens(turn, 3, 0).await.unwrap();
    dispatch_attempt(
        storage.as_ref(),
        first,
        swage_protocol::client::workflow::WorkflowAttemptCause::First,
        turn,
    )
    .await;
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_concurrent_agent_calls": 1,
        "per_route": {
            "alpha-route": {"max_total_tokens": 4},
            "beta-route": {"max_total_tokens": 4},
        }
    }))
    .expect("budget");
    let replay = storage
        .list_workflow_journal(run_id)
        .await
        .expect("replay journal");
    // The model has moved to another provider since the run was interrupted.
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(FixedUsageProvider),
        route_test_config("alpha", "beta-route"),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run_id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget.clone(),
        replay,
        Arc::new(AtomicU32::new(1)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let (resumed_reply, resumed_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: resumed_request,
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: resumed_reply,
    })
    .expect("resumed command");
    let result = resumed_receive
        .await
        .expect("resumed reply")
        .expect("resumed result");
    assert_eq!(result.usage.known_total(), Some(7));
    let journal = storage.list_workflow_journal(run_id).await.unwrap();
    let restored = terminal_budget_accounting_from_journal(&journal, &budget);
    assert_eq!(restored.ledgers["alpha-route"].spent, 3);
    assert_eq!(restored.ledgers["beta-route"].spent, 4);
    let (exhausted_reply, exhausted_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: route_test_request("beyond the serving route ceiling", None),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: exhausted_reply,
    })
    .expect("exhausted command");
    assert_eq!(
        exhausted_receive
            .await
            .expect("exhausted reply")
            .expect_err("the route that served the resumed call is spent to its ceiling")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    drop(tx);
    task.await.expect("host task");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_fallback_leaves_unreported_usage_on_the_primary_route() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run_id = empty_journal_run(&storage, topic.id).await;
    let mut resumed_request = route_test_request("interrupted call", Some("pinned"));
    resumed_request.fallback_model = Some("fallback".into());
    journal_routed_agent_call(&storage, run_id, 0, &resumed_request, "primary-route", None).await;
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_concurrent_agent_calls": 1,
        "per_route": {
            "primary-route": {"max_total_tokens": 8},
            "fallback-route": {"max_total_tokens": 2}
        }
    }))
    .expect("budget");
    let replay = storage
        .list_workflow_journal(run_id)
        .await
        .expect("replay journal");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            vec![swage_core::StreamChunk::Error {
                message: "primary refused".into(),
            }],
            scripted_text_output_with_usage("fallback answer", 2, 0),
            scripted_text_output_with_usage("must not run", 1, 0),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        fallback_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run_id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget,
        replay,
        Arc::new(AtomicU32::new(1)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));

    let (resumed_reply, resumed_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: resumed_request,
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: resumed_reply,
    })
    .expect("resumed command");
    resumed_receive
        .await
        .expect("resumed reply")
        .expect("fallback serves the resumed call");

    let (next_reply, next_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: route_test_request("the serving route is exhausted", Some("fallback")),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: next_reply,
    })
    .expect("next command");
    assert_eq!(
        next_receive
            .await
            .expect("next reply")
            .expect_err("fallback spend reaches the serving route ceiling")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    drop(tx);
    task.await.expect("host task");
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        2,
        "the refused call must not reach the provider"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unresolved_default_model_uses_the_fallback_ledger() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let mut config = route_test_config("plain", "default");
    config.models = Default::default();
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: StdMutex::new([scripted_text_output_with_usage("served", 3, 2)].into()),
        requests: StdMutex::default(),
    });
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                await agent("spend fallback");
                let refusal = null;
                try { await agent("over the fallback limit"); }
                catch (error) { refusal = error.name; }
                return { refusal, snapshot: await budgetSnapshot() };
            "#
            .into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_total_tokens: Some(5),
                max_agent_calls: Some(2),
                per_route: [(
                    "default".into(),
                    WorkflowRouteBudget {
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
    .unwrap();
    wait_for_terminal(&state, run.id).await;

    let stored = storage.get_workflow_run(run.id).await.unwrap().unwrap();
    let output = stored.final_output.expect("fallback call completed");
    assert_eq!(output["refusal"], "BudgetExceededError");
    assert_eq!(output["snapshot"]["spent"], 5);
    assert_eq!(output["snapshot"]["per_route"]["default"]["spent"], 0);
    assert_eq!(provider.requests.lock().unwrap().len(), 1);
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    let call = journal
        .iter()
        .find(|row| row.kind == "agent_call" && row.status == "completed")
        .unwrap();
    assert!(call.request.get("provider_route").is_none());
    let replay = terminal_budget_accounting_from_journal(&journal, &run.budget);
    assert_eq!(replay.default.spent, 5);
    assert_eq!(replay.ledgers["default"].spent, 0);

    // A resumed call can retain the original provider on its request
    // and settle on the fallback ledger after the route disappears.
    let mut redispatched = call.clone();
    redispatched.request["provider_route"] = Value::String("default".into());
    let replay = terminal_budget_accounting_from_journal(&[redispatched], &run.budget);
    assert_eq!(replay.default.spent, 5);
    assert_eq!(replay.ledgers["default"].spent, 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_configured_default_route_keeps_its_own_spend_across_replay() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run_id = empty_journal_run(&storage, topic.id).await;
    let recorded = route_test_request("recorded spend", Some("plain"));
    journal_routed_agent_call(&storage, run_id, 0, &recorded, "default", Some(5)).await;
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_total_tokens": 100,
        "max_concurrent_agent_calls": 1,
        "per_route": {"default": {"max_total_tokens": 5}}
    }))
    .expect("budget");
    let replay = storage
        .list_workflow_journal(run_id)
        .await
        .expect("replay journal");
    let accounting = terminal_budget_accounting_from_journal(&replay, &budget);
    assert_eq!(
        accounting.ledgers["default"].spent, 5,
        "a provider route the budget configures keeps its own ledger, \
         whatever it is called"
    );
    assert_eq!(accounting.default.spent, 0);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        route_test_config("plain", "default"),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands_with_budget(
        state,
        run_id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget,
        replay,
        Arc::new(AtomicU32::new(1)),
        Arc::default(),
        Arc::new(Mutex::new(accounting)),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        Arc::new(StdMutex::new(HostCommandAdmission::default())),
        rx,
    ));
    let (replayed_reply, replayed_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: recorded,
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: replayed_reply,
    })
    .expect("replay command");
    replayed_receive
        .await
        .expect("replay reply")
        .expect("recorded result");
    let (next_reply, next_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: route_test_request("beyond the ceiling", Some("plain")),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: next_reply,
    })
    .expect("next command");
    assert_eq!(
        next_receive
            .await
            .expect("next reply")
            .expect_err("the configured route is spent to its ceiling")
            .to_string(),
        "BudgetExceededError: token limit reached"
    );
    drop(tx);
    task.await.expect("host task");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unknown_model_fails_as_its_own_error_on_a_spent_fallback_ledger() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run_id = empty_journal_run(&storage, topic.id).await;
    let recorded = route_test_request("spend the fallback allowance", Some("alpha"));
    journal_routed_agent_call(&storage, run_id, 0, &recorded, "alpha-route", Some(1)).await;
    let budget = WorkflowBudget {
        max_agent_calls: Some(3),
        per_route: Default::default(),
        max_total_tokens: Some(1),
        reserved_closing_tokens: None,
        max_concurrent_agent_calls: Some(1),
    };
    let replay = storage
        .list_workflow_journal(run_id)
        .await
        .expect("replay journal");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::new()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        route_test_config("alpha", "alpha-route"),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands_with_budget(
        state,
        run_id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget.clone(),
        replay.clone(),
        Arc::new(AtomicU32::new(1)),
        Arc::new(StdMutex::new(LiveBudgetReading {
            spent: 1,
            ..Default::default()
        })),
        Arc::new(Mutex::new(terminal_budget_accounting_from_journal(
            &replay, &budget,
        ))),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        Arc::new(StdMutex::new(HostCommandAdmission::default())),
        rx,
    ));
    let (replay_reply, replay_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: recorded,
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: replay_reply,
    })
    .expect("replay command");
    replay_receive
        .await
        .expect("replay reply")
        .expect("recorded spend replays");
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: route_test_request("name a model that is not there", Some("missing")),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("unknown model command");
    let error = receive
        .await
        .expect("unknown model reply")
        .expect_err("the model is not in the catalogue")
        .to_string();
    assert!(
        error.starts_with("AgentCallError:") && error.contains("unknown model 'missing'"),
        "a call that can draw on no allowance reads as its own failure, \
         not as exhaustion: {error}"
    );
    drop(tx);
    task.await.expect("host task");
    assert!(
        storage
            .list_sessions_by_agent_id("gateway")
            .await
            .expect("worker sessions")
            .is_empty(),
        "model resolution must fail before a worker exists"
    );
    assert!(
        provider.requests.lock().expect("requests").is_empty(),
        "model resolution must fail before a provider request"
    );
    let journal = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let [completed, refused] = journal.as_slice() else {
        panic!("expected the completed call and the model refusal");
    };
    assert_eq!(completed.status, "completed");
    assert_eq!(refused.seq, 1);
    assert!(crate::workflow::journal::is_agent_call_admission_refusal(
        refused
    ));
    assert_eq!(refused.error_message.as_deref(), Some(error.as_str()));
}

/// Holds its first call open until released, so a test can settle a call
/// admitted while a route was working after that route has wound down.
struct HeldFirstCallProvider {
    calls: AtomicUsize,
    first_call_started: Arc<Notify>,
    release_first_call: Arc<Notify>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for HeldFirstCallProvider {
    fn model_id(&self) -> &str {
        "held-first-call-model"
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
        _request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            let started = Arc::clone(&self.first_call_started);
            let release = Arc::clone(&self.release_first_call);
            Box::pin(futures::StreamExt::flatten(futures::stream::once(
                async move {
                    started.notify_one();
                    release.notified().await;
                    futures::stream::iter(scripted_text_output_with_usage("held work", 3, 0))
                },
            )))
        } else {
            Box::pin(futures::stream::iter(scripted_text_output_with_usage(
                "route work",
                4,
                0,
            )))
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_working_route_call_settling_after_wind_down_keeps_the_closing_allowance() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run_id = empty_journal_run(&storage, topic.id).await;
    let first_call_started = Arc::new(Notify::new());
    let release_first_call = Arc::new(Notify::new());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(HeldFirstCallProvider {
            calls: AtomicUsize::new(0),
            first_call_started: Arc::clone(&first_call_started),
            release_first_call: Arc::clone(&release_first_call),
        }),
        route_test_config("alpha", "alpha-route"),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_concurrent_agent_calls": 4,
        "per_route": {
            "alpha-route": {"max_total_tokens": 6, "reserved_closing_tokens": 2}
        }
    }))
    .expect("budget");
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run_id,
        topic.id,
        vec![],
        vec![],
        None,
        None,
        budget,
        vec![],
        Arc::new(AtomicU32::new(0)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    // Admitted while the route is still working, and held open.
    let (held_reply, held_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: route_test_request("held working call", None),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: held_reply,
    })
    .expect("held call");
    first_call_started.notified().await;
    // Spends the route's whole working partition.
    let (working_reply, working_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: route_test_request("settled working call", None),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: working_reply,
    })
    .expect("working call");
    working_receive
        .await
        .expect("working reply")
        .expect("working result");
    let (transition_reply, transition_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: route_test_request("cross the working boundary", None),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: transition_reply,
    })
    .expect("transition call");
    assert_eq!(
        transition_receive
            .await
            .expect("transition reply")
            .expect_err("the route's working allowance is spent")
            .to_string(),
        "BudgetWindDownError: working token allowance exhausted"
    );
    release_first_call.notify_one();
    held_receive
        .await
        .expect("held reply")
        .expect("held result");
    let (closing_reply, closing_receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request: route_test_request("closing report", None),
        resolved_working_directory: None,
        cancellation: CancellationToken::new(),
        reply: closing_reply,
    })
    .expect("closing call");
    closing_receive.await.expect("closing reply").expect(
        "the closing allowance this route reserved is not consumed by \
             a call admitted while it was working",
    );
    drop(tx);
    task.await.expect("host task");
}

#[tokio::test(flavor = "multi_thread")]
async fn unavailable_usage_closes_the_token_gate_and_marks_budget_readings_incomplete() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            vec![
                swage_core::StreamChunk::Delta {
                    content: "first answer".into(),
                },
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            scripted_text_output("illegally admitted second answer"),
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
        const first = await agent("provider omits usage", {agent: "gateway"});
        let refusal = null;
        try {
            await agent("must not bypass the token gate", {agent: "gateway"});
        } catch (error) {
            refusal = String(error);
        }
        return {
            first, refusal, liveUnknown: budget.remaining() === undefined,
            snapshot: await budgetSnapshot()
        };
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
                max_total_tokens: Some(12),
                reserved_closing_tokens: None,
                max_concurrent_agent_calls: Some(1),
            }),
        }),
    )
    .await
    .expect("start run");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "run error: {:?}", run.error_message);
    let output = run.final_output.expect("workflow output");
    assert_eq!(output["first"], "first answer");
    assert!(
        output["refusal"]
            .as_str()
            .is_some_and(|error| error.contains("BudgetUsageUnavailableError")),
        "the next call is refused because the prior spend is unknown: {output}"
    );
    assert_eq!(output["snapshot"]["spent"], 0);
    assert_eq!(output["snapshot"]["remaining"], Value::Null);
    assert_eq!(output["liveUnknown"], true);
    assert_eq!(output["snapshot"]["working_remaining"], Value::Null);
    assert_eq!(output["snapshot"]["closing_remaining"], Value::Null);
    assert_eq!(output["snapshot"]["usage_unavailable_calls"], 1);
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        1,
        "unknown spend must not admit another provider call"
    );

    let detail = get_run(State(state), Path(started.id))
        .await
        .expect("detail")
        .0;
    let terminal = detail
        .journal
        .iter()
        .find(|entry| entry.kind == WorkflowJournalEntryKind::TerminalBudget)
        .and_then(|entry| entry.result.as_ref())
        .expect("terminal budget reading");
    assert!(matches!(
        terminal,
        WorkflowJournalResult::TerminalBudget {
            spent: 0,
            remaining: None,
            closing_remaining: None,
            usage_unavailable_calls: 1,
            ..
        }
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn unavailable_usage_closes_only_its_configured_route() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([
            vec![
                swage_core::StreamChunk::Delta {
                    content: "usage unavailable".into(),
                },
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ],
            scripted_text_output_with_usage("other route", 1, 0),
            scripted_text_output_with_usage("fallback ledger", 1, 0),
        ])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let mut config = fallback_test_config();
    config.models.entries.insert(
        "plain".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "unconfigured-route".into(),
            model_id: "plain-wire".into(),
            ..Default::default()
        },
    );
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        crate::test_support::with_mock_provider_entries(config),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let source = r#"
        const unavailable = await agent("provider omits usage", {
            agent: "gateway", model: "pinned", maxAttempts: 1
        });
        let refusal = null;
        try {
            await agent("same route must close", {
                agent: "gateway", model: "pinned", maxAttempts: 1
            });
        } catch (error) {
            refusal = String(error);
        }
        const other = await agent("another configured route", {
            agent: "gateway", model: "fallback", maxAttempts: 1
        });
        const fallback = await agent("the fallback ledger", {
            agent: "gateway", model: "plain", maxAttempts: 1
        });
        return {unavailable, refusal, other, fallback, snapshot: await budgetSnapshot()};
    "#;
    let budget: WorkflowBudget = serde_json::from_value(serde_json::json!({
        "max_agent_calls": 5,
        "max_concurrent_agent_calls": 1,
        "max_total_tokens": 10,
        "reserved_closing_tokens": 2,
        "per_route": {
            "primary-route": {
                "max_total_tokens": 10,
                "reserved_closing_tokens": 2
            },
            "fallback-route": {
                "max_total_tokens": 10,
                "reserved_closing_tokens": 2
            }
        }
    }))
    .expect("route budget");
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: source.into(),
            args: Value::Null,
            budget: Some(budget),
        }),
    )
    .await
    .expect("start run");
    wait_for_terminal(&state, started.id).await;

    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("run detail");
    assert_eq!(detail.run.state, WorkflowRunState::Completed);
    let output = detail.run.final_output.expect("workflow output");
    assert_eq!(output["unavailable"], "usage unavailable");
    assert!(
        output["refusal"]
            .as_str()
            .is_some_and(|error| error.contains("BudgetUsageUnavailableError")),
        "the route with unknown spend must refuse its next call: {output}"
    );
    assert_eq!(output["other"], "other route");
    assert_eq!(output["fallback"], "fallback ledger");
    assert_eq!(output["snapshot"]["spent"], 1);
    assert_eq!(output["snapshot"]["remaining"], 9);
    assert_eq!(output["snapshot"]["closing_remaining"], 2);
    assert_eq!(output["snapshot"]["usage_unavailable_calls"], 0);
    let routes = &output["snapshot"]["per_route"];
    assert_eq!(routes["primary-route"]["spent"], 0);
    assert_eq!(routes["primary-route"]["remaining"], Value::Null);
    assert_eq!(routes["primary-route"]["closing_remaining"], Value::Null);
    assert_eq!(routes["primary-route"]["usage_unavailable_calls"], 1);
    assert_eq!(routes["fallback-route"]["spent"], 1);
    assert_eq!(routes["fallback-route"]["remaining"], 9);
    assert_eq!(routes["fallback-route"]["closing_remaining"], 2);
    assert_eq!(routes["fallback-route"]["usage_unavailable_calls"], 0);
    assert_eq!(
        provider.requests.lock().expect("requests").len(),
        3,
        "only the unavailable route's second call is refused"
    );

    let terminal = detail
        .journal
        .iter()
        .find(|entry| entry.kind == WorkflowJournalEntryKind::TerminalBudget)
        .and_then(|entry| entry.result.as_ref())
        .expect("terminal budget reading");
    let terminal = serde_json::to_value(terminal).expect("terminal budget serialises");
    assert_eq!(terminal["spent"], 1);
    assert_eq!(terminal["remaining"], 9);
    assert_eq!(terminal["closing_remaining"], 2);
    assert_eq!(terminal["usage_unavailable_calls"], 0);
    assert_eq!(terminal["per_route"], *routes);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reported_failure_spend_leaves_the_route_usable_on_run_and_replay() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: StdMutex::new(
            [
                vec![
                    swage_core::StreamChunk::Usage(swage_core::TokenUsage::new(3, 1)),
                    swage_core::StreamChunk::Error {
                        message: "pinned failed".into(),
                    },
                ],
                scripted_text_output_with_usage("same route", 1, 0),
                scripted_text_output_with_usage("shared answer", 2, 1),
            ]
            .into(),
        ),
        requests: StdMutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        provider.clone(),
        fallback_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let budget = WorkflowBudget {
        max_total_tokens: Some(100),
        per_route: [(
            "primary-route".into(),
            WorkflowRouteBudget {
                max_total_tokens: Some(20),
                reserved_closing_tokens: Some(5),
            },
        )]
        .into(),
        ..Default::default()
    };
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const routed = { agent: "gateway", model: "pinned" };
                try { await agent("failure", routed); } catch (_) {}
                const next = await agent("same route remains usable", routed);
                await agent("other ledger", { agent: "gateway", model: "fallback" });
                return { next, remaining: budget.remaining(), snapshot: await budgetSnapshot() };
            "#
            .into(),
            args: Value::Null,
            budget: Some(budget.clone()),
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;

    let run = storage.get_workflow_run(started.id).await.unwrap().unwrap();
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    let output = run.final_output.unwrap();
    assert_eq!(output["next"], "same route");
    assert_eq!(output["remaining"], 97);
    let routed = &output["snapshot"]["per_route"]["primary-route"];
    assert_eq!(routed["spent"], 5);
    assert_eq!(routed["remaining"], 15);
    assert_eq!(routed["closing_remaining"], 5);
    assert_eq!(routed["usage_unavailable_calls"], 0);
    let journal = storage.list_workflow_journal(started.id).await.unwrap();
    assert_eq!(
        journal
            .iter()
            .find(|entry| entry.kind == "terminal_budget")
            .unwrap()
            .result
            .as_ref()
            .unwrap()["per_route"]["primary-route"],
        *routed,
    );
    let accounting = terminal_budget_accounting_from_journal(&journal, &budget);
    assert_eq!(
        terminal_budget_reading(&accounting, &budget)["per_route"]["primary-route"],
        *routed
    );
    assert_eq!(provider.requests.lock().unwrap().len(), 3);
}
