use std::collections::HashMap;
use std::sync::Arc;

use axum::extract::State;
use futures::StreamExt;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, WorkflowAgentCallDispatch, WorkflowBudget, WorkflowCallUsage,
    WorkflowRunDetailResponse, WorkflowRunEnding, WorkflowRunStatusRequest,
    WorkflowUsageUnavailableReason,
};
use swage_storage::{ProviderRoundStore, SessionStore, SqliteStorage, TopicStore, WorkflowStore};
use swage_workflow::{AgentCallResult, journal_args_hash};
use tokio::sync::{Notify, oneshot};

use super::*;
use crate::error::{Json, Path};
use crate::workflow::agent_call::attempt_cause_for;
use crate::workflow::ending::{terminal_account_from_journal, worker_account};
use crate::workflow::run_projection::get_run;
use crate::workflow::staged_pauses::workflow_test_hook;
use crate::workflow::start::{source_hash, start_inline_run};
use crate::workflow::test_support::{
    GatedRoundProvider, ScriptedRecordingProvider, WorkflowTestApi, dispatch_attempt,
    journalled_agent_call, only_agent_call, scripted_text_output, send_worker_call,
    spawn_worker_call_host, stored_worker_liveness, wait_for_open_worker_round, wait_for_run_state,
    wait_for_terminal, worker_call_record_fixture, worker_call_request, worker_turn,
    workflow_journey, workflow_test_config,
};

struct ParkedFirstDeltaProvider {
    parked: std::sync::Mutex<Option<oneshot::Sender<chrono::DateTime<chrono::Utc>>>>,
    release: std::sync::Mutex<Option<oneshot::Receiver<()>>>,
}

impl ParkedFirstDeltaProvider {
    fn new() -> (
        Self,
        oneshot::Receiver<chrono::DateTime<chrono::Utc>>,
        oneshot::Sender<()>,
    ) {
        let (parked_tx, parked_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        (
            Self {
                parked: std::sync::Mutex::new(Some(parked_tx)),
                release: std::sync::Mutex::new(Some(release_rx)),
            },
            parked_rx,
            release_tx,
        )
    }
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for ParkedFirstDeltaProvider {
    fn model_id(&self) -> &str {
        "parked-first-delta"
    }

    async fn complete(
        &self,
        _: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    async fn complete_with_tools(
        &self,
        _: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unimplemented!("workflow calls use streaming")
    }

    fn stream(
        &self,
        request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        let prompt = request
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        if !prompt.contains("parked worker") {
            return Box::pin(futures::stream::iter(scripted_text_output("evidence")));
        }
        let parked = self.parked.lock().expect("parked sender").take();
        let release = self
            .release
            .lock()
            .expect("release receiver")
            .take()
            .expect("one parked call");
        Box::pin(
            futures::stream::once(async move {
                parked
                    .expect("first parked call")
                    .send(chrono::Utc::now())
                    .expect("park signal");
                release.await.expect("release parked worker");
                swage_core::StreamChunk::Delta {
                    content: "evidence".into(),
                }
            })
            .chain(futures::stream::iter(vec![
                swage_core::StreamChunk::Usage(swage_core::TokenUsage::new(1, 1)),
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                },
            ])),
        )
    }
}

async fn open_round(storage: &SqliteStorage, turn_id: Uuid, round: i64) {
    storage
        .open_provider_round(
            turn_id,
            round,
            chrono::Utc::now(),
            serde_json::to_value(
                swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Outstanding,
            )
            .expect("outcome"),
        )
        .await
        .expect("open the round");
}

async fn settle_round(
    storage: &SqliteStorage,
    turn_id: Uuid,
    round: i64,
    outcome: swage_protocol::client::workflow::WorkflowProviderRoundOutcome,
) {
    storage
        .settle_provider_round(
            turn_id,
            round,
            chrono::Utc::now(),
            serde_json::to_value(outcome).expect("outcome"),
        )
        .await
        .expect("settle the round");
}

struct EvidenceRoundProvider {
    round_opened: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for EvidenceRoundProvider {
    fn model_id(&self) -> &str {
        "gated-round-model"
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
        let release = Arc::clone(&self.release);
        self.round_opened.notify_one();
        Box::pin(
            futures::stream::iter(vec![swage_core::StreamChunk::Delta {
                content: "observed output".into(),
            }])
            .chain(futures::stream::once(async move {
                release.notified().await;
                swage_core::StreamChunk::Done {
                    finish_reason: None,
                }
            })),
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_and_failed_journal_broadcasts_match_persisted_entries() {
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
    let mut events = state.broadcast.subscribe();
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "console.log('visible'); return null".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    // The run's stored ending comes first, then what it announces of its
    // closing entries, and its own ending last.
    let observed = tokio::time::timeout(crate::test_support::HANG_BOUND, async {
        let mut observed = Vec::new();
        loop {
            match events.recv().await.expect("workflow broadcast") {
                ServerEvent::WorkflowEntryStarted { event }
                | ServerEvent::WorkflowEntryCompleted { event } => observed.push(event.entry),
                ServerEvent::WorkflowRunCompleted { event } if event.run.id == started.id => {
                    return observed;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("the run's ending is announced");
    let log_events = observed
        .into_iter()
        .filter(|entry| entry.kind == WorkflowJournalEntryKind::Log)
        .collect::<Vec<_>>();
    assert_eq!(log_events.len(), 2);
    assert_eq!(log_events[0].id, log_events[1].id);
    let Json(detail) = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("detail");
    let log = detail
        .journal
        .iter()
        .find(|entry| entry.kind == WorkflowJournalEntryKind::Log)
        .expect("logged journal entry");
    assert_eq!(log_events[1].status, log.status);
    assert_eq!(log_events[1].completed_order, log.completed_order);

    let failed = state
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: started.id,
            seq: 2,
            kind: "effect".into(),
            args_hash: journal_args_hash(&Value::Null),
            request: Value::Null,
            effect_kind: Some("test".into()),
            idempotency_key: Some(Uuid::new_v4()),
            target_kind: Some("recording".into()),
        })
        .await
        .expect("failed intent");
    state
        .fail_workflow_journal_entry(failed.id, "DeliveryError: refused")
        .await
        .expect("fail entry");
    let started_event = loop {
        if let ServerEvent::WorkflowEntryStarted { event } =
            events.recv().await.expect("started broadcast")
        {
            break event;
        }
    };
    let failed_event = loop {
        if let ServerEvent::WorkflowEntryCompleted { event } =
            events.recv().await.expect("failed broadcast")
        {
            break event;
        }
    };
    assert_eq!(started_event.entry.id, failed.id);
    assert_eq!(failed_event.entry.id, failed.id);
    assert_eq!(
        failed_event.entry.status,
        swage_protocol::client::workflow::WorkflowJournalEntryStatus::Failed
    );
    let persisted = state
        .storage
        .list_workflow_journal(started.id)
        .await
        .expect("journal")
        .into_iter()
        .find(|entry| entry.id == failed.id)
        .expect("failed entry");
    assert_eq!(persisted.status, "failed");
    assert_eq!(
        persisted.error_message.as_deref(),
        Some("DeliveryError: refused")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_run_shows_worker_liveness_before_first_evidence_and_after_settlement() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let (provider, parked, release) = ParkedFirstDeltaProvider::new();
        let root = tempfile::tempdir().expect("isolated workflow root");
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(provider) as Arc<dyn swage_provider::LlmProvider>,
            workflow_test_config(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let api = WorkflowTestApi::start(state.clone()).await;
        let dispatch_window_opened_at = chrono::Utc::now();
        let started = api.start_inline(topic.id, StartInlineWorkflowRunRequest {
            source:
                "return await Promise.all([agent('parked worker'), agent('streaming worker')]);"
                    .into(),
            args: Value::Null,
            budget: Some(WorkflowBudget {
                max_agent_calls: None,
                max_total_tokens: None,
                reserved_closing_tokens: None,
                max_concurrent_agent_calls: Some(2),
                per_route: Default::default(),
            }),
        }).await;
        let provider_dispatch_at = parked.await.expect("provider park signal");

        let client = reqwest::Client::new();
        let run_url = api.run_url(started.id);
        let live = async {
            loop {
                let detail = client
                    .get(&run_url)
                    .send()
                    .await
                    .expect("request live detail")
                    .error_for_status()
                    .expect("live detail succeeds")
                    .json::<swage_protocol::client::workflow::WorkflowRunDetailResponse>()
                    .await
                    .expect("live detail deserialises");
                let parked = detail
                    .journal
                    .iter()
                    .find(|entry| entry.request["prompt"] == "parked worker")
                    .and_then(|entry| entry.agent_call.as_ref())
                    .and_then(|call| call.liveness.as_ref());
                let streaming = detail
                    .journal
                    .iter()
                    .find(|entry| entry.request["prompt"] == "streaming worker")
                    .and_then(|entry| entry.agent_call.as_ref())
                    .and_then(|call| call.liveness.as_ref());
                if parked.is_some_and(|stamp| stamp.first_evidence_at.is_none())
                    && streaming.is_some_and(|stamp| stamp.first_evidence_at.is_some())
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        };
        live.await;

        release.send(()).expect("release parked worker");
        wait_for_run_state(&storage, started.id, "completed").await;
        let settled = client
            .get(&run_url)
            .send()
            .await
            .expect("request settled detail")
            .error_for_status()
            .expect("settled detail succeeds")
            .json::<swage_protocol::client::workflow::WorkflowRunDetailResponse>()
            .await
            .expect("settled detail deserialises");
        let liveness = settled
            .journal
            .iter()
            .filter_map(|entry| {
                entry
                    .agent_call
                    .as_ref()
                    .and_then(|call| call.liveness.as_ref())
            })
            .collect::<Vec<_>>();
        assert_eq!(liveness.len(), 2, "both calls persist liveness");
        assert!(
            liveness
                .iter()
                .all(|stamp| stamp.first_evidence_at.is_some())
        );
        let parked_liveness = settled
            .journal
            .iter()
            .find(|entry| entry.request["prompt"] == "parked worker")
            .and_then(|entry| entry.agent_call.as_ref())
            .and_then(|call| call.liveness.as_ref())
            .expect("parked worker liveness");
        assert!(
            dispatch_window_opened_at <= parked_liveness.started_at
                && parked_liveness.started_at <= provider_dispatch_at,
            "started_at is captured between requesting and entering provider dispatch"
        );
        assert!(
            provider_dispatch_at <= parked_liveness.first_evidence_at.expect("first evidence"),
            "dispatch precedes the first provider evidence"
        );
        assert!(
            state
                .active_workflow_workers
                .lock()
                .expect("workflow worker liveness")
                .is_empty(),
            "settled success evicts every live overlay"
        );
        let journal = storage
            .list_workflow_journal(started.id)
            .await
            .expect("settled journal");
        for entry in journal.iter().filter(|entry| entry.kind == "agent_call") {
            assert!(
                stored_worker_liveness(&storage, entry.id)
                    .await
                    .is_some_and(|stamp| stamp.first_evidence_at.is_some()),
                "settled success stores its evidence stamps independently of the live overlay"
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn get_run_keeps_liveness_across_live_to_durable_handoff() {
    workflow_journey(async {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let (provider, parked, release) = ParkedFirstDeltaProvider::new();
        let root = tempfile::tempdir().expect("isolated workflow root");
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(provider) as Arc<dyn swage_provider::LlmProvider>,
            workflow_test_config(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            root.path().to_path_buf(),
        );
        let api = WorkflowTestApi::start(state.clone()).await;
        let started = api
            .start_inline(
                topic.id,
                StartInlineWorkflowRunRequest {
                    source: "return await agent('parked worker');".into(),
                    args: Value::Null,
                    budget: None,
                },
            )
            .await;
        parked.await.expect("provider park signal");

        let pause = workflow_test_hook::install(started.id);
        let url = api.run_url(started.id);
        let detail_task = tokio::spawn(async move {
            reqwest::get(url)
                .await
                .expect("live detail request")
                .error_for_status()
                .expect("live detail succeeds")
                .json::<WorkflowRunDetailResponse>()
                .await
                .expect("live detail deserialises")
        });
        pause
            .entered
            .acquire()
            .await
            .expect("workflow run detail test hook remains open")
            .forget();
        release.send(()).expect("release parked worker");
        wait_for_run_state(&storage, started.id, "completed").await;
        assert!(
            state
                .active_workflow_workers
                .lock()
                .expect("workflow worker liveness")
                .is_empty(),
            "worker settles and evicts its live overlay while run detail is paused"
        );
        pause.release.add_permits(1);

        let detail = detail_task.await.expect("join live run detail request");
        let call = detail
            .journal
            .iter()
            .find_map(|entry| entry.agent_call.as_ref())
            .expect("agent call detail");
        assert!(
            call.liveness
                .as_ref()
                .is_some_and(|stamp| stamp.first_evidence_at.is_some()),
            "run detail uses durable liveness after the live overlay is evicted"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worker_that_failed_before_sending_has_zero_recorded_spend() {
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::new()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let (storage, state, run) = worker_call_record_fixture(provider).await;
    let (run_id, entry_id) = journalled_agent_call(&storage, run.topic_id).await;
    let journal = storage.list_workflow_journal(run_id).await.unwrap();
    let turns_spend =
        worker_call_spend(storage.as_ref(), &journal[0], &AttemptAdmission::default()).await;
    state
        .fail_workflow_worker(
            entry_id,
            "could not set up worker",
            None,
            None,
            &turns_spend,
        )
        .await
        .unwrap();

    let detail = get_run(State(state), Path(run_id)).await.unwrap().0;
    assert_eq!(
        only_agent_call(&detail).usage,
        WorkflowCallUsage::RecordedSpend {
            tokens: 0,
            incomplete: false,
        }
    );
}

/// One journal entry, two turns: the attempt the run's end interrupted
/// and the attempt replay re-dispatched. The record has to carry both
/// attempts' rounds — reading only the settled turn hides everything the
/// interrupted attempt actually asked the provider for.
#[tokio::test(flavor = "multi_thread")]
async fn a_re_dispatched_call_keeps_the_interrupted_attempts_rounds() {
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::new()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let (storage, state, run) = worker_call_record_fixture(provider).await;
    let entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "agent_call".into(),
            args_hash: source_hash("interrupted then resumed"),
            request: serde_json::to_value(worker_call_request("survey the tree")).expect("request"),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("journal intent");
    storage
        .record_workflow_call_dispatch(
            entry.id,
            serde_json::to_value(WorkflowAgentCallDispatch {
                prompt: "survey the tree".into(),
                agent_definition_id: None,
                requested_model: None,
                requested_effort: None,
                placement: None,
                grants: None,
                attempts: Vec::new(),
            })
            .expect("dispatch record"),
        )
        .await
        .expect("dispatch record");

    // The interrupted attempt: one round that came back with a tool call,
    // and a second still out when the gateway went away.
    let interrupted = worker_turn(&storage, run.topic_id, "interrupted attempt").await;
    open_round(&storage, interrupted, 1).await;
    settle_round(
        &storage,
        interrupted,
        1,
        swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Responded { tool_calls: 1 },
    )
    .await;
    open_round(&storage, interrupted, 2).await;
    dispatch_attempt(
        storage.as_ref(),
        entry.id,
        swage_protocol::client::workflow::WorkflowAttemptCause::First,
        interrupted,
    )
    .await;

    // Replay re-dispatches the same entry under a fresh turn.
    let resumed = worker_turn(&storage, run.topic_id, "resumed attempt").await;
    let interruption_not_before = chrono::Utc::now();
    dispatch_attempt(
        storage.as_ref(),
        entry.id,
        swage_protocol::client::workflow::WorkflowAttemptCause::AfterInterruption,
        resumed,
    )
    .await;
    open_round(&storage, resumed, 1).await;
    settle_round(
        &storage,
        resumed,
        1,
        swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Responded { tool_calls: 0 },
    )
    .await;
    storage
        .complete_workflow_journal_entry(
            entry.id,
            serde_json::json!({
                "turn_id": resumed,
                "usage": { "availability": "known", "input_tokens": 5, "output_tokens": 2 },
            }),
        )
        .await
        .expect("settle the resumed call");

    let detail = get_run(State(state), Path(run.id)).await.expect("detail").0;
    let call = only_agent_call(&detail);
    let attempts = &call.dispatch.as_ref().expect("dispatch record").attempts;
    assert_eq!(
        attempts
            .iter()
            .map(|attempt| attempt.turn_id)
            .collect::<Vec<_>>(),
        vec![Some(interrupted), Some(resumed)],
        "both attempts stay on the entry, oldest first"
    );

    let rounds = call.provider_rounds.as_ref().expect("provider rounds");
    assert_eq!(
        rounds
            .iter()
            .map(|round| (round.attempt, round.round))
            .collect::<Vec<_>>(),
        vec![(1, 1), (1, 2), (2, 1)],
        "every attempt's rounds are projected, ordered by attempt then round"
    );
    assert_eq!(
        rounds[0].outcome,
        swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Responded { tool_calls: 1 },
        "the interrupted attempt's settled round keeps what came back"
    );
    assert_eq!(
        rounds[1].outcome,
        swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Interrupted,
        "the round the interruption caught reads interrupted, not still outstanding"
    );
    let interrupted_end = rounds[1]
        .completed_at
        .expect("the interrupted round ends when the re-dispatch made it unanswerable");
    assert!(
        interrupted_end >= interruption_not_before,
        "the interrupted round's end is the moment the interruption landed, \
         not the earlier request start"
    );
    assert_eq!(
        rounds[2].outcome,
        swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Responded { tool_calls: 0 },
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_whose_provider_reports_no_usage_reads_unavailable_not_zero() {
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from([vec![
            swage_core::StreamChunk::Delta {
                content: "worker output".into(),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ]])),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let (_storage, state, run) = worker_call_record_fixture(provider).await;
    let (tx, task) = spawn_worker_call_host(state.clone(), &run);
    send_worker_call(
        &tx,
        worker_call_request("work without reported usage"),
        None,
    )
    .await
    .expect("agent call");
    drop(tx);
    task.await.expect("host loop");

    let detail = get_run(State(state), Path(run.id)).await.expect("detail").0;
    assert_eq!(
        only_agent_call(&detail).usage,
        WorkflowCallUsage::Unavailable {
            reason: WorkflowUsageUnavailableReason::ProviderReportedNoUsage,
        },
        "a call the provider reported no usage for is unavailable, never zero spend"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_usage_record_outside_the_contract_is_rejected_not_passed_through() {
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::new()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let (storage, state, run) = worker_call_record_fixture(provider).await;
    let intent = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "agent_call".into(),
            args_hash: source_hash("out of contract"),
            request: serde_json::json!({}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("journal intent");
    storage
        .complete_workflow_journal_entry(
            intent.id,
            serde_json::json!({ "usage": { "input_tokens": 3 } }),
        )
        .await
        .expect("stored blob");

    let error = get_run(State(state), Path(run.id))
        .await
        .expect_err("a usage record outside the contract must not pass through untyped");
    let message = format!("{error:?}");
    assert!(
        message.contains("outside WorkflowCallUsage"),
        "error names the contract that was broken: {message}"
    );
    assert!(
        message.contains(&intent.id.to_string()),
        "error names the offending record: {message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_accounts_inspection_reads_an_outstanding_provider_round() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    let opened = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(GatedRoundProvider {
            round_opened: opened.clone(),
            release: release.clone(),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let mut signals = state.broadcast.subscribe();
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "return await agent('wait for the provider', {maxAttempts: 1});".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("launch");
    opened.notified().await;
    wait_for_open_worker_round(&storage).await;
    // The held provider has sent no output. Drain the start signals before
    // releasing it so only a subsequent round update can satisfy the read.
    while signals.try_recv().is_ok() {}
    let detail = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("page")
        .0;
    let expected = serde_json::to_value(
        only_agent_call(&detail)
            .provider_rounds
            .as_ref()
            .expect("rounds"),
    )
    .expect("json");
    let status = crate::tool::workflow_run_status::status_for_session(
        &state,
        session.id,
        &WorkflowRunStatusRequest {
            run_id: Some(started.id),
            worker_id: Some(
                detail
                    .journal
                    .iter()
                    .find(|entry| entry.agent_call.is_some())
                    .unwrap()
                    .id,
            ),
            ..Default::default()
        },
    )
    .await
    .expect("status");
    let account =
        crate::tool::workflow_run_account::account_for_run(&state, session.id, started.id)
            .await
            .expect("account");
    // End the real in-flight work before assertions, including on a broken projection.
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Ok(event) = signals.recv().await {
            if matches!(event, ServerEvent::WorkflowRunUpdated { run_id } if run_id == started.id) {
                let Json(detail) = get_run(State(state.clone()), Path(started.id))
                    .await
                    .expect("run page");
                if only_agent_call(&detail)
                    .provider_rounds
                    .as_ref()
                    .expect("rounds")[0]
                    .completed_at
                    .is_some()
                {
                    break;
                }
            }
        }
    })
    .await
    .expect("the provider settlement must refresh the open run page");
    wait_for_terminal(&state, started.id).await;
    assert_eq!(
        status["runs"][0]["workers"][0]["agent_call"]["provider_rounds"], expected,
        "status carries the page's round activity"
    );
    assert_eq!(
        account["workers"][0]["agent_call"]["provider_rounds"], expected,
        "open account carries the page's round activity"
    );
    assert_eq!(expected.as_array().expect("round list").len(), 1);
    assert!(expected[0]["completed_at"].is_null());
    assert!(expected[0]["started_at"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn review_fix_3_live_worker_liveness() {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .expect("session");
    let opened = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let root = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(EvidenceRoundProvider {
            round_opened: opened.clone(),
            release: release.clone(),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic.id),
        Json(StartInlineWorkflowRunRequest {
            source: "return await agent('wait for the provider', {maxAttempts: 1});".into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("launch");
    opened.notified().await;
    wait_for_open_worker_round(&storage).await;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if state
                .active_workflow_workers
                .lock()
                .expect("workflow worker liveness")
                .values()
                .any(|live| live.first_evidence_at.is_some())
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let detail = get_run(State(state.clone()), Path(started.id))
        .await
        .expect("page")
        .0;
    let expected = serde_json::to_value(
        only_agent_call(&detail)
            .provider_rounds
            .as_ref()
            .expect("rounds"),
    )
    .expect("json");
    let status = crate::tool::workflow_run_status::status_for_session(
        &state,
        session.id,
        &WorkflowRunStatusRequest {
            run_id: Some(started.id),
            worker_id: Some(
                detail
                    .journal
                    .iter()
                    .find(|entry| entry.agent_call.is_some())
                    .unwrap()
                    .id,
            ),
            ..Default::default()
        },
    )
    .await
    .expect("status");
    let account =
        crate::tool::workflow_run_account::account_for_run(&state, session.id, started.id)
            .await
            .expect("account");
    // End the real in-flight work before assertions, including on a broken projection.
    release.notify_one();
    wait_for_terminal(&state, started.id).await;
    assert_eq!(
        status["runs"][0]["workers"][0]["agent_call"]["provider_rounds"], expected,
        "status carries the page's round activity"
    );
    assert_eq!(
        account["workers"][0]["agent_call"]["provider_rounds"], expected,
        "open account carries the page's round activity"
    );
    for (surface, live) in [
        (
            "status",
            &status["runs"][0]["workers"][0]["agent_call"]["liveness"],
        ),
        ("account", &account["workers"][0]["agent_call"]["liveness"]),
    ] {
        assert!(
            live["started_at"].is_string(),
            "{surface}: an active worker must report its observed start: {live}"
        );
        assert!(
            live["first_evidence_at"].is_string(),
            "{surface}: an active worker must report its first output: {live}"
        );
    }
    assert_eq!(expected.as_array().expect("round list").len(), 1);
    assert!(expected[0]["completed_at"].is_null());
    assert!(expected[0]["started_at"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn only_an_explicit_worker_read_returns_its_instructions_and_output() {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let (run_id, _) = journalled_agent_call(&storage, topic.id).await;
    storage
        .create_workflow_run_event(swage_storage::NewWorkflowRunEvent {
            run_id,
            journal_entry_id: Uuid::new_v4(),
            kind: "worker.report".into(),
            payload: serde_json::json!({"result": "another worker's output"}),
            source_surface: "script".into(),
            source_agent_id: None,
            source_session_id: None,
            source_turn_id: None,
        })
        .await
        .unwrap();
    let request = serde_json::to_value(swage_workflow::fixtures::agent_call_request(
        "private worker prompt".into(),
    ))
    .unwrap();
    let entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id,
            seq: 1,
            kind: "agent_call".into(),
            args_hash: journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    storage
        .complete_workflow_journal_entry(
            entry.id,
            serde_json::to_value(AgentCallResult {
                output: serde_json::json!("private worker result"),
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
            .unwrap(),
        )
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::MockProvider::new(Vec::new())),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let overview = crate::tool::workflow_run_status::status_for_session(
        &state,
        session.id,
        &Default::default(),
    )
    .await
    .unwrap();
    let named = crate::tool::workflow_run_status::status_for_session(
        &state,
        session.id,
        &WorkflowRunStatusRequest {
            run_id: Some(run_id),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(overview["runs"][0]["workers"], named["runs"][0]["workers"]);
    let workers = overview["runs"][0]["workers"].as_array().unwrap();
    assert_eq!(workers.len(), 2);
    for compact in workers {
        assert!(
            compact.get("request").is_none(),
            "overview must omit worker request bodies: {compact}"
        );
        assert!(
            compact.get("result").is_none(),
            "overview must omit worker result bodies: {compact}"
        );
        assert!(
            compact.get("agent_call").is_none(),
            "overview must omit full dispatch and provider rounds"
        );
    }
    assert_eq!(workers[1]["status"], "completed");
    assert_eq!(workers[1]["id"], entry.id.to_string());
    let selected = crate::tool::workflow_run_status::status_for_session(
        &state,
        session.id,
        &WorkflowRunStatusRequest {
            run_id: Some(run_id),
            worker_id: Some(entry.id),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    for status in [&overview, &named, &selected] {
        assert!(!status.to_string().contains("another worker's output"));
        assert_eq!(
            status["runs"][0]["pending_events"][0]["payload_omitted"],
            true
        );
    }
    assert_eq!(selected["runs"][0]["workers"].as_array().unwrap().len(), 1);
    assert!(
        crate::tool::workflow_run_status::status_for_session(
            &state,
            session.id,
            &WorkflowRunStatusRequest {
                run_id: Some(run_id),
                worker_id: Some(Uuid::new_v4()),
                ..Default::default()
            },
        )
        .await
        .is_err()
    );
    assert!(
        selected["runs"][0]["workers"][0]["request"]
            .to_string()
            .contains("private worker prompt")
    );
    assert_eq!(
        selected["runs"][0]["workers"][0]["result"]["output"],
        "private worker result"
    );
}

#[test]
fn journal_result_kind_mismatch_is_rejected_at_the_storage_to_wire_seam() {
    let entry = WorkflowJournalRecord {
        id: Uuid::new_v4(),
        run_id: Uuid::new_v4(),
        seq: 0,
        completed_order: Some(0),
        kind: "timer".into(),
        status: "completed".into(),
        args_hash: String::new(),
        request: Value::Null,
        result: Some(serde_json::json!({"kind": "log", "fired": true})),
        terminal_metadata: None,
        error_message: None,
        dispatch: None,
        dispatch_attempts: None,
        termination: None,
        effect_kind: None,
        idempotency_key: None,
        target_kind: None,
        started_at: chrono::Utc::now(),
        completed_at: Some(chrono::Utc::now()),
    };

    let projected = journal_wire(entry, None).expect("journal entry projects");
    assert_eq!(projected.result, None);
}

mod dispatch_attempt_reader_tests {
    use super::*;

    async fn entry_with_attempts(
        attempts: Option<Value>,
    ) -> (SqliteStorage, WorkflowJournalRecord) {
        let storage = SqliteStorage::in_memory().expect("storage");
        let topic = storage.general_scope().await.expect("scope");
        let (run_id, entry_id) = journalled_agent_call(&storage, topic.id).await;
        let dispatch = serde_json::json!({
            "prompt": "answer", "agent_definition_id": null,
            "requested_model": null, "requested_effort": null,
            "placement": null, "grants": null, "attempts": []
        });
        storage.with_conn(move |conn| {
            conn.execute(
                "UPDATE workflow_journal SET dispatch_json = ?1, dispatch_attempts_json = ?2 WHERE id = ?3",
                rusqlite::params![dispatch.to_string(), attempts.map(|v| v.to_string()), entry_id.to_string()],
            )?;
            Ok(())
        }).await.expect("record inputs");
        let entry = storage
            .list_workflow_journal(run_id)
            .await
            .expect("journal")
            .into_iter()
            .find(|entry| entry.id == entry_id)
            .expect("entry");
        (storage, entry)
    }

    fn valid_attempts(turn_id: Uuid) -> Value {
        serde_json::json!([{
            "cause": {"cause": "after_interruption"}, "opened_at": "2026-10-18T12:00:00Z",
            "model": "chosen", "effort": null, "session_id": null,
            "thread_id": null, "turn_id": turn_id
        }])
    }

    fn cases(turn_id: Uuid) -> Vec<(Option<Value>, bool, bool)> {
        vec![
            (None, false, false),
            (Some(serde_json::json!([])), false, false),
            (Some(valid_attempts(turn_id)), true, false),
            (Some(Value::Null), false, true),
            (Some(serde_json::json!({"not": "an array"})), false, true),
            (Some(serde_json::json!([{}])), false, true),
        ]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn attempt_turns_read_absent_valid_and_malformed_records() {
        let turn = Uuid::new_v4();
        for (value, has_attempt, malformed) in cases(turn) {
            let (_, entry) = entry_with_attempts(value).await;
            let actual = agent_call_attempt_turns(&entry);
            if malformed {
                assert!(actual.is_err(), "malformed attempts must fail: {actual:?}");
                assert!(actual.unwrap_err().contains(&entry.id.to_string()));
            } else {
                assert_eq!(
                    actual,
                    Ok(if has_attempt {
                        vec![Some(turn)]
                    } else {
                        vec![]
                    })
                );
            }
        }
        let (_, mut entry) = entry_with_attempts(None).await;
        entry.result = Some(serde_json::json!({"turn_id": turn}));
        assert_eq!(agent_call_attempt_turns(&entry), Ok(vec![Some(turn)]));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn journal_projection_reads_absent_valid_and_malformed_records() {
        let turn = Uuid::new_v4();
        for (value, has_attempt, malformed) in cases(turn) {
            let (_, entry) = entry_with_attempts(value).await;
            let id = entry.id;
            let actual = journal_wire(entry, None);
            if malformed {
                assert!(actual.is_err(), "malformed attempts must fail: {actual:?}");
                assert!(actual.unwrap_err().contains(&id.to_string()));
            } else {
                assert!(actual.is_ok(), "valid journal must project: {actual:?}");
                let dispatch = actual.unwrap().agent_call.unwrap().dispatch.unwrap();
                assert_eq!(dispatch.attempts.len(), usize::from(has_attempt));
                if has_attempt {
                    assert_eq!(dispatch.attempts[0].turn_id, Some(turn));
                    assert_eq!(dispatch.attempts[0].model.as_deref(), Some("chosen"));
                }
            }
        }
        let (_, mut entry) = entry_with_attempts(None).await;
        entry.dispatch.as_mut().unwrap()["attempts"] = valid_attempts(turn);
        let projected = journal_wire(entry, None).unwrap();
        assert_eq!(
            projected.agent_call.unwrap().dispatch.unwrap().attempts[0].turn_id,
            Some(turn)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn worker_account_reads_absent_valid_and_malformed_records() {
        let turn = Uuid::new_v4();
        for (value, has_attempt, malformed) in cases(turn) {
            let (_, entry) = entry_with_attempts(value).await;
            let actual = worker_account(&entry, &HashMap::new(), None);
            if malformed {
                assert!(actual.is_err(), "malformed attempts must fail: {actual:?}");
                assert!(actual.unwrap_err().contains(&entry.id.to_string()));
            } else {
                assert!(actual.is_ok(), "valid worker must be accounted: {actual:?}");
                assert_eq!(
                    actual.unwrap().redispatch_causes,
                    if has_attempt {
                        vec![WorkflowAttemptCause::AfterInterruption]
                    } else {
                        vec![]
                    }
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn terminal_account_names_the_recorded_provider_failure_that_caused_redispatch() {
        let (storage, entry) = entry_with_attempts(Some(serde_json::json!([]))).await;
        let run = storage
            .get_workflow_run(entry.run_id)
            .await
            .expect("read run")
            .expect("run");
        let turn_id = worker_turn(&storage, run.topic_id, "first attempt").await;
        dispatch_attempt(&storage, entry.id, WorkflowAttemptCause::First, turn_id).await;
        open_round(&storage, turn_id, 1).await;
        settle_round(
            &storage,
            turn_id,
            1,
            swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Responded {
                tool_calls: 1,
            },
        )
        .await;
        open_round(&storage, turn_id, 2).await;
        let failure = "provider refused the request".to_owned();
        settle_round(
            &storage,
            turn_id,
            2,
            swage_protocol::client::workflow::WorkflowProviderRoundOutcome::Failed {
                message: failure.clone(),
            },
        )
        .await;

        let cause = attempt_cause_for(&storage, entry.run_id, entry.id)
            .await
            .expect("cause");
        assert_eq!(
            cause,
            WorkflowAttemptCause::AfterProviderFailure {
                failure: failure.clone()
            }
        );

        let resumed_turn = worker_turn(&storage, run.topic_id, "replayed attempt").await;
        dispatch_attempt(&storage, entry.id, cause, resumed_turn).await;
        let entries = storage
            .list_workflow_journal(run.id)
            .await
            .expect("journal");
        let replayed = entries
            .iter()
            .find(|row| row.id == entry.id)
            .expect("replayed call");
        let detail = journal_wire(replayed.clone(), None).expect("worker detail");
        let attempts = detail.agent_call.unwrap().dispatch.unwrap().attempts;
        let account = terminal_account_from_journal(&entries, WorkflowRunEnding::Cancelled, None)
            .expect("terminal account");
        assert_eq!(
            account.workers.cut_short[0].redispatch_causes,
            vec![attempts[1].cause.clone()]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn attempt_cause_reads_absent_valid_and_malformed_records() {
        let turn = Uuid::new_v4();
        for (value, has_attempt, malformed) in cases(turn) {
            let (storage, entry) = entry_with_attempts(value).await;
            let actual = attempt_cause_for(&storage, entry.run_id, entry.id).await;
            if malformed {
                assert!(actual.is_err(), "malformed attempts must fail: {actual:?}");
                assert!(
                    actual
                        .unwrap_err()
                        .to_string()
                        .contains(&entry.id.to_string())
                );
            } else {
                assert!(
                    actual.is_ok(),
                    "valid attempt cause must resolve: {actual:?}"
                );
                assert_eq!(
                    actual.unwrap(),
                    if has_attempt {
                        WorkflowAttemptCause::AfterInterruption
                    } else {
                        WorkflowAttemptCause::First
                    }
                );
            }
        }
    }
}
