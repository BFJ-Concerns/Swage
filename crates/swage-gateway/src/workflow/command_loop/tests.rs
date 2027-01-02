use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::board::BoardFollowRequest;
use swage_protocol::client::workflow::{
    PostWorkflowRunEventRequest, StartInlineWorkflowRunRequest, StartWorkflowRunRequest,
    WorkflowBudget, WorkflowCallUsage, WorkflowJournalEntryKind, WorkflowJournalResult,
    WorkflowRunEventSource,
};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, NewWorkflowScript, SqliteStorage, Storage,
    TopicStore, WorkflowJournalRecord, WorkflowStore,
};
use swage_workflow::{
    AgentCallRequest, AgentCallResult, AwaitEventRequest, GateRequest, HeldWorkerOpen, HoldRequest,
    RunEventPost, WorkflowCallRequest, WorkflowHost, journal_args_hash,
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
    workflow_test_state,
};

#[tokio::test(flavor = "multi_thread")]
async fn script_discussions_keep_their_links_and_a_follower_who_left_stays_out_on_resume() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const writer = await session({ label: "writer" });
                const board = await openBoard({ workers: [
                    { worker_id: writer.workerId, address: "writer", responsibility: "Draft copy" }
                ] });
                const draft = { title: "Draft", body: "Read the opening." };
                const first = await openDiscussion({ ...draft, followers: ["@writer", "operator"] });
                const second = await openDiscussion(draft);
                await awaitEvent({ kinds: ["operator.continue"] });
                return { board, first, second };
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_run_state(&storage, run.id, "parked").await;
    let board = storage.board_snapshot(run.id).await.expect("board");
    let [first, second] = board.posts.as_slice() else {
        panic!("expected two discussions, got {:?}", board.posts);
    };
    assert_ne!(first.id, second.id);
    let Json(detail) = get_run(State(state.clone()), Path(run.id))
        .await
        .expect("run detail");
    for post in &board.posts {
        assert_eq!(post.source.surface, "script");
        let entry = detail
            .journal
            .iter()
            .find(|entry| entry.id == post.post.request_id)
            .expect("the opening post identifies its journal entry");
        assert_eq!(
            entry.result,
            Some(WorkflowJournalResult::Board {
                run_id: run.id,
                discussion_id: Some(post.id),
                post_id: Some(post.id),
                requests: None,
            })
        );
    }
    assert_eq!(board.deliveries.len(), 2);
    assert!(board.deliveries.iter().all(|item| item.post_id == first.id));
    let operator = board
        .directory
        .members
        .iter()
        .find(|member| member.address == "operator")
        .expect("operator")
        .id;
    assert!(
        board
            .followers
            .iter()
            .any(|f| f.member_id == operator && f.discussion_id == first.id)
    );
    storage
        .set_board_following(
            run.id,
            operator,
            BoardFollowRequest {
                discussion_id: first.id,
                following: false,
            },
            WorkflowRunEventSource {
                surface: "operator".into(),
                agent_id: None,
                agent_display_name: None,
                session_id: None,
                turn_id: None,
            },
        )
        .await
        .expect("write")
        .expect("leave");

    crate::workflow::run_event::post_run_event(
        State(state),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.continue".into(),
            payload: Value::Null,
        }),
    )
    .await
    .expect("wake the run");
    let finished = wait_for_run_state(&storage, run.id, "completed").await;
    let link = |id: Uuid| {
        serde_json::json!({
            "run_id": run.id, "discussion_id": id, "post_id": id
        })
    };
    assert_eq!(
        finished.final_output,
        Some(serde_json::json!({
            "board": {"run_id": run.id},
            "first": link(first.id),
            "second": link(second.id),
        }))
    );
    let resumed = storage.board_snapshot(run.id).await.expect("resumed board");
    assert_eq!(resumed.posts.len(), 2);
    assert_eq!(resumed.deliveries.len(), 2);
    assert!(!resumed.followers.iter().any(|f| f.member_id == operator));
}

#[tokio::test(flavor = "multi_thread")]
async fn script_board_errors_are_catchable_and_leave_the_board_usable() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.expect("topic");
    let Json(run) = start_inline_run(
        State(state),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const check = async call => {
                    try { await call(); }
                    catch (error) {
                        if (error.name === "BoardError") return;
                        throw error;
                    }
                    throw new Error("Accepted " + call);
                };
                const draft = { title: "Draft", body: "Read the opening." };
                await check(() => openBoard([[]]));
                await check(() => openDiscussion(draft));
                const worker = await session();
                const seat = { worker_id: worker.workerId, address: "writer", responsibility: "Draft copy" };
                await check(() => openBoard({ workers: [{ ...seat, address: "operator" }] }));
                await close(worker);
                await check(() => openBoard({ workers: [seat] }));
                await openBoard({ workers: [] });
                await check(() => openBoard({ workers: [] }));
                await check(() => openDiscussion({ ...draft, followers: "operator" }));
                await check(() => openDiscussion({ ...draft, followers: ["operator", "writer"] }));
                await check(() => openDiscussion({ ...draft, request_id: worker.workerId }));
                return (await openDiscussion(draft)).run_id;
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    let finished = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(finished.final_output, Some(serde_json::json!(run.id)));
    let board = storage.board_snapshot(run.id).await.expect("board");
    assert_eq!(board.posts.len(), 1);
    assert!(board.deliveries.is_empty());
}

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
#[derive(Default)]
struct BlockingGateProvider {
    workers: AtomicUsize,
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
        self.workers.fetch_add(1, Ordering::SeqCst);
        Box::pin(futures::stream::pending())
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

    // The timer is the other call still at work until its win is confirmed.
    // Once it is, the run may sleep on the open question.
    let hold_id = wait_for_open_hold(&storage, run.id).await;
    let waiting = storage
        .get_workflow_run(run.id)
        .await
        .expect("read run")
        .expect("run");
    assert_eq!(waiting.state, "running", "queued work refused the park");
    assert!(waiting.wake_at.is_none());

    answer_open_hold(&state, hold_id).await;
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
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let provider = Arc::new(BlockingGateProvider {
        workers: AtomicUsize::new(0),
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    });
    let (storage, state, run) = event_gate_fixture(provider).await;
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
    // it must not park, so the gate runs on a live run. Once the gate has
    // ended the run may sleep, so look while the model is still judging it.
    tokio::time::timeout(crate::test_support::HANG_BOUND, entered.notified())
        .await
        .expect("a command a failed park handed back runs on the live run");
    let second_id = storage
        .list_workflow_run_holds(run.id)
        .await
        .expect("list holds")
        .into_iter()
        .find(|hold| hold.state == "open")
        .expect("the second hold is open before the gate starts")
        .id;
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

    answer_open_hold(&state, second_id).await;
    let second = second_hold
        .await
        .expect("the watched second hold reaches the script");
    assert_eq!(second["verdict"], "ship");
    release.notify_one();
    late_gate.await.expect("the gate is judged");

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
        ..Default::default()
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
        ..Default::default()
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
        cancellation: tokio_util::sync::CancellationToken::new(),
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
                held_by: None,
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
            held_by: None,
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
            held_by: None,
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
            held_by: None,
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
            held_by: None,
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

/// What one command's journal entry holds as a run is taken up again.
struct Recorded {
    kind: &'static str,
    request: Value,
    outcome: Option<Result<Value, &'static str>>,
}

impl Recorded {
    /// The call `agent(prompt)` makes, answered with its own prompt where
    /// `outcome` is `Ok`.
    fn agent(prompt: &str, outcome: Option<Result<(), &'static str>>) -> Self {
        let request = AgentCallRequest {
            max_attempts: 3,
            ..swage_workflow::fixtures::agent_call_request(prompt.into())
        };
        let answer = AgentCallResult {
            output: Value::String(prompt.into()),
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
        };
        Self {
            kind: "agent_call",
            request: serde_json::to_value(&request).expect("agent request"),
            outcome: outcome.map(|outcome| {
                outcome.map(|()| serde_json::to_value(answer).expect("agent answer"))
            }),
        }
    }

    fn timer(ms: u64, won: bool) -> Self {
        Self {
            kind: "timer",
            request: serde_json::json!({ "ms": ms }),
            outcome: won.then(|| Ok(serde_json::json!({"fired": true}))),
        }
    }

    fn hold(request: &HoldRequest) -> Self {
        Self {
            kind: "hold",
            request: serde_json::json!({
                "action": "raise", "content": request.content, "verdicts": request.verdicts,
            }),
            outcome: None,
        }
    }
}

/// A run of `source` the gateway stopped under, its journal holding
/// `entries` by position, those with an outcome finished in the order
/// `finished` names their positions. Returns the journal's entry ids too.
async fn interrupted_run(
    storage: &Arc<SqliteStorage>,
    source: &str,
    budget: WorkflowBudget,
    entries: Vec<Recorded>,
    finished: &[usize],
) -> (Uuid, Vec<Uuid>) {
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: serde_json::to_value(budget).expect("budget"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let mut ids = Vec::new();
    for (seq, entry) in entries.iter().enumerate() {
        let intent = storage
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run.id,
                seq: seq as u64,
                kind: entry.kind.into(),
                args_hash: journal_args_hash(&entry.request),
                request: entry.request.clone(),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .expect("journal entry");
        ids.push(intent.id);
    }
    for &position in finished {
        match entries[position].outcome.clone().expect("an outcome") {
            Ok(result) => storage
                .complete_workflow_journal_entry(ids[position], result)
                .await
                .expect("complete the entry"),
            Err(error) => storage
                .fail_workflow_journal_entry(ids[position], error)
                .await
                .expect("fail the entry"),
        };
    }
    storage
        .update_workflow_run_state(run.id, "interrupted", None, None, None)
        .await
        .expect("interrupt the run");
    (run.id, ids)
}

/// Taken up again, a run gets past every call it had finished, however many
/// it started together and however few may run at a time: a finished call
/// asks no model, so it takes no place from one that must be heard first.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_run_gets_past_more_finished_calls_than_may_run_together() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (state, provider) = scripted_state(&storage, vec![]);
    let (run_id, _) = interrupted_run(
        &storage,
        r#"
        const heard = [];
        const calls = ["one", "two", "three"].map(
            (name) => agent(name).then((answer) => heard.push(answer)),
        );
        log("asked");
        await Promise.all(calls);
        return heard;
        "#,
        WorkflowBudget {
            max_concurrent_agent_calls: Some(1),
            ..Default::default()
        },
        ["one", "two", "three"]
            .into_iter()
            .map(|name| Recorded::agent(name, Some(Ok(()))))
            .chain([Recorded {
                kind: "log",
                request: serde_json::json!({"message": "asked"}),
                outcome: Some(Ok(Value::Null)),
            }])
            .collect(),
        &[3, 2, 1, 0],
    )
    .await;

    resume_run(State(state.clone()), Path(run_id))
        .await
        .expect("resume");

    let run = wait_for_run_state(&storage, run_id, "completed").await;
    assert_eq!(
        run.final_output,
        Some(serde_json::json!(["three", "two", "one"]))
    );
    assert!(provider.requests.lock().expect("requests").is_empty());
}

/// A script that goes by whichever came first takes the way it took before:
/// answers and failures reach it in the order they first did, a failure
/// waiting its turn like any other answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_run_hears_answers_and_failures_in_the_order_it_first_did() {
    const CALLS: usize = 8;
    let source = r#"
        const heard = [];
        await Promise.all(args_names.map((name) => agent(name).then(
            () => heard.push(name),
            () => heard.push(`${name} failed`),
        )));
        return heard;
    "#
    .replace(
        "args_names",
        &serde_json::json!(
            (0..CALLS)
                .map(|call| format!("call {call}"))
                .collect::<Vec<_>>()
        )
        .to_string(),
    );
    // Each order finishes some later call before an earlier one. The odd
    // calls failed.
    for step in [1, 3, 5, 7] {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let (state, _) = scripted_state(&storage, vec![]);
        let finished = (1..=CALLS)
            .map(|place| (CALLS * step - place * step) % CALLS)
            .collect::<Vec<_>>();
        let (run_id, _) = interrupted_run(
            &storage,
            &source,
            WorkflowBudget::default(),
            (0..CALLS)
                .map(|call| {
                    let outcome = if call % 2 == 1 {
                        Err("the model went away")
                    } else {
                        Ok(())
                    };
                    Recorded::agent(&format!("call {call}"), Some(outcome))
                })
                .collect(),
            &finished,
        )
        .await;

        resume_run(State(state.clone()), Path(run_id))
            .await
            .expect("resume");

        let run = wait_for_run_state(&storage, run_id, "completed").await;
        let expected = finished
            .iter()
            .map(|call| match call % 2 {
                1 => format!("call {call} failed"),
                _ => format!("call {call}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(run.final_output, Some(serde_json::json!(expected)));
    }
}

/// A wait the timer won is won by the timer again, though the call it
/// watched finished before the run was taken up.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_run_hears_a_timer_before_the_call_that_finished_after_it() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (state, _) = scripted_state(&storage, vec![]);
    let (run_id, _) = interrupted_run(
        &storage,
        r#"
        const slow = agentStart("slow");
        const first = await wait({ watches: [slow], timerMs: 10 });
        return [first.wake, await slow.result];
        "#,
        WorkflowBudget::default(),
        vec![
            Recorded::agent("slow", Some(Ok(()))),
            Recorded::timer(10, true),
        ],
        &[1, 0],
    )
    .await;

    resume_run(State(state.clone()), Path(run_id))
        .await
        .expect("resume");

    let run = wait_for_run_state(&storage, run_id, "completed").await;
    assert_eq!(run.final_output, Some(serde_json::json!(["timer", "slow"])));
}

/// What is new since the run stopped comes after everything it had heard: a
/// decision given while the gateway was down, and a timer that ran out then.
#[tokio::test(flavor = "multi_thread")]
async fn a_resumed_run_hears_what_is_new_after_what_it_had_heard() {
    for held in [true, false] {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let (state, _) = scripted_state(&storage, vec![]);
        let hold = decision_hold("ship it, or hold it?");
        let (wait, waited) = if held {
            (
                format!(
                    "hold({})",
                    serde_json::json!({"content": hold.content, "verdicts": hold.verdicts})
                ),
                Recorded::hold(&hold),
            )
        } else {
            ("wait({ timerMs: 1 })".to_owned(), Recorded::timer(1, false))
        };
        let (run_id, entries) = interrupted_run(
            &storage,
            &format!(
                r#"
                const heard = [];
                await Promise.all([
                    {wait}.then(() => heard.push("new")),
                    (async () => {{
                        heard.push(await agent("one"));
                        heard.push(await agent("two"));
                        heard.push(await agent("three"));
                    }})(),
                ]);
                return heard;
                "#
            ),
            WorkflowBudget::default(),
            vec![
                waited,
                Recorded::agent("one", Some(Ok(()))),
                Recorded::agent("two", Some(Ok(()))),
                Recorded::agent("three", Some(Ok(()))),
            ],
            &[1, 2, 3],
        )
        .await;
        if held {
            let hold = storage
                .create_workflow_run_hold(swage_storage::NewWorkflowRunHold {
                    run_id,
                    journal_entry_id: entries[0],
                    content: hold.content,
                    verdicts: hold.verdicts,
                })
                .await
                .expect("open the hold");
            answer_open_hold(&state, hold.id).await;
        }

        // Answering may take the run up itself.
        let _ = resume_run(State(state.clone()), Path(run_id)).await;

        let run = wait_for_run_state(&storage, run_id, "completed").await;
        assert_eq!(
            run.final_output,
            Some(serde_json::json!(["one", "two", "three", "new"])),
            "held: {held}"
        );
    }
}

/// A call that finishes while the run is still hearing what it had heard
/// waits its turn without keeping the run's spending from the commands that
/// must be answered before it.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_answer_waiting_its_turn_leaves_a_resumed_run_its_budget() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (state, _) = scripted_state(&storage, vec![scripted_text_output("new")]);
    let (run_id, entries) = interrupted_run(
        &storage,
        "",
        WorkflowBudget::default(),
        vec![
            Recorded::agent("new", None),
            Recorded {
                kind: "budget",
                request: serde_json::json!({"budget": "snapshot"}),
                outcome: Some(Ok(serde_json::json!({"winding_down": true}))),
            },
            Recorded::agent("recorded", Some(Ok(()))),
        ],
        &[1, 2],
    )
    .await;
    let run = storage
        .get_workflow_run(run_id)
        .await
        .expect("run")
        .expect("present");
    let replay = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let (tx, host) = spawn_event_loop(state, run_id, run.topic_id, replay);
    let ask = |prompt: &str| {
        let (reply, answer) = oneshot::channel();
        tx.send(HostCommand::Agent {
            resolved_working_directory: None,
            request: AgentCallRequest {
                max_attempts: 3,
                ..swage_workflow::fixtures::agent_call_request(prompt.into())
            },
            cancellation: CancellationToken::new(),
            reply,
        })
        .expect("ask an agent");
        answer
    };
    let within = std::time::Duration::from_secs(10);

    let mut new = ask("new");
    tokio::time::timeout(within, async {
        while storage
            .list_workflow_journal(run_id)
            .await
            .expect("journal")
            .iter()
            .any(|entry| entry.id == entries[0] && entry.status == "started")
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        // Its answer has still to reach its place in the order.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    })
    .await
    .expect("the new call finishes");

    let (reply, snapshot) = oneshot::channel();
    tx.send(HostCommand::BudgetSnapshot { reply })
        .expect("ask for the budget");
    let snapshot = tokio::time::timeout(within, snapshot)
        .await
        .expect("the budget is read while the new answer waits")
        .expect("a reply")
        .expect("a reading");
    assert_eq!(snapshot["winding_down"], true);
    assert!(new.try_recv().is_err(), "the new answer waits its turn");

    let recorded = tokio::time::timeout(within, ask("recorded"))
        .await
        .expect("the recorded answer comes")
        .expect("a reply")
        .expect("an answer");
    assert_eq!(recorded.output, "recorded");
    let new = tokio::time::timeout(within, new)
        .await
        .expect("the new answer comes after it")
        .expect("a reply")
        .expect("an answer");
    assert_eq!(new.output, "new");

    drop(tx);
    host.await.expect("host loop");
}

/// Whatever kind of command an answer belongs to, it keeps its place from the
/// moment the command is taken up: a gate, a child workflow and an agent that
/// could not be placed, each beside a finished agent call. Both commands are
/// waiting when the loop starts, and it has the one thread, so nothing runs
/// between its taking one and the next.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_recorded_answer_of_any_kind_keeps_its_place() {
    let gate = GateRequest {
        criteria: "worth waking for".into(),
        model: None,
    };
    let child = WorkflowCallRequest {
        name: "child".into(),
        args: Value::Null,
        specialist_request: None,
    };
    let beside = |kind, request, outcome| {
        vec![
            Recorded {
                kind,
                request,
                outcome: Some(outcome),
            },
            Recorded::agent("beside", Some(Ok(()))),
        ]
    };
    // Each with the positions in the order the script first heard them.
    for (kind, request, outcome, heard) in [
        (
            "gate",
            serde_json::to_value(&gate).expect("gate request"),
            Ok(serde_json::json!({"wake": true})),
            [0, 1],
        ),
        (
            "workflow_call",
            serde_json::to_value(&child).expect("child request"),
            Ok(serde_json::json!("child")),
            [0, 1],
        ),
        (
            "worker_placement",
            serde_json::json!({"cwd": "/gone", "isolation": null}),
            Err("no such directory"),
            [1, 0],
        ),
    ] {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let (state, _) = scripted_state(&storage, vec![]);
        let (run_id, _) = interrupted_run(
            &storage,
            "",
            WorkflowBudget::default(),
            beside(kind, request, outcome),
            &heard,
        )
        .await;
        let run = storage
            .get_workflow_run(run_id)
            .await
            .expect("run")
            .expect("present");
        let replay = storage
            .list_workflow_journal(run_id)
            .await
            .expect("journal");
        let (tx, host) = queued_event_loop(state, run_id, run.topic_id, replay);

        let taken = [CancellationToken::new(), CancellationToken::new()];
        let send = |position: usize, command| {
            tx.send(HostCommand::Attended {
                cancellation: CancellationToken::new(),
                command: Box::new(command),
                heard: taken[position].clone(),
            })
            .expect("send the command");
        };
        let cancellation = CancellationToken::new();
        let agent = |prompt: &str| AgentCallRequest {
            max_attempts: 3,
            ..swage_workflow::fixtures::agent_call_request(prompt.into())
        };
        let (value_reply, value) = oneshot::channel();
        let (unplaced_reply, unplaced) = oneshot::channel();
        send(
            0,
            match kind {
                "gate" => HostCommand::Gate {
                    request: gate.clone(),
                    cancellation: cancellation.clone(),
                    reply: value_reply,
                },
                "workflow_call" => HostCommand::Workflow {
                    request: child.clone(),
                    cancellation: cancellation.clone(),
                    reply: value_reply,
                },
                _ => HostCommand::DispatchAgent {
                    request: AgentCallRequest {
                        cwd: Some("/gone".into()),
                        ..agent("unplaced")
                    },
                    cancellation: cancellation.clone(),
                    reply: unplaced_reply,
                },
            },
        );
        let (beside_reply, beside) = oneshot::channel();
        send(
            1,
            HostCommand::Agent {
                request: agent("beside"),
                resolved_working_directory: None,
                cancellation,
                reply: beside_reply,
            },
        );
        let host = tokio::spawn(host);
        let mut answers: [std::pin::Pin<Box<dyn Future<Output = bool>>>; 2] = [
            Box::pin(async move {
                tokio::select! {
                    Ok(answer) = value => answer.is_ok(),
                    Ok(answer) = unplaced => answer.is_err(),
                }
            }),
            Box::pin(async move { beside.await.expect("a reply").is_ok() }),
        ];

        let within = std::time::Duration::from_secs(10);
        let [first, second] = heard;
        let got = tokio::time::timeout(within, &mut answers[first]).await;
        assert_eq!(got, Ok(true), "{kind}: what was heard first comes first");
        let early = std::time::Duration::from_millis(100);
        let early = tokio::time::timeout(early, &mut answers[second]).await;
        assert!(early.is_err(), "{kind}: nothing overtakes the first answer");
        taken[first].cancel();
        let got = tokio::time::timeout(within, &mut answers[second]).await;
        assert_eq!(got, Ok(true), "{kind}: the second follows the first");
        taken[second].cancel();

        drop(tx);
        host.await.expect("host loop");
    }
}

/// A gap between two calls in the same turn of the script is not a wait.
/// Give the gateway time to record the first question in that gap.
#[tokio::test(flavor = "multi_thread")]
async fn parking_waits_for_both_questions_in_one_turn_of_the_script() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _) = scripted_state(&storage, vec![]);
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const first = hold({ content: "First?", verdicts: ["ship", "hold"] });
                for (let i = 0; i < 50000; ++i) await Promise.resolve();
                const second = hold({ content: "Second?", verdicts: ["ship", "hold"] });
                return (await Promise.race([first, second])).content;
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_run_state(&storage, run.id, "parked").await;
    let holds = storage
        .list_workflow_run_holds(run.id)
        .await
        .expect("questions");
    assert_eq!(holds.len(), 2);
    answer_open_hold(
        &state,
        holds.iter().find(|h| h.content == "Second?").unwrap().id,
    )
    .await;
    let ended = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(ended.final_output, Some(serde_json::json!("Second?")));
}

/// An agent at work keeps a run awake beside its question. The run sleeps once
/// the agent is done, though the script then waits for nothing new.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_sleeps_on_an_open_question_once_its_other_work_is_done() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, provider) = scripted_state(&storage, vec![scripted_text_output("done")]);
    let Json(run) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const question = hold({ content: "Ship?", verdicts: ["ship", "hold"] });
                const answer = await agent("work");
                return [answer, (await question).content];
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_run_state(&storage, run.id, "parked").await;
    let holds = storage
        .list_workflow_run_holds(run.id)
        .await
        .expect("questions");
    answer_open_hold(&state, holds[0].id).await;
    let ended = wait_for_run_state(&storage, run.id, "completed").await;
    assert_eq!(
        ended.final_output,
        Some(serde_json::json!(["done", "Ship?"]))
    );
    assert_eq!(provider.requests.lock().expect("requests").len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn parking_keeps_the_return_beside_an_unawaited_question() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let (state, _) = scripted_state(&storage, vec![]);
    let Json(run) = start_inline_run(
        State(state),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                hold({ content: "Ship?", verdicts: ["ship", "hold"] });
                for (let i = 0; i < 50000; ++i) await Promise.resolve();
                return "already decided";
            "#
            .into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    let ended = crate::workflow::test_support::wait_for_run_state_in(
        &storage,
        run.id,
        &["completed", "parked"],
    )
    .await;
    assert_eq!(
        ended.final_output,
        Some(serde_json::json!("already decided"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn parking_lets_a_recorded_worker_win_without_an_event() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let (state, provider) = scripted_state(&storage, vec![]);
    let (run_id, _) = interrupted_run(
        &storage,
        r#"
        const worker = agent("ready");
        const event = awaitEvent({ kinds: ["operator.decision"] });
        for (let i = 0; i < 50000; ++i) await Promise.resolve();
        return await Promise.race([worker, event]);
        "#,
        WorkflowBudget::default(),
        vec![
            Recorded::agent("ready", Some(Ok(()))),
            Recorded {
                kind: "await_event",
                request: serde_json::json!({"action":"await", "kinds":["operator.decision"]}),
                outcome: None,
            },
        ],
        &[0],
    )
    .await;
    resume_run(State(state), Path(run_id))
        .await
        .expect("resume");
    let ended = crate::workflow::test_support::wait_for_run_state_in(
        &storage,
        run_id,
        &["completed", "parked"],
    )
    .await;
    assert_eq!(ended.final_output, Some(serde_json::json!("ready")));
    assert!(provider.requests.lock().expect("requests").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn board_archive_distinguishes_a_closed_worker_from_one_held_until_run_end() {
    use swage_protocol::client::workflow::board::BoardDeliveryState;

    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    let Json(run) = start_inline_run(
        State(state.clone()), Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: r#"
                const writer = await session();
                const editor = await session();
                await openBoard({workers:[
                    {worker_id:writer.workerId, address:"writer", responsibility:"Write"},
                    {worker_id:editor.workerId, address:"editor", responsibility:"Check"}
                ]});
                await openDiscussion({title:"Cover", body:"Use linen", followers:["writer","editor"]});
                await close(writer);
                await awaitEvent({kinds:["operator.continue"]});
            "#.into(), args:Value::Null, budget:None,
        })
    ).await.unwrap();
    wait_for_run_state(&storage, run.id, "parked").await;
    let board = storage.board_snapshot(run.id).await.unwrap();
    let writer = board
        .directory
        .members
        .iter()
        .find(|m| m.address == "writer")
        .unwrap()
        .id;
    let BoardDeliveryState::Missed { reason } = &board
        .deliveries
        .iter()
        .find(|d| d.member_id == writer)
        .unwrap()
        .delivery
    else {
        panic!("the writer cannot get another turn")
    };
    crate::workflow::run_event::post_run_event(
        State(state),
        crate::config_change::RouteCaller::default(),
        Path(run.id),
        Json(PostWorkflowRunEventRequest {
            kind: "operator.continue".into(),
            payload: Value::Null,
        }),
    )
    .await
    .unwrap();
    wait_for_run_state(&storage, run.id, "completed").await;
    let archived = storage.board_snapshot(run.id).await.unwrap();
    assert!(archived.ended);
    assert_eq!(archived.deliveries.len(), 2);
    for item in archived.deliveries {
        let BoardDeliveryState::Missed { reason: why } = item.delivery else {
            panic!("neither worker received a turn")
        };
        assert_eq!(why == *reason, item.member_id == writer, "{why}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_while_a_board_opening_is_queued_leaves_the_inbox_empty() {
    let (state, store) = workflow_test_state();
    let topic = store.general_scope().await.unwrap().id;
    let run = store
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic))
        .await
        .unwrap();
    let (tx, commands) = queued_event_loop(state, run.id, topic, vec![]);
    let host = ChannelWorkflowHost {
        tx,
        admission: Default::default(),
        live_budget: Default::default(),
    };
    let stop = CancellationToken::new();
    let task = {
        let open = host.open_board(
            serde_json::from_value(serde_json::json!({"workers":[]})).unwrap(),
            CancellationToken::new(),
        );
        let post = host.open_discussion(
            swage_workflow::DiscussionOpen {
                title: "Copy".into(),
                body: "Send to press".into(),
                followers: vec!["operator".into()],
            },
            stop.clone(),
        );
        tokio::pin!(open, post);
        assert!(futures::poll!(open.as_mut()).is_pending());
        assert!(futures::poll!(post.as_mut()).is_pending());
        stop.cancel();
        let task = tokio::spawn(commands);
        open.await.unwrap();
        let result = post.await;
        let board = store.board_snapshot(run.id).await.unwrap();
        assert!(
            board.posts.is_empty() && board.deliveries.is_empty(),
            "{board:?}"
        );
        assert!(result.is_err());
        task
    };
    drop(host);
    task.await.unwrap();
}

// Lose the host immediately after the storage write, before it can take
// the receipt. Recovery may replay the script or owe the run an ending.
async fn interrupted_board_write(stopped: bool) {
    use crate::workflow::board::{BoardAccess, BoardCaller, opening_directory};
    use crate::workflow::host::BoardAction;
    use serde_json::json;
    use swage_protocol::client::workflow::board::{BoardDestination, BoardPostRequest};
    let (state, store) = workflow_test_state();
    let topic = store.general_scope().await.unwrap().id;
    let source = r#"await openBoard({workers:[]});
         return await openDiscussion({title:"Copy",body:"First proof",followers:["operator"]});"#;
    let run = store
        .create_workflow_run(NewWorkflowRun {
            source: Some(source.into()),
            source_hash: source_hash(source),
            budget: json!(WorkflowBudget::default()),
            ..swage_storage::fixtures::new_workflow_run(topic)
        })
        .await
        .unwrap()
        .id;
    let begin = async |seq, action: BoardAction| {
        let request = json!(action);
        store
            .create_workflow_journal_intent(NewWorkflowJournalIntent {
                run_id: run,
                seq,
                kind: "board".into(),
                args_hash: journal_args_hash(&request),
                request: crate::workflow::journal::board_request(&request),
                effect_kind: None,
                idempotency_key: None,
                target_kind: None,
            })
            .await
            .unwrap()
            .id
    };
    let setup: swage_protocol::client::workflow::board::BoardSetup =
        serde_json::from_value(json!({"workers":[]})).unwrap();
    let opening = begin(
        0,
        BoardAction::Open {
            setup: setup.clone(),
        },
    )
    .await;
    let directory = opening_directory(run, setup, |_| false).unwrap();
    assert!(
        store
            .open_workflow_board(opening, directory)
            .await
            .unwrap()
            .is_some()
    );
    let discussion = swage_workflow::DiscussionOpen {
        title: "Copy".into(),
        body: "First proof".into(),
        followers: vec!["operator".into()],
    };
    let entry_id = begin(1, BoardAction::OpenDiscussion(discussion.clone())).await;
    let script = BoardAccess::resolve(
        store.as_ref(),
        run,
        BoardCaller::Script {
            run_id: run,
            entry_id,
        },
    )
    .await
    .unwrap();
    let receipt = script
        .send(
            &state,
            BoardPostRequest {
                request_id: entry_id,
                destination: BoardDestination::Open {
                    title: discussion.title,
                },
                body: discussion.body,
                addressed: vec![],
                reply_to: None,
                answers: None,
            },
            discussion.followers,
        )
        .await
        .unwrap();
    let post = receipt.post.id;
    let operator = BoardAccess::resolve(store.as_ref(), run, BoardCaller::Operator)
        .await
        .unwrap();
    operator.follow(&state, post, false).await.unwrap();
    if stopped {
        crate::workflow::cancellation::record_cancellation_request(
            store.as_ref(),
            run,
            None,
            &swage_protocol::client::workflow::WorkflowRunCancellation {
                source: "API request".into(),
                session_id: None,
                actor: None,
                requested_at: chrono::Utc::now(),
            },
        )
        .await
        .unwrap();
    }
    store
        .record_gateway_interruption(chrono::Utc::now())
        .await
        .unwrap();
    crate::workflow::resumption::resume_owed_workflow_runs(&state).await;
    let finished =
        wait_for_run_state(&store, run, if stopped { "cancelled" } else { "completed" }).await;
    let board = store.board_snapshot(run).await.unwrap();
    assert_eq!(board.posts.len(), 1);
    assert_eq!(board.posts[0].id, post);
    assert_eq!(board.deliveries.len(), 1);
    assert!(
        !board
            .followers
            .iter()
            .any(|f| f.member_id == operator.member_id())
    );
    let link = json!({"run_id":run,"discussion_id":post,"post_id":post});
    let journal = store.list_workflow_journal(run).await.unwrap();
    for (id, result) in [(entry_id, link.clone()), (opening, json!({"run_id":run}))] {
        let entry = journal.iter().find(|e| e.id == id).unwrap();
        assert_eq!(entry.status, "completed", "{entry:?}");
        assert_eq!(entry.result.as_ref(), Some(&result));
    }
    if !stopped {
        assert_eq!(finished.final_output, Some(link));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_board_write_keeps_its_result_when_the_run_owes_an_ending() {
    Box::pin(interrupted_board_write(true)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupted_board_write_replays_the_original_post_without_enrolling_again() {
    Box::pin(interrupted_board_write(false)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_before_a_board_opening_leaves_its_position_free_on_restart() {
    check_shutdown_queue(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_before_a_checkout_leaves_no_gap_before_a_sibling_directory() {
    check_shutdown_queue(true).await;
}

async fn check_shutdown_queue(checkout: bool) {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap().id;
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic))
        .await
        .unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let repo = fixture.path().join("repo");
    seed_git_repo(&repo);
    grant_workspace(&storage, topic, &repo).await;
    let cwd = repo.to_string_lossy().to_string();
    let first = async |host: &ChannelWorkflowHost, halt| {
        if checkout {
            let request = serde_json::from_value(serde_json::json!({
                "prompt":"work", "max_attempts":1, "cwd":cwd, "isolation":"worktree"
            }))
            .unwrap();
            host.dispatch_agent_call(request, halt)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        } else {
            host.open_board(
                serde_json::from_value(serde_json::json!({"workers":[]})).unwrap(),
                halt,
            )
            .await
            .map(|_| ())
        }
    };
    let second = async |host: &ChannelWorkflowHost, halt| {
        if checkout {
            let request = serde_json::from_value(serde_json::json!({
                "prompt":"work", "max_attempts":1, "cwd":cwd
            }))
            .unwrap();
            host.dispatch_agent_call(request, halt)
                .await
                .map(|_| ())
                .map_err(|error| error.to_string())
        } else {
            host.post_run_event(
                RunEventPost {
                    kind: "script.ready".into(),
                    payload: Value::Null,
                },
                halt,
            )
            .await
            .map(|_| ())
        }
    };
    let (tx, commands) = queued_event_loop(state.clone(), run.id, topic, vec![]);
    let host = ChannelWorkflowHost {
        tx,
        admission: Default::default(),
        live_budget: Default::default(),
    };
    let halt = state.workflow_shutdown.child_token();
    {
        let opening = first(&host, halt.clone());
        let sibling = second(&host, halt);
        tokio::pin!(opening, sibling);
        assert!(futures::poll!(opening.as_mut()).is_pending());
        assert!(futures::poll!(sibling.as_mut()).is_pending());
        state.workflow_shutdown.cancel();
    }
    drop(host);
    commands.await;
    let journal = storage.list_workflow_journal(run.id).await.unwrap();
    let (restarted, _) = scripted_state(
        &storage,
        vec![
            scripted_text_output("first"),
            scripted_text_output("second"),
        ],
    );
    let restarted = restarted.with_worktree_root(fixture.path().join("workers"));
    let (tx, task) = spawn_event_loop(restarted.clone(), run.id, topic, journal.clone());
    let host = ChannelWorkflowHost {
        tx,
        admission: Default::default(),
        live_budget: Default::default(),
    };
    first(&host, CancellationToken::new()).await.unwrap();
    second(&host, CancellationToken::new()).await.unwrap();
    drop(host);
    task.await.unwrap();
    assert!(
        journal.is_empty(),
        "a command ran past shutdown: {journal:?}"
    );
    assert_eq!(
        storage.list_workflow_journal(run.id).await.unwrap().len(),
        if checkout { 4 } else { 2 }
    );
    restarted.worktree_host.cleanup_owner(run.id).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_before_a_queued_post_prevents_publication() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap().id;
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic))
        .await
        .unwrap();
    let (tx, commands) = queued_event_loop(state, run.id, topic, vec![]);
    let host = ChannelWorkflowHost {
        tx,
        admission: Default::default(),
        live_budget: Default::default(),
    };
    let stop = CancellationToken::new();
    let task = {
        let post = host.post_run_event(
            RunEventPost {
                kind: "script.ready".into(),
                payload: Value::Null,
            },
            stop.clone(),
        );
        tokio::pin!(post);
        assert!(futures::poll!(post.as_mut()).is_pending());
        stop.cancel();
        let task = tokio::spawn(commands);
        let result = post.await;
        assert!(
            storage
                .list_workflow_run_events(run.id)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(result.is_err());
        task
    };
    drop(host);
    task.await.unwrap();
}

/// A shutdown while catching up must not put "late" before "middle".
/// The script asks for "middle" only after hearing "early".
#[tokio::test(flavor = "multi_thread")]
async fn repeated_shutdown_during_replay_keeps_the_way_the_script_took() {
    use crate::workflow::staged_pauses::{PAUSE_AFTER_ENGINE_RESULT, PAUSE_REPLAY_WAIT};
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let (id, _) = interrupted_run(
        &storage,
        r#"
        const answers = [];
        const later = agent("late").then(value => answers.push(value));
        answers.push(await agent("early"));
        answers.push(await agent("middle"));
        await later;
        return answers;
    "#,
        WorkflowBudget::default(),
        ["late", "early", "middle"]
            .map(|name| Recorded::agent(name, Some(Ok(()))))
            .into(),
        &[1, 2, 0],
    )
    .await;
    for _ in 0..2 {
        let (state, _) = scripted_state(&storage, vec![]);
        let waiting = workflow_pause_test_hook::install(PAUSE_REPLAY_WAIT, id);
        let ended = workflow_pause_test_hook::install(PAUSE_AFTER_ENGINE_RESULT, id);
        resume_run(State(state.clone()), Path(id)).await.unwrap();
        tokio::time::timeout(crate::test_support::HANG_BOUND, waiting.entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        state.workflow_shutdown.cancel();
        tokio::time::timeout(crate::test_support::HANG_BOUND, ended.entered.acquire())
            .await
            .unwrap()
            .unwrap()
            .forget();
        waiting.release.add_permits(1);
        ended.release.add_permits(1);
        crate::workflow::test_support::wait_for_active_workflow_run_release(&state, id).await;
        let mut journal = storage.list_workflow_journal(id).await.unwrap();
        journal.sort_by_key(|row| row.completed_order);
        assert_eq!(
            journal.iter().map(|row| row.seq).collect::<Vec<_>>(),
            [1, 2, 0]
        );
        storage
            .record_gateway_interruption(chrono::Utc::now())
            .await
            .unwrap();
    }
    let (state, _) = scripted_state(&storage, vec![]);
    resume_run(State(state), Path(id)).await.unwrap();
    let run = wait_for_run_state(&storage, id, "completed").await;
    assert_eq!(
        run.final_output,
        Some(serde_json::json!(["early", "middle", "late"]))
    );
}

/// The script no longer asks for the worker it heard first. Polling a
/// decision cannot stall the others or change which one wins the race.
#[tokio::test(flavor = "multi_thread")]
async fn polling_an_open_decision_lets_replay_progress_when_the_script_takes_another_way() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let (state, _) = scripted_state(&storage, vec![]);
    let (id, _) = interrupted_run(
        &storage,
        r#"
        const decision = hold({ content: "Ready?", verdicts: ["ship", "hold"] });
        const later = agent("later");
        const ready = agent("ready");
        const winner = await Promise.race([later, ready, decision]);
        await Promise.all([later, ready]);
        return winner;
    "#,
        WorkflowBudget::default(),
        vec![
            Recorded::hold(&decision_hold("Ready?")),
            Recorded::agent("later", Some(Ok(()))),
            Recorded::agent("ready", Some(Ok(()))),
            Recorded::agent("skipped", Some(Ok(()))),
        ],
        &[3, 2, 1],
    )
    .await;
    resume_run(State(state.clone()), Path(id)).await.unwrap();
    wait_for_open_hold(&storage, id).await;
    wait_for_terminal(&state, id).await;
    let run = storage.get_workflow_run(id).await.unwrap().unwrap();
    assert_eq!(run.final_output, Some(serde_json::json!("ready")));
    let mut journal = storage.list_workflow_journal(id).await.unwrap();
    journal.retain(|row| row.kind == "agent_call");
    journal.sort_by_key(|row| row.completed_order);
    assert_eq!(
        journal.iter().map(|row| row.seq).collect::<Vec<_>>(),
        [3, 2, 1]
    );
}

/// A script can queue more calls on hearing an answer and go idle before
/// the loop has finished opening the first of them. An omitted call must
/// not let another answer jump the queue, even on a second restart.
#[tokio::test(flavor = "multi_thread")]
async fn replay_waits_for_a_follow_up_queued_behind_an_open_decision() {
    use crate::workflow::staged_pauses::{
        PAUSE_AFTER_ANSWER, PAUSE_AFTER_ENGINE_RESULT, PAUSE_BEFORE_OPEN_HOLD,
    };
    use crate::workflow::test_support::{wait_for_active_workflow_run_release, workflow_journey};

    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let (id, entries) = interrupted_run(
            &storage,
            r#"
            const heard = [];
            const ask = name => agent(name).then(answer => {
                heard.push(answer);
                return answer;
            });
            hold({content: "Ready?", verdicts: ["ship", "hold"]});
            const last = ask("last");
            await ask("first");
            hold({content: "Checked?", verdicts: ["ship", "hold"]});
            const follow = ask("follow");
            const winner = await Promise.race([last, follow]);
            await Promise.all([last, follow]);
            return {winner, heard};
            "#,
            WorkflowBudget::default(),
            vec![
                Recorded::hold(&decision_hold("Ready?")),
                Recorded::agent("last", Some(Ok(()))),
                Recorded::agent("first", Some(Ok(()))),
                Recorded::hold(&decision_hold("Checked?")),
                Recorded::agent("follow", Some(Ok(()))),
                Recorded::agent("omitted", Some(Ok(()))),
            ],
            &[5, 2, 4, 1],
        )
        .await;
        for restart in [true, false] {
            let (state, _) = scripted_state(&storage, vec![]);
            let opening = workflow_pause_test_hook::install(PAUSE_BEFORE_OPEN_HOLD, entries[3]);
            let heard = workflow_pause_test_hook::install(PAUSE_AFTER_ANSWER, id);
            resume_run(State(state.clone()), Path(id)).await.unwrap();
            opening.entered.acquire().await.unwrap().forget();
            // The script has heard 2, queued 3 and 4 and gone idle. The
            // loop still has 3 in hand when 1 can try for its turn again.
            heard.entered.acquire().await.unwrap().forget();
            heard.release.add_permits(1);
            if restart {
                let ended = workflow_pause_test_hook::install(PAUSE_AFTER_ENGINE_RESULT, id);
                state.workflow_shutdown.cancel();
                ended.entered.acquire().await.unwrap().forget();
                opening.release.add_permits(1);
                ended.release.add_permits(1);
                wait_for_active_workflow_run_release(&state, id).await;
                storage.record_gateway_interruption(chrono::Utc::now()).await.unwrap();
            } else {
                opening.release.add_permits(1);
                wait_for_terminal(&state, id).await;
                let run = storage.get_workflow_run(id).await.unwrap().unwrap();
                assert_eq!(
                    run.final_output,
                    Some(serde_json::json!({"winner": "follow", "heard": ["first", "follow", "last"]}))
                );
            }
            let mut journal = storage.list_workflow_journal(id).await.unwrap();
            journal.retain(|row| row.kind == "agent_call");
            journal.sort_by_key(|row| row.completed_order);
            assert_eq!(
                journal.iter().map(|row| row.seq).collect::<Vec<_>>(),
                [5, 2, 4, 1]
            );
        }
    }).await;
}

/// A timer's win and its place before the answers it beat are one record. A
/// gateway that stops as they are written leaves neither, and not a win that
/// the next start would hear after those answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_timers_win_is_not_kept_without_its_place() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .unwrap();
    let (tx, host) = spawn_event_loop(state, run.id, topic.id, vec![]);
    let (reply, fired) = oneshot::channel();
    tx.send(HostCommand::Timer {
        ms: 1,
        timer_id: 7,
        cancellation: CancellationToken::new(),
        reply,
    })
    .unwrap();
    fired.await.unwrap().unwrap();
    let (reply, budget) = oneshot::channel();
    tx.send(HostCommand::BudgetSnapshot { reply }).unwrap();
    let status_of = async |kind: &str| {
        let journal = storage.list_workflow_journal(run.id).await.unwrap();
        let entry = journal.into_iter().find(|entry| entry.kind == kind);
        entry.map(|entry| entry.status)
    };
    crate::test_support::observe_until(async || {
        (status_of("budget").await.as_deref() == Some("completed")).then_some(())
    })
    .await
    .expect("the answer the timer beat is written");
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TEMP TRIGGER stopped BEFORE UPDATE OF completed_order ON workflow_journal
                 WHEN OLD.kind='budget' BEGIN SELECT RAISE(FAIL, 'stopped here'); END;",
            )
        })
        .await
        .unwrap();
    let (reply, confirmation) = oneshot::channel();
    tx.send(HostCommand::ConfirmTimer { timer_id: 7, reply })
        .unwrap();
    assert!(confirmation.await.unwrap().is_err());
    assert_eq!(status_of("timer").await.as_deref(), Some("started"));
    budget.await.unwrap().unwrap();
    drop(tx);
    host.await.unwrap();
}

/// A firing keeps its turn through confirmation. The other answer may
/// finish in the meantime, but must still come second on restart.
#[tokio::test(flavor = "multi_thread")]
async fn a_timer_keeps_its_place_through_confirmation_beside_another_answer() {
    let (state, storage) = workflow_test_state();
    let topic = storage.general_scope().await.unwrap();
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .unwrap();
    let (tx, host) = spawn_event_loop(state, run.id, topic.id, vec![]);
    let (reply, fired) = oneshot::channel();
    tx.send(HostCommand::Timer {
        ms: 1,
        timer_id: 7,
        cancellation: CancellationToken::new(),
        reply,
    })
    .unwrap();
    fired.await.unwrap().unwrap();
    let (reply, mut budget) = oneshot::channel();
    tx.send(HostCommand::BudgetSnapshot { reply }).unwrap();
    crate::test_support::observe_until(async || {
        storage
            .list_workflow_journal(run.id)
            .await
            .unwrap()
            .iter()
            .any(|e| e.kind == "budget" && e.status == "completed")
            .then_some(())
    })
    .await
    .expect("the other result was written first");
    assert!(matches!(
        budget.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    let (reply, confirmation) = oneshot::channel();
    tx.send(HostCommand::ConfirmTimer { timer_id: 7, reply })
        .unwrap();
    confirmation.await.unwrap().unwrap();
    budget.await.unwrap().unwrap();
    drop(tx);
    host.await.unwrap();
    let mut journal = storage.list_workflow_journal(run.id).await.unwrap();
    journal.sort_by_key(|e| e.completed_order);
    assert_eq!(
        journal.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(),
        ["timer", "budget"]
    );
}

/// The script hears its own gate while the loop is blocked on a specialist's
/// webhook. Nothing else is released except by the end of the script.
#[tokio::test(flavor = "multi_thread")]
async fn returning_stops_a_specialists_gate_delivery_and_workers_before_the_queue_drains() {
    crate::workflow::test_support::workflow_journey(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (sent, mut received) = mpsc::unbounded_channel();
        let receiver = axum::Router::new().route(
            "/post",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                sent.send(body).unwrap();
                std::future::pending::<()>()
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, receiver).await.unwrap() });
        let provider = Arc::new(BlockingGateProvider::default());
        let (storage, state, other) = event_gate_fixture(provider.clone()).await;
        crate::test_support::register_test_agent(storage.as_ref(), "worker").await;
        let (script, _) = storage
            .create_workflow_script(NewWorkflowScript {
                topic_id: other.topic_id,
                name: "print day".into(),
                description: String::new(),
                source: r#"
                const writer = await session({agent:"worker", label:"writer"});
                let first = true;
                await openBoard({workers: [], specialists: [{
                    address: "research", responsibility: "Research",
                    run: async () => {
                        if (first) {
                            first = false;
                            return {summary: await agent("first", {agent:"worker"})};
                        }
                        await Promise.all([
                            agent("queued", {agent:"worker"}),
                            gate({criteria:"Check publication"}),
                            deliver({content:"first"}),
                            deliver({content:"queued"}),
                            awaitEvent({kinds:["issue.print"]}),
                            deliverEvents(999),
                            postEvent("issue.late", {}),
                            staleness(writer),
                            close(writer),
                            session({agent:"worker", label:"late"}),
                            budgetSnapshot(),
                            workerPlacements()
                        ]);
                        return {summary:"sent"};
                    }
                }]});
                await postEvent("issue.print", {});
                await postEvent("issue.second", {});
                await gate({criteria:"Finish this issue"});
                return "finished";
            "#
                .into(),
                delivery_grant: Some(
                    serde_json::json!([{"kind":"webhook","url":format!("http://{address}/post")}]),
                ),
                captured_sources_grant: false,
                authoring_session_id: None,
                limits_handed_on: None,
                held_by: None,
            })
            .await
            .unwrap();
        let Json(run) = start_saved_run(
            State(state.clone()),
            Path(script.id),
            Json(StartWorkflowRunRequest {
                args: Value::Null,
                budget: Some(WorkflowBudget {
                    max_concurrent_agent_calls: Some(1),
                    ..Default::default()
                }),
            }),
        )
        .await
        .unwrap();
        provider.entered.notified().await;
        crate::workflow::test_support::ask_specialist(&state, run.id).await;
        crate::test_support::observe_until(async || {
            (provider.workers.load(Ordering::SeqCst) == 1).then_some(())
        })
        .await
        .expect("one worker started");
        crate::workflow::test_support::ask_specialist(&state, run.id).await;
        provider.entered.notified().await;
        assert_eq!(received.recv().await.unwrap()["content"], "first");
        // The second specialist's agent has no place, but its gate is
        // already asking a model. Both requests are under way.
        use swage_protocol::client::workflow::board::BoardDeliveryState;
        let board = storage.board_snapshot(run.id).await.unwrap();
        assert_eq!(
            board
                .deliveries
                .iter()
                .filter(|d| matches!(d.delivery, BoardDeliveryState::Working { .. }))
                .count(),
            2
        );
        // The ordinary gate arrived first. The second gate, the agent
        // and the webhook have no way to finish of their own accord.
        provider.release.notify_one();
        let ended = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            wait_for_run_state(&storage, run.id, "completed"),
        )
        .await
        .expect("ended before the webhook's 15-second timeout");
        assert_eq!(ended.final_output, Some(serde_json::json!("finished")));
        assert_eq!(provider.workers.load(Ordering::SeqCst), 1);
        assert!(received.try_recv().is_err());
        let events = storage.list_workflow_run_events(run.id).await.unwrap();
        let issues = events
            .iter()
            .filter(|e| e.kind.starts_with("issue."))
            .collect::<Vec<_>>();
        assert_eq!(issues.len(), 2);
        assert!(issues.iter().all(|e| e.delivered_at.is_none()));
        let journal = storage.list_workflow_journal(run.id).await.unwrap();
        let workers = journal
            .iter()
            .filter(|e| e.kind == "worker")
            .collect::<Vec<_>>();
        assert_eq!(workers.len(), 2);
        assert_eq!(workers[0].request["action"], "open");
        assert_eq!(workers[1].request["closed_by"], "run_end");
        assert!(
            !journal
                .iter()
                .any(|e| matches!(e.kind.as_str(), "budget" | "worker_placement"))
        );
        server.abort();
    })
    .await;
}
