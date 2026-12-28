use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    PostWorkflowRunEventRequest, StartInlineWorkflowRunRequest, StartWorkflowRunRequest,
    WorkflowBudget, WorkflowCallUsage, WorkflowJournalEntryKind,
};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, NewWorkflowScript, SqliteStorage, Storage,
    TopicStore, WorkflowJournalRecord, WorkflowStore,
};
use swage_workflow::{
    AgentCallRequest, AgentCallResult, AwaitEventRequest, GateRequest, HeldWorkerOpen, HoldRequest,
    RunEventPost, WorkflowHost, journal_args_hash,
};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{PARK_TIMER_THRESHOLD_MS, run_host_commands, run_host_commands_with_budget};

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::budget::RouteTokenBudgetState;
use crate::workflow::host::{ChannelWorkflowHost, HostCommand, HostCommandAdmission};
use crate::workflow::journal::is_positional_journal_entry;
use crate::workflow::parking::completion_handoff_test_support;
use crate::workflow::resumption::resume_run;
use crate::workflow::run_projection::get_run;
use crate::workflow::staged_pauses::{PAUSE_BEFORE_HOLD_PARK, workflow_pause_test_hook};
use crate::workflow::start::{source_hash, start_inline_run, start_saved_run};
use crate::workflow::test_support::{
    ScriptedGateProvider, ScriptedRecordingProvider, answer_open_hold, event_gate_fixture,
    grant_workspace, queued_event_loop, scripted_state, scripted_text_output, seed_git_repo,
    send_post_event, spawn_event_loop, wait_for_open_hold, wait_for_run_state, wait_for_terminal,
};

#[tokio::test(flavor = "multi_thread")]
async fn resumed_pre_change_agent_call_replays_before_schema_validation() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"return await agent("reuse recorded result", { schema: { type: 7 } });"#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(WorkflowBudget::default()).expect("budget"),
            engine_version: "pre-change".into(),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = AgentCallRequest {
        schema: Some(serde_json::json!({"type": 7})),
        max_attempts: 3,
        ..swage_workflow::fixtures::agent_call_request("reuse recorded result".into())
    };
    let request_json = serde_json::to_value(&request).expect("agent request");
    let recorded = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&request_json),
            request: request_json,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("recorded agent call");
    storage
        .complete_workflow_journal_entry(
            recorded.id,
            serde_json::to_value(AgentCallResult {
                output: Value::String("recorded before validation existed".into()),
                usage: WorkflowCallUsage::Known {
                    input_tokens: 1,
                    output_tokens: 1,
                },
                working_directory: None,
                session_id: None,
                thread_id: None,
                turn_id: None,
                served_model: None,
                served_family: None,
                worktree: None,
                provider_route: None,
            })
            .expect("recorded result"),
        )
        .await
        .expect("complete recorded call");
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("interrupt run");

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

    let Json(resumed) = resume_run(State(state.clone()), Path(run.id))
        .await
        .expect("resume pre-change run");
    wait_for_terminal(&state, resumed.id).await;
    let resumed = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("resumed run");
    assert_eq!(
        resumed.state, "completed",
        "run error: {:?}",
        resumed.error_message
    );
    assert_eq!(
        resumed.final_output,
        Some(Value::String("recorded before validation existed".into()))
    );
    assert!(
        provider.requests.lock().expect("requests").is_empty(),
        "a replayed journal result must not spawn a provider request"
    );
}

/// A resumed run executes its script again against the journal, so each
/// role's count is rebuilt from the replies recorded there. What the run
/// reports as having answered is what the journal says answered, where the
/// bindings it started with say otherwise and no model is asked again.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_run_counts_each_roles_work_from_the_journalled_answers() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let source = r#"
        await agent("first reader", { role: "first" });
        await agent("second reader", { role: "second" });
        return {
            started_with: [workerFamily("first"), workerFamily("second")],
            first: roleWork("first"),
            second: roleWork("second"),
            differ: familiesDiffer("first", "second"),
        };
    "#;
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(WorkflowBudget::default()).expect("budget"),
            // Both roles name no model and started on one family.
            models: swage_storage::WorkflowRunModels {
                roles: ["first", "second"]
                    .into_iter()
                    .map(|role| (role.to_owned(), None))
                    .collect(),
                role_families: ["first", "second"]
                    .into_iter()
                    .map(|role| (role.to_owned(), "claude".to_owned()))
                    .collect(),
                ..Default::default()
            },
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    // The journal records the second reader as answered by another family:
    // the model its role runs on was changed while the run was out.
    for (seq, prompt, served_model, served_family) in [
        (0, "first reader", "opus", "claude"),
        (1, "second reader", "sol", "gpt"),
    ] {
        let request = AgentCallRequest {
            max_attempts: 3,
            ..swage_workflow::fixtures::agent_call_request(prompt.into())
        };
        let request_json = serde_json::to_value(&request).expect("agent request");
        let recorded = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq,
                kind: "agent_call".into(),
                args_hash: journal_args_hash(&request_json),
                request: request_json,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("recorded agent call");
        storage
            .complete_workflow_journal_entry(
                recorded.id,
                serde_json::to_value(AgentCallResult {
                    output: Value::String("read".into()),
                    usage: WorkflowCallUsage::Known {
                        input_tokens: 1,
                        output_tokens: 1,
                    },
                    working_directory: None,
                    session_id: None,
                    thread_id: None,
                    turn_id: None,
                    served_model: Some(served_model.into()),
                    served_family: Some(served_family.into()),
                    worktree: None,
                    provider_route: None,
                })
                .expect("recorded result"),
            )
            .await
            .expect("complete recorded call");
    }
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("interrupt run");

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

    let Json(resumed) = resume_run(State(state.clone()), Path(run.id))
        .await
        .expect("resume run");
    wait_for_terminal(&state, resumed.id).await;
    let resumed = storage
        .get_workflow_run(run.id)
        .await
        .expect("run query")
        .expect("resumed run");
    assert_eq!(
        resumed.state, "completed",
        "run error: {:?}",
        resumed.error_message
    );
    assert_eq!(
        resumed.final_output,
        Some(serde_json::json!({
            "started_with": ["claude", "claude"],
            "first": {
                "calls": 1, "answered": 1, "models": ["opus"], "families": ["claude"],
                "model": "opus", "family": "claude",
            },
            "second": {
                "calls": 1, "answered": 1, "models": ["sol"], "families": ["gpt"],
                "model": "sol", "family": "gpt",
            },
            "differ": true,
        }))
    );
    assert!(
        provider.requests.lock().expect("requests").is_empty(),
        "a replayed call must not ask a model again"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_timer_parks_after_a_completion_handoff() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::from([
            r#"{"wake": false, "reasoning": "completion is recorded"}"#,
        ])),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let park = CancellationToken::new();
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        run.topic_id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: None,
            per_route: Default::default(),
            max_total_tokens: None,
            reserved_closing_tokens: None,
            max_concurrent_agent_calls: None,
        },
        vec![],
        Arc::new(AtomicU32::new(0)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        park.clone(),
        50,
        rx,
    ));
    let pause = Arc::new(completion_handoff_test_support::Pause {
        run_id: run.id,
        entered: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
        observed_in_flight: AtomicU32::new(u32::MAX),
    });
    completion_handoff_test_support::install(Arc::clone(&pause));

    let (gate_reply, gate_receive) = oneshot::channel();
    tx.send(HostCommand::Gate {
        request: GateRequest {
            criteria: "record completion before a long wait".into(),
            model: None,
        },
        cancellation: CancellationToken::new(),
        reply: gate_reply,
    })
    .expect("gate");
    pause.entered.notified().await;
    assert_eq!(
        gate_receive
            .await
            .expect("gate reply")
            .expect("gate result")["wake"],
        false
    );

    let (timer_reply, mut timer_receive) = oneshot::channel();
    tx.send(HostCommand::Timer {
        ms: 100,
        timer_id: 0,
        cancellation: CancellationToken::new(),
        reply: timer_reply,
    })
    .expect("long timer after completion hand-off");
    let parked_signal =
        tokio::time::timeout(std::time::Duration::from_millis(250), park.cancelled()).await;
    pause.release.notify_one();
    completion_handoff_test_support::remove();
    assert_eq!(
        pause.observed_in_flight.load(Ordering::SeqCst),
        0,
        "the completion hand-off must publish idleness before the reply"
    );
    assert!(
        parked_signal.is_ok(),
        "the long timer must park while the completion hand-off is held"
    );

    let parked = storage
        .get_workflow_run(run.id)
        .await
        .expect("read parked run")
        .expect("run");
    assert_eq!(parked.state, "parked");
    assert!(parked.wake_at.is_some(), "parked run records its wake time");
    assert!(matches!(
        timer_receive.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));

    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_timer_with_nothing_in_flight_parks_the_run() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let park = CancellationToken::new();
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run.id,
        run.topic_id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget {
            max_agent_calls: None,
            per_route: Default::default(),
            max_total_tokens: None,
            reserved_closing_tokens: None,
            max_concurrent_agent_calls: None,
        },
        vec![],
        Arc::new(AtomicU32::new(0)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        park.clone(),
        50,
        rx,
    ));
    let (reply, mut receive) = oneshot::channel();
    tx.send(HostCommand::Timer {
        ms: 100,
        timer_id: 0,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("timer");
    // The park decision is the signal: state recorded, engine told to halt.
    park.cancelled().await;
    let parked = storage
        .get_workflow_run(run.id)
        .await
        .expect("get")
        .expect("run");
    assert_eq!(parked.state, "parked");
    assert!(
        parked.wake_at.is_some(),
        "a parked run records when it is due"
    );
    // The timer reply is held, never resolved: the halting engine must
    // not see a racing error it could catch.
    assert!(matches!(
        receive.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    drop(tx);
    task.await.expect("host loop");
}

/// A provider that holds its gate evaluation open, so the run has a
/// genuinely in-flight call while the test sends its next command.
struct BlockingGateProvider {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for BlockingGateProvider {
    fn model_id(&self) -> &str {
        "blocking-gate-model"
    }

    async fn complete(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(swage_core::CompletionResponse {
            content: r#"{"wake":true,"reasoning":"released"}"#.into(),
            usage: Some(swage_core::TokenUsage::new(1, 1)),
            finish_reason: swage_core::FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unimplemented!("gate evaluations use complete")
    }

    fn stream(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        unimplemented!("gate evaluations use complete")
    }
}

fn decision_hold(content: &str) -> HoldRequest {
    HoldRequest {
        content: content.into(),
        verdicts: vec!["ship".into(), "hold".into()],
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_raised_beside_an_armed_timer_refuses_the_park_and_keeps_its_engine() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let (tx, task) = spawn_event_loop(state.clone(), run.id, run.topic_id, vec![]);

    // Short of the park threshold, so this timer arms in process and is
    // still armed when the hold asks to park.
    let (timer_reply, _timer_receive) = oneshot::channel();
    tx.send(HostCommand::Timer {
        ms: 30_000,
        timer_id: 0,
        cancellation: CancellationToken::new(),
        reply: timer_reply,
    })
    .expect("arm a sibling timer");

    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Hold {
        request: decision_hold("ship it, or hold it?"),
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("raise the hold");

    let hold_id = wait_for_open_hold(&storage, run.id).await;
    let waiting = storage
        .get_workflow_run(run.id)
        .await
        .expect("read run")
        .expect("run");
    assert_eq!(
        waiting.state, "running",
        "an armed sibling timer refuses the durable park: parking would kill it unfired"
    );
    assert!(waiting.wake_at.is_none());

    // The engine stayed up, so the in-process watcher takes the answer.
    answer_open_hold(&state, hold_id).await;
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), receive)
        .await
        .expect("the refusing engine still watches its hold")
        .expect("hold reply")
        .expect("verdict");
    assert_eq!(answer["verdict"], "ship");

    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_queued_before_a_timer_keeps_the_engine_until_the_timer_fires() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let (tx, host) = queued_event_loop(state.clone(), run.id, run.topic_id, vec![]);

    let (hold_reply, hold_receive) = oneshot::channel();
    tx.send(HostCommand::Hold {
        request: decision_hold("ship it, or hold it?"),
        cancellation: CancellationToken::new(),
        reply: hold_reply,
    })
    .expect("queue the hold first");
    let (timer_reply, timer_receive) = oneshot::channel();
    tx.send(HostCommand::Timer {
        ms: 10,
        timer_id: 0,
        cancellation: CancellationToken::new(),
        reply: timer_reply,
    })
    .expect("queue the sibling timer second");

    // Start the consumer only once both messages are queued. A concurrently
    // running consumer could legitimately park before the timer is sent.
    let task = tokio::spawn(host);
    let fired = tokio::time::timeout(std::time::Duration::from_secs(2), timer_receive)
        .await
        .expect("the queued sibling timer fires without a replay")
        .expect("timer reply")
        .expect("timer result");
    assert_eq!(fired, serde_json::json!({"fired": true}));
    let (confirm_reply, confirm_receive) = oneshot::channel();
    tx.send(HostCommand::ConfirmTimer {
        timer_id: 0,
        reply: confirm_reply,
    })
    .expect("confirm the winning timer");
    confirm_receive
        .await
        .expect("timer confirmation reply")
        .expect("confirm timer");

    let hold_id = wait_for_open_hold(&storage, run.id).await;
    let waiting = storage
        .get_workflow_run(run.id)
        .await
        .expect("read run")
        .expect("run");
    assert_eq!(waiting.state, "running", "queued work refused the park");
    assert!(waiting.wake_at.is_none());

    answer_open_hold(&state, hold_id).await;
    let answer = hold_receive
        .await
        .expect("hold reply")
        .expect("hold answer");
    assert_eq!(answer["verdict"], "ship");
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_arriving_during_hold_parking_is_not_dispatched() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::from([
            r#"{"wake":true,"reasoning":"late work was dispatched"}"#,
        ])),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(Arc::clone(&provider)).await;
    let park = CancellationToken::new();
    let (tx, rx) = mpsc::unbounded_channel();
    let admission = Arc::new(StdMutex::new(HostCommandAdmission::default()));
    let live_budget = Arc::default();
    let host = Arc::new(ChannelWorkflowHost {
        tx,
        admission: Arc::clone(&admission),
        live_budget: Arc::clone(&live_budget),
    });
    let task = tokio::spawn(run_host_commands_with_budget(
        state,
        run.id,
        run.topic_id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget::default(),
        vec![],
        Arc::new(AtomicU32::new(0)),
        live_budget,
        Arc::new(Mutex::new(RouteTokenBudgetState::default())),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        park.clone(),
        PARK_TIMER_THRESHOLD_MS,
        admission,
        rx,
    ));

    host.post_run_event(
        RunEventPost {
            kind: "worker.completion".into(),
            payload: serde_json::json!({"worker": "w1"}),
        },
        CancellationToken::new(),
    )
    .await
    .expect("post an event for the late gate");

    let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_HOLD_PARK, run.id);
    let hold_host = Arc::clone(&host);
    let hold_task = tokio::spawn(async move {
        hold_host
            .raise_hold(
                decision_hold("ship it, or hold it?"),
                CancellationToken::new(),
            )
            .await
    });
    pause
        .entered
        .acquire()
        .await
        .expect("park hook remains open")
        .forget();

    let gate_host = Arc::clone(&host);
    let late_gate = tokio::spawn(async move {
        gate_host
            .evaluate_wake_gate(
                GateRequest {
                    criteria: "wake when the worker has settled".into(),
                    model: None,
                },
                CancellationToken::new(),
            )
            .await
    });
    tokio::task::yield_now().await;
    pause.release.add_permits(1);
    park.cancelled().await;

    let error = late_gate
        .await
        .expect("late gate task")
        .expect_err("a command admitted after parking starts must be refused");
    assert!(error.contains("parked"), "unexpected refusal: {error}");

    // Held-worker commands are admitted on the same terms as any other:
    // a run that has parked answers none of them.
    let opened = host
        .open_held_worker(
            HeldWorkerOpen {
                agent: Some("decider".into()),
                ..HeldWorkerOpen::default()
            },
            CancellationToken::new(),
        )
        .await
        .expect_err("opening a worker on a parked run must be refused");
    assert!(opened.contains("parked"), "unexpected refusal: {opened}");
    let closed = host
        .close_held_worker(Uuid::new_v4(), CancellationToken::new())
        .await
        .expect_err("closing a worker on a parked run must be refused");
    assert!(closed.contains("parked"), "unexpected refusal: {closed}");
    let staleness = host
        .held_worker_staleness(Uuid::new_v4(), CancellationToken::new())
        .await
        .expect_err("reading worker staleness on a parked run must be refused");
    assert!(
        staleness.contains("parked"),
        "unexpected refusal: {staleness}"
    );
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        0,
        "late work must never reach the provider"
    );
    assert_eq!(
        storage
            .get_workflow_run(run.id)
            .await
            .expect("read run")
            .expect("run")
            .state,
        "parked"
    );

    hold_task.abort();
    drop(host);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_does_not_park_over_commands_a_failed_park_handed_back() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::from([
            r#"{"wake":true,"reasoning":"the gate ran on a live run"}"#,
        ])),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(Arc::clone(&provider)).await;
    let park = CancellationToken::new();
    let (tx, rx) = mpsc::unbounded_channel();
    let admission = Arc::new(StdMutex::new(HostCommandAdmission::default()));
    let live_budget = Arc::default();
    let host = Arc::new(ChannelWorkflowHost {
        tx,
        admission: Arc::clone(&admission),
        live_budget: Arc::clone(&live_budget),
    });
    let task = tokio::spawn(run_host_commands_with_budget(
        state.clone(),
        run.id,
        run.topic_id,
        vec![],
        vec![],
        None,
        None,
        WorkflowBudget::default(),
        vec![],
        Arc::new(AtomicU32::new(0)),
        live_budget,
        Arc::new(Mutex::new(RouteTokenBudgetState::default())),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        park.clone(),
        PARK_TIMER_THRESHOLD_MS,
        admission,
        rx,
    ));

    // An undelivered event, so the late gate has something to judge and
    // reaches the provider rather than answering itself.
    host.post_run_event(
        RunEventPost {
            kind: "worker.completion".into(),
            payload: serde_json::json!({"worker": "w1"}),
        },
        CancellationToken::new(),
    )
    .await
    .expect("post an event for the late gate");

    // The first hold opens and closes admission for its park.
    let pause = workflow_pause_test_hook::install(PAUSE_BEFORE_HOLD_PARK, run.id);
    let first_host = Arc::clone(&host);
    let first_hold = tokio::spawn(async move {
        first_host
            .raise_hold(decision_hold("ship the first?"), CancellationToken::new())
            .await
    });
    pause
        .entered
        .acquire()
        .await
        .expect("park hook remains open")
        .forget();

    // A second hold and then a gate arrive while the first is parking.
    // Each is deferred at its send, so their order is fixed here: the
    // hold is handed back to the loop ahead of the gate.
    let mut second_hold =
        Box::pin(host.raise_hold(decision_hold("ship the second?"), CancellationToken::new()));
    assert!(futures::poll!(second_hold.as_mut()).is_pending());
    let mut late_gate = Box::pin(host.evaluate_wake_gate(
        GateRequest {
            criteria: "wake when the worker has settled".into(),
            model: None,
        },
        CancellationToken::new(),
    ));
    assert!(futures::poll!(late_gate.as_mut()).is_pending());

    // The first hold is answered before its park lands, so the park's
    // storage guard refuses it and both deferred commands come back to
    // the loop as queued work.
    let first_id = wait_for_open_hold(&storage, run.id).await;
    answer_open_hold(&state, first_id).await;
    pause.release.add_permits(1);
    let first = first_hold
        .await
        .expect("first hold task")
        .expect("the answered first hold reaches the script");
    assert_eq!(first["verdict"], "ship");

    // The second hold is processed with the gate still queued behind it:
    // it must not park, so the gate runs on a live run.
    late_gate
        .await
        .expect("a command a failed park handed back runs on the live run");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        storage
            .get_workflow_run(run.id)
            .await
            .expect("read run")
            .expect("run")
            .state,
        "running",
        "a hold must not park over a command the failed park handed back"
    );
    assert!(!park.is_cancelled());

    let second_id = storage
        .list_workflow_run_holds(run.id)
        .await
        .expect("list holds")
        .into_iter()
        .find(|hold| hold.state == "open")
        .expect("the second hold is still open")
        .id;
    answer_open_hold(&state, second_id).await;
    let second = second_hold
        .await
        .expect("the watched second hold reaches the script");
    assert_eq!(second["verdict"], "ship");

    drop(host);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_watcher_ends_when_a_guard_refused_wait_is_cancelled() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let (tx, task) = spawn_event_loop(state, run.id, run.topic_id, vec![]);

    let (timer_reply, _timer_receive) = oneshot::channel();
    tx.send(HostCommand::Timer {
        ms: 30_000,
        timer_id: 0,
        cancellation: CancellationToken::new(),
        reply: timer_reply,
    })
    .expect("arm a sibling timer");

    let cancellation = CancellationToken::new();
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Hold {
        request: decision_hold("ship it, or hold it?"),
        cancellation: cancellation.clone(),
        reply,
    })
    .expect("raise the hold");

    wait_for_open_hold(&storage, run.id).await;
    let waiting = storage
        .get_workflow_run(run.id)
        .await
        .expect("read run")
        .expect("run");
    assert_eq!(waiting.state, "running", "the timer refused the park");

    cancellation.cancel();
    let error = tokio::time::timeout(std::time::Duration::from_secs(5), receive)
        .await
        .expect("the in-process watcher ends on cancellation")
        .expect("hold reply")
        .expect_err("a cancelled hold does not produce a verdict");
    assert!(
        error.contains("WorkflowCancelledError"),
        "the watcher reports cancellation: {error}"
    );

    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_raised_beside_an_in_flight_call_refuses_the_park_and_keeps_its_engine() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Arc::new(BlockingGateProvider {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let (tx, task) = spawn_event_loop(state.clone(), run.id, run.topic_id, vec![]);

    send_post_event(
        &tx,
        "worker.completion",
        serde_json::json!({"worker": "w1"}),
    )
    .await
    .expect("post the event the gate reads");
    let (gate_reply, gate_receive) = oneshot::channel();
    tx.send(HostCommand::Gate {
        request: GateRequest {
            criteria: "wake when the worker has settled".into(),
            model: None,
        },
        cancellation: CancellationToken::new(),
        reply: gate_reply,
    })
    .expect("start a gate evaluation");
    // The evaluation is now inside the provider: the call is in flight.
    entered.notified().await;

    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Hold {
        request: decision_hold("ship it, or hold it?"),
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("raise the hold");

    let hold_id = wait_for_open_hold(&storage, run.id).await;
    let waiting = storage
        .get_workflow_run(run.id)
        .await
        .expect("read run")
        .expect("run");
    assert_eq!(
        waiting.state, "running",
        "an in-flight call refuses the durable park: wake replay would run it twice"
    );
    assert!(waiting.wake_at.is_none());

    answer_open_hold(&state, hold_id).await;
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), receive)
        .await
        .expect("the refusing engine still watches its hold")
        .expect("hold reply")
        .expect("verdict");
    assert_eq!(answer["verdict"], "ship");

    release.notify_one();
    assert_eq!(
        gate_receive
            .await
            .expect("gate reply")
            .expect("gate result")["wake"],
        true
    );
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_wait_beside_an_in_flight_call_refuses_the_park_and_takes_the_post_in_process() {
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Arc::new(BlockingGateProvider {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    let (tx, task) = spawn_event_loop(state.clone(), run.id, run.topic_id, vec![]);

    send_post_event(
        &tx,
        "worker.completion",
        serde_json::json!({"worker": "w1"}),
    )
    .await
    .expect("post the event the gate reads");
    let (gate_reply, gate_receive) = oneshot::channel();
    tx.send(HostCommand::Gate {
        request: GateRequest {
            criteria: "wake when the worker has settled".into(),
            model: None,
        },
        cancellation: CancellationToken::new(),
        reply: gate_reply,
    })
    .expect("start a gate evaluation");
    // The evaluation is now inside the provider: the call is in flight.
    entered.notified().await;

    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::AwaitEvent {
        request: AwaitEventRequest {
            kinds: vec!["operator.decision".into()],
        },
        reply,
    })
    .expect("wait for a decision");
    // The wait has been considered: a later post is answered by the
    // in-process watcher, so ask the loop something and read the run.
    send_post_event(&tx, "operator.note", serde_json::json!({}))
        .await
        .expect("the loop is still serving");
    let waiting = storage
        .get_workflow_run(run.id)
        .await
        .expect("read run")
        .expect("run");
    assert_eq!(
        waiting.state, "running",
        "an in-flight call refuses the durable park: wake replay would run it twice"
    );
    assert!(waiting.wake_at.is_none());

    send_post_event(
        &tx,
        "operator.decision",
        serde_json::json!({"verdict": "accept"}),
    )
    .await
    .expect("post the awaited event");
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), receive)
        .await
        .expect("the refusing engine still watches for the post")
        .expect("await reply")
        .expect("event");
    assert_eq!(answer["payload"]["verdict"], "accept");

    release.notify_one();
    assert_eq!(
        gate_receive
            .await
            .expect("gate reply")
            .expect("gate result")["wake"],
        true
    );
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_parked_event_wait_omits_an_abandoned_timer_deadline() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _) = scripted_state(&storage, vec![scripted_text_output("done")]);
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const worker = agentStart("finish first");
                await wait({watches: [worker], timerMs: 30000});
                await awaitEvent({kinds: ["operator.continue"]});
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_run_state(&storage, started.id, "parked").await;
    let Json(detail) = get_run(State(state), Path(started.id))
        .await
        .expect("run detail");
    assert!(detail.run.wake_at.is_some());
    assert!(
        detail
            .journal
            .iter()
            .any(|entry| entry.kind == WorkflowJournalEntryKind::Timer)
    );
    assert_eq!(detail.timer_wake_at, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_woken_run_replays_its_timer_with_the_remaining_time() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
    // A started timer entry whose recorded start is already further back
    // than the timer's length — how a woken parked run's journal looks.
    let request = serde_json::json!({ "ms": 80u64 });
    storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "timer".into(),
            args_hash: journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("intent");
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let (tx, task) = spawn_event_loop(state, run.id, run.topic_id, replay);
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Timer {
        ms: 80,
        timer_id: 0,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("timer");
    // The remainder is exhausted, so the timer owes an immediate firing —
    // not a fresh 80ms, and above all not a re-park.
    let fired = tokio::time::timeout(std::time::Duration::from_secs(5), receive)
        .await
        .expect("timer fired promptly")
        .expect("reply")
        .expect("fired");
    assert_eq!(fired, serde_json::json!({"fired": true}));
    let (confirm_reply, confirm_receive) = oneshot::channel();
    tx.send(HostCommand::ConfirmTimer {
        timer_id: 0,
        reply: confirm_reply,
    })
    .expect("confirm");
    confirm_receive
        .await
        .expect("confirm reply")
        .expect("confirmed");
    drop(tx);
    task.await.expect("host loop");
    let journal = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal after");
    assert_eq!(journal[0].status, "completed");
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_inline_agent_prompt_fails_after_journalling_valid_work() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "valid task result",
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

    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"await agent("Valid authored task");
            await agent({ task: "Invalid authored task" });"#
                .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start invalid inline run");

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
            .is_some_and(|message| message.contains("agent prompt must be a string")),
        "unexpected terminal error: {:?}",
        run.error_message
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);

    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let agent_calls = journal
        .iter()
        .filter(|entry| entry.kind == "agent_call")
        .collect::<Vec<_>>();
    assert_eq!(
        agent_calls.len(),
        1,
        "only the valid call should reach the journal: {journal:?}"
    );
    assert_eq!(agent_calls[0].status, "completed");
    assert_eq!(
        agent_calls[0].request["prompt"],
        Value::String("Valid authored task".into())
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_author_errors_fail_without_starting_a_worker_or_child() {
    for (source, call_kind, expected_error, expected_statuses) in [
        (
            r#"await agent("bad schema", { schema: { type: 7 } });"#,
            "agent_call",
            "agent schema is invalid",
            [].as_slice(),
        ),
        (
            r#"await workflow("missing workflow", {});"#,
            "workflow_call",
            "workflow script \"missing workflow\" was not found",
            ["failed"].as_slice(),
        ),
    ] {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let (script, _) = storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: topic.id,
                name: format!("pre-spawn {call_kind}"),
                description: String::new(),
                source: source.into(),
                delivery_grant: None,
                captured_sources_grant: false,
                authoring_session_id: None,
                limits_handed_on: None,
            })
            .await
            .expect("script");
        let Json(started) = start_saved_run(
            State(state.clone()),
            Path(script.id),
            Json(StartWorkflowRunRequest {
                args: Value::Null,
                budget: None,
            }),
        )
        .await
        .expect("start");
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
                .is_some_and(|message| message.contains(expected_error)),
            "expected {expected_error} in {:?}",
            run.error_message
        );
        let journal = storage
            .list_workflow_journal(started.id)
            .await
            .expect("journal");
        assert_eq!(
            journal
                .iter()
                .filter(|entry| entry.kind == call_kind)
                .map(|entry| entry.status.as_str())
                .collect::<Vec<_>>(),
            expected_statuses,
            "{journal:#?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_agent_option_run_records_its_name_without_worker_dispatch() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([scripted_text_output(
            "unexpected worker dispatch",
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
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "unknown agent option".into(),
            description: String::new(),
            source: r#"await agent("inspect the unit", { bogusOption: true });"#.into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
        })
        .await
        .expect("script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "failed");
    let message = run.error_message.as_deref().expect("recorded failure");
    assert!(
        message.contains("UnknownAgentOptionError: unknown agent() option 'bogusOption'"),
        "the run record must name the author error and option: {message}"
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    assert!(
        !journal.iter().any(|entry| entry.kind == "agent_call"),
        "a rejected option must not create a worker call: {journal:#?}"
    );
    assert!(provider.requests.lock().expect("requests").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_caught_missing_workflow_keeps_positional_replay_dense() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let _skill_root = crate::skill::TestSkillRootGuard::empty(topic.id);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "child".into(),
            description: String::new(),
            source: "return { doubled: args.value * 2 };".into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
        })
        .await
        .expect("child script");
    let (parent, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "parent".into(),
            description: String::new(),
            source: r#"try {
                await workflow("missing workflow", {});
            } catch (error) {
                log(`caught ${error.name}`);
            }
            return await workflow("child", { value: 21 });"#
                .into(),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
        })
        .await
        .expect("parent script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(parent.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed");
    assert_eq!(run.final_output, Some(serde_json::json!({"doubled": 42})));
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    assert!(
        journal.iter().any(|entry| entry.kind == "log"
            && entry
                .request
                .get("message")
                .and_then(Value::as_str)
                .is_some_and(|message| message.contains("WorkflowReferenceError"))),
        "the script must catch the named reference error: {journal:#?}"
    );
    for (index, entry) in journal
        .iter()
        .filter(|entry| is_positional_journal_entry(entry))
        .enumerate()
    {
        assert_eq!(
            entry.seq, index as u64,
            "journalled commands must stay positionally dense: {journal:#?}"
        );
    }

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _ = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;
    let resumed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(resumed.state, "completed");
    assert_eq!(
        resumed.final_output,
        Some(serde_json::json!({"doubled": 42})),
        "the recorded missing reference must not displace the recorded child call"
    );
    let replayed = storage
        .list_workflow_journal(started.id)
        .await
        .expect("replay journal");
    let child_entries = |entries: &[WorkflowJournalRecord]| {
        entries
            .iter()
            .filter(|entry| entry.kind == "workflow_call")
            .map(|entry| (entry.id, entry.status.clone()))
            .collect::<Vec<_>>()
    };
    let recorded = child_entries(&journal);
    assert_eq!(
        recorded
            .iter()
            .map(|(_, status)| status.as_str())
            .collect::<Vec<_>>(),
        ["failed", "completed"]
    );
    assert_eq!(child_entries(&replayed), recorded);
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_placed_agent_schema_fails_before_worktree_provisioning() {
    let fixture = tempfile::tempdir().expect("scratch fixture");
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);

    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    grant_workspace(storage.as_ref(), topic.id, &repo).await;
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"));
    let cwd = serde_json::to_string(&repo.to_string_lossy()).expect("serialise cwd");
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "invalid placed schema".into(),
            description: String::new(),
            source: format!(
                r#"await agent("bad schema", {{ cwd: {cwd}, isolation: "worktree", schema: {{ type: 7 }} }});"#
            ),
            delivery_grant: None,
            captured_sources_grant: false,
            authoring_session_id: None,
            limits_handed_on: None,
        })
        .await
        .expect("script");

    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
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
            .is_some_and(|message| message.contains("agent schema is invalid")),
        "expected schema error in {:?}",
        run.error_message
    );
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    assert!(
        !journal.iter().any(|entry| entry.kind == "worker_placement"),
        "invalid call must not journal placement: {journal:#?}"
    );
    assert!(
        state.worktree_host.list_owner(started.id).await.is_empty(),
        "invalid call must not provision a worktree"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn timer_won_wait_is_journalled_and_replays_the_same_winner() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "const wake = await wait({ timerMs: 10 }); return wake.wake;".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;
    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed");
    assert_eq!(run.final_output, Some(serde_json::json!("timer")));
    let journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    let timer = journal
        .iter()
        .find(|entry| entry.kind == "timer")
        .expect("timer entry");
    assert_eq!(timer.status, "completed");
    assert_eq!(timer.result, Some(serde_json::json!({"fired": true})));
    assert_eq!(timer.request, serde_json::json!({"ms": 10}));

    // Genuine replay: interrupt the finished run and resume it. The
    // completed timer entry must replay instantly to the same winner,
    // adding no second timer entry to the journal.
    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _resumed = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;
    let replayed = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(replayed.state, "completed");
    assert_eq!(replayed.final_output, Some(serde_json::json!("timer")));
    let replay_journal = storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal");
    assert_eq!(
        replay_journal
            .iter()
            .filter(|entry| entry.kind == "timer")
            .count(),
        1
    );
}

/// Taken up again, a run gives a decision or an event back in the order the
/// script first had it, though what finished before it was asked for later.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_run_passes_a_wait_that_a_later_call_finished_before() {
    for held in [true, false] {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        crate::test_support::register_test_agent(storage.as_ref(), "worker").await;
        let (state, provider) = scripted_state(&storage, vec![scripted_text_output("looked")]);
        let wait = if held {
            r#"hold({ content: "Ship the release?", verdicts: ["ship", "hold"] })"#
        } else {
            r#"awaitEvent({ kinds: ["operator.decision"] })"#
        };
        let source = format!(
            r#"
            const order = [];
            await Promise.all([
                {wait}.then(() => order.push("decision")),
                agent("look", {{ agent: "worker" }}).then(() => order.push("worker")),
            ]);
            return order;
            "#
        );
        let Json(started) = start_inline_run(
            State(state.clone()),
            Path(topic.id),
            Json(StartInlineWorkflowRunRequest {
                source,
                args: Value::Null,
                budget: None,
            }),
        )
        .await
        .expect("start");
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !storage
                .list_workflow_journal(started.id)
                .await
                .expect("journal")
                .iter()
                .any(|entry| entry.kind == "agent_call" && entry.status == "completed")
            {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the worker finishes first");
        if held {
            let hold = wait_for_open_hold(&storage, started.id).await;
            answer_open_hold(&state, hold).await;
        } else {
            crate::workflow::run_event::post_run_event(
                State(state.clone()),
                crate::config_change::RouteCaller::default(),
                Path(started.id),
                Json(PostWorkflowRunEventRequest {
                    kind: "operator.decision".into(),
                    payload: serde_json::json!({"verdict": "ship"}),
                }),
            )
            .await
            .expect("post");
        }
        let finished = wait_for_run_state(&storage, started.id, "completed").await;
        let order = Some(serde_json::json!(["worker", "decision"]));
        assert_eq!(finished.final_output, order);

        storage
            .update_workflow_run_state(started.id, "interrupted", None, None, None)
            .await
            .expect("simulate restart");
        resume_run(State(state.clone()), Path(started.id))
            .await
            .expect("resume");
        let again = wait_for_run_state(&storage, started.id, "completed").await;
        assert_eq!(again.final_output, order, "held: {held}");
        assert_eq!(provider.requests.lock().expect("requests").len(), 1);
    }
}

/// A script that is stopped before it asks again for what finished first
/// leaves nothing waiting for it, or the run could never record its ending.
#[tokio::test(flavor = "multi_thread")]
async fn a_replayed_wait_lets_a_stopped_run_end() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _) = scripted_state(&storage, vec![]);
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .expect("run");
    let hold = decision_hold("ship it, or hold it?");
    let raised = serde_json::json!({
        "action": "raise", "content": hold.content, "verdicts": hold.verdicts,
    });
    for (seq, kind, request) in [
        (0, "hold", raised),
        (1, "agent_call", serde_json::json!({"prompt": "look"})),
    ] {
        storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq,
                kind: kind.into(),
                args_hash: journal_args_hash(&request),
                request,
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("journal entry");
    }
    let entries = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    for kind in ["agent_call", "hold"] {
        let entry = entries.iter().find(|entry| entry.kind == kind).unwrap();
        storage
            .complete_workflow_journal_entry(entry.id, serde_json::json!({"verdict": "ship"}))
            .await
            .expect("complete");
    }
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let (tx, task) = spawn_event_loop(state, run.id, run.topic_id, replay);
    let (reply, _waiting) = oneshot::channel();
    tx.send(HostCommand::Hold {
        request: hold,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("raise the hold");
    drop(tx);
    tokio::time::timeout(std::time::Duration::from_secs(5), task)
        .await
        .expect("the loop ends with its script")
        .expect("command loop");
}
