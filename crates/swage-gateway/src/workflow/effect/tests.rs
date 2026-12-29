use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use axum::extract::State;
use swage_protocol::client::workflow::{StartWorkflowRunRequest, WorkflowBudget};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, NewWorkflowScript, SqliteStorage, Storage,
    TopicStore, WorkflowStore,
};
use swage_workflow::{EffectPayload, EffectReceipt, journal_args_hash};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::complete_effect_entry;

use crate::error::{Json, Path};
use crate::state::AppState;
use crate::workflow::command_loop::{PARK_TIMER_THRESHOLD_MS, run_host_commands};
use crate::workflow::host::HostCommand;
use crate::workflow::resumption::resume_run;
use crate::workflow::start::{source_hash, start_saved_run};
use crate::workflow::test_support::{
    answer_open_hold, wait_for_active_workflow_run_release, wait_for_open_hold, wait_for_run_state,
    wait_for_terminal,
};
use crate::workflow_delivery::DeliveryCapability;

struct RecordingDeliveryCapability {
    effect_kind: swage_workflow::EffectKind,
    probe_result: Option<EffectReceipt>,
    probes: AtomicUsize,
    deliveries: AtomicUsize,
}

struct FailingDeliveryCapability {
    error: &'static str,
}

struct CancellingDeliveryCapability {
    entered: Arc<Notify>,
}

#[async_trait::async_trait]
impl DeliveryCapability for CancellingDeliveryCapability {
    fn kind(&self) -> &'static str {
        "cancelling"
    }

    fn effect_kind(&self) -> swage_workflow::EffectKind {
        swage_workflow::EffectKind::IdempotencyKey
    }

    async fn deliver(
        &self,
        _key: Uuid,
        _payload: EffectPayload,
        _effect_seq: u64,
        cancellation: CancellationToken,
    ) -> Result<EffectReceipt, String> {
        self.entered.notify_one();
        cancellation.cancelled().await;
        Err("WorkflowCancelledError: run cancelled".into())
    }

    async fn probe(
        &self,
        _key: Uuid,
        _payload: &EffectPayload,
        _effect_seq: u64,
    ) -> Result<Option<EffectReceipt>, String> {
        unreachable!("idempotency-key effects do not probe")
    }
}

#[async_trait::async_trait]
impl DeliveryCapability for FailingDeliveryCapability {
    fn kind(&self) -> &'static str {
        "failing"
    }
    fn effect_kind(&self) -> swage_workflow::EffectKind {
        swage_workflow::EffectKind::IdempotencyKey
    }
    async fn deliver(
        &self,
        _key: Uuid,
        _payload: EffectPayload,
        _effect_seq: u64,
        _cancellation: CancellationToken,
    ) -> Result<EffectReceipt, String> {
        Err(self.error.into())
    }

    async fn probe(
        &self,
        _key: Uuid,
        _payload: &EffectPayload,
        _effect_seq: u64,
    ) -> Result<Option<EffectReceipt>, String> {
        Err(self.error.into())
    }
}

#[async_trait::async_trait]
impl DeliveryCapability for RecordingDeliveryCapability {
    fn kind(&self) -> &'static str {
        "recording"
    }

    fn effect_kind(&self) -> swage_workflow::EffectKind {
        self.effect_kind
    }

    async fn deliver(
        &self,
        _key: Uuid,
        _payload: EffectPayload,
        effect_seq: u64,
        _cancellation: CancellationToken,
    ) -> Result<EffectReceipt, String> {
        self.deliveries.fetch_add(1, Ordering::SeqCst);
        Ok(EffectReceipt {
            delivered: true,
            target: "delivered".into(),
            effect_seq,
        })
    }

    async fn probe(
        &self,
        _key: Uuid,
        _payload: &EffectPayload,
        _effect_seq: u64,
    ) -> Result<Option<EffectReceipt>, String> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        Ok(self.probe_result.clone())
    }
}

async fn started_effect_entry() -> (AppState, Arc<SqliteStorage>, Uuid, Uuid) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            ..swage_storage::fixtures::new_workflow_run(topic.id)
        })
        .await
        .expect("run");
    let request = serde_json::to_value(recovery_payload()).expect("effect request");
    let entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "effect".into(),
            args_hash: journal_args_hash(&request),
            request,
            effect_kind: Some("test".into()),
            idempotency_key: Some(Uuid::new_v4()),
            target_kind: Some("recording".into()),
        })
        .await
        .expect("started entry");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (state, storage, run.id, entry.id)
}

fn recovery_payload() -> EffectPayload {
    EffectPayload {
        content: "recover me".into(),
        metadata: None,
        target: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn started_idempotency_key_effect_resends_once_without_probing() {
    let (state, _, _, entry_id) = started_effect_entry().await;
    let capability = Arc::new(RecordingDeliveryCapability {
        effect_kind: swage_workflow::EffectKind::IdempotencyKey,
        probe_result: None,
        probes: AtomicUsize::new(0),
        deliveries: AtomicUsize::new(0),
    });

    let receipt = complete_effect_entry(
        &state,
        Arc::clone(&capability) as Arc<dyn DeliveryCapability>,
        entry_id,
        recovery_payload(),
        CancellationToken::new(),
        7,
        Uuid::new_v4(),
    )
    .await
    .expect("recover");

    assert_eq!(receipt.target, "delivered");
    assert_eq!(receipt.effect_seq, 7);
    assert_eq!(capability.probes.load(Ordering::SeqCst), 0);
    assert_eq!(capability.deliveries.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn started_check_before_redo_effect_uses_probe_receipt_without_resending() {
    let (state, _, _, entry_id) = started_effect_entry().await;
    let capability = Arc::new(RecordingDeliveryCapability {
        effect_kind: swage_workflow::EffectKind::CheckBeforeRedo,
        probe_result: Some(EffectReceipt {
            delivered: true,
            target: "already-delivered".into(),
            effect_seq: 3,
        }),
        probes: AtomicUsize::new(0),
        deliveries: AtomicUsize::new(0),
    });

    let receipt = complete_effect_entry(
        &state,
        Arc::clone(&capability) as Arc<dyn DeliveryCapability>,
        entry_id,
        recovery_payload(),
        CancellationToken::new(),
        7,
        Uuid::new_v4(),
    )
    .await
    .expect("recover");

    assert_eq!(receipt.target, "already-delivered");
    assert_eq!(receipt.effect_seq, 3);
    assert_eq!(capability.probes.load(Ordering::SeqCst), 1);
    assert_eq!(capability.deliveries.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn started_check_before_redo_effect_resends_once_after_probe_miss() {
    let (state, _, _, entry_id) = started_effect_entry().await;
    let capability = Arc::new(RecordingDeliveryCapability {
        effect_kind: swage_workflow::EffectKind::CheckBeforeRedo,
        probe_result: None,
        probes: AtomicUsize::new(0),
        deliveries: AtomicUsize::new(0),
    });

    let receipt = complete_effect_entry(
        &state,
        Arc::clone(&capability) as Arc<dyn DeliveryCapability>,
        entry_id,
        recovery_payload(),
        CancellationToken::new(),
        7,
        Uuid::new_v4(),
    )
    .await
    .expect("recover");

    assert_eq!(receipt.target, "delivered");
    assert_eq!(receipt.effect_seq, 7);
    assert_eq!(capability.probes.load(Ordering::SeqCst), 1);
    assert_eq!(capability.deliveries.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_effect_settles_with_its_error() {
    let error = "DeliveryError: receiver refused";
    let (state, _, run_id, entry_id) = started_effect_entry().await;
    let result = complete_effect_entry(
        &state,
        Arc::new(FailingDeliveryCapability { error }),
        entry_id,
        recovery_payload(),
        CancellationToken::new(),
        0,
        Uuid::new_v4(),
    )
    .await;
    assert_eq!(result.expect_err("effect fails"), error);
    let entry = state
        .storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal")
        .into_iter()
        .find(|entry| entry.id == entry_id)
        .expect("entry");
    assert_eq!(entry.status, "failed");
    assert_eq!(entry.error_message.as_deref(), Some(error));
}

#[tokio::test(flavor = "multi_thread")]
async fn replayed_failed_effect_returns_recorded_error_without_recovery() {
    let error = "DeliveryError: receiver refused";
    let (state, storage, run_id, entry_id) = started_effect_entry().await;
    state
        .fail_workflow_journal_entry(entry_id, error)
        .await
        .expect("fail entry");
    let replay = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal");
    let topic = storage.general_scope().await.expect("topic");
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
        state,
        run_id,
        topic.id,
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
        replay,
        Arc::new(AtomicU32::new(0)),
        Arc::default(),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Deliver {
        payload: recovery_payload(),
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("replay effect");

    assert_eq!(
        receive.await.expect("reply").expect_err("recorded failure"),
        error
    );
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn delivered_effect_with_completion_persistence_failure_settles_as_failed() {
    let (state, storage, run_id, entry_id) = started_effect_entry().await;
    storage
        .with_conn(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER reject_effect_completion
                 BEFORE UPDATE OF status ON workflow_journal
                 WHEN NEW.id = OLD.id AND NEW.status = 'completed'
                 BEGIN SELECT RAISE(FAIL, 'injected completion persistence failure'); END;",
            )
        })
        .await
        .expect("install failure trigger");
    let capability = Arc::new(RecordingDeliveryCapability {
        effect_kind: swage_workflow::EffectKind::IdempotencyKey,
        probe_result: None,
        probes: AtomicUsize::new(0),
        deliveries: AtomicUsize::new(0),
    });

    let error = complete_effect_entry(
        &state,
        Arc::clone(&capability) as Arc<dyn DeliveryCapability>,
        entry_id,
        recovery_payload(),
        CancellationToken::new(),
        0,
        Uuid::new_v4(),
    )
    .await
    .expect_err("completion persistence fails");

    assert!(error.contains("injected completion persistence failure"));
    assert_eq!(capability.deliveries.load(Ordering::SeqCst), 1);
    let entry = storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal")
        .into_iter()
        .find(|entry| entry.id == entry_id)
        .expect("entry");
    assert_eq!(entry.status, "failed");
    assert_eq!(entry.error_message.as_deref(), Some(error.as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelling_an_in_flight_effect_leaves_its_entry_started() {
    let (state, _, run_id, entry_id) = started_effect_entry().await;
    let cancellation = CancellationToken::new();
    let entered = Arc::new(Notify::new());
    let completion = tokio::spawn({
        let state = state.clone();
        let cancellation = cancellation.clone();
        let entered = Arc::clone(&entered);
        async move {
            complete_effect_entry(
                &state,
                Arc::new(CancellingDeliveryCapability { entered }),
                entry_id,
                recovery_payload(),
                cancellation,
                0,
                Uuid::new_v4(),
            )
            .await
        }
    });
    entered.notified().await;
    cancellation.cancel();
    assert_eq!(
        completion
            .await
            .expect("completion task")
            .expect_err("effect is cancelled"),
        "WorkflowCancelledError: run cancelled"
    );
    let entry = state
        .storage
        .list_workflow_journal(run_id)
        .await
        .expect("journal")
        .into_iter()
        .find(|entry| entry.id == entry_id)
        .expect("entry");
    assert_eq!(entry.status, "started");
    assert_eq!(entry.error_message, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_substitutes_completed_delivery_without_posting_again() {
    let deliveries = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("address");
    let receiver = axum::Router::new().route(
        "/post",
        axum::routing::post({
            let deliveries = Arc::clone(&deliveries);
            move || {
                let deliveries = Arc::clone(&deliveries);
                async move {
                    deliveries.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::NO_CONTENT
                }
            }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, receiver).await.expect("receiver");
    });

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
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "deliver-once".into(),
            description: String::new(),
            source: "return await deliver({ content: args.content })".into(),
            delivery_grant: Some(
                serde_json::json!([{"kind":"webhook","url":format!("http://{address}/post")}]),
            ),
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
            args: serde_json::json!({"content":"checked"}),
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_terminal(&state, started.id).await;
    assert_eq!(deliveries.load(Ordering::SeqCst), 1);

    storage
        .update_workflow_run_state(started.id, "interrupted", None, None, None)
        .await
        .expect("simulate restart");
    let _resumed = resume_run(State(state.clone()), Path(started.id))
        .await
        .expect("resume");
    wait_for_terminal(&state, started.id).await;
    assert_eq!(deliveries.load(Ordering::SeqCst), 1);
}

/// A delivery after a resume takes the next place among the run's
/// deliveries: the replayed ones are counted once.
#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_after_a_resume_takes_the_next_sequence() {
    let deliveries = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("listener");
    let address = listener.local_addr().expect("address");
    let receiver = axum::Router::new().route(
        "/post",
        axum::routing::post({
            let deliveries = Arc::clone(&deliveries);
            move || {
                let deliveries = Arc::clone(&deliveries);
                async move {
                    deliveries.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::NO_CONTENT
                }
            }
        }),
    );
    tokio::spawn(async move {
        axum::serve(listener, receiver).await.expect("receiver");
    });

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
    let (script, _) = storage
        .create_workflow_script(NewWorkflowScript {
            topic_id: topic.id,
            name: "deliver-around-a-hold".into(),
            description: String::new(),
            source: r#"
                const first = await deliver({ content: "one" });
                await hold({ content: "Go on?", verdicts: ["ship", "hold"] });
                const second = await deliver({ content: "two" });
                return [first.effect_seq, second.effect_seq];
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
        .expect("script");
    let Json(started) = start_saved_run(
        State(state.clone()),
        Path(script.id),
        Json(StartWorkflowRunRequest {
            args: serde_json::Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start");
    wait_for_run_state(&storage, started.id, "parked").await;
    wait_for_active_workflow_run_release(&state, started.id).await;
    let hold_id = wait_for_open_hold(&storage, started.id).await;

    // Answering the hold resumes the run from its journal.
    answer_open_hold(&state, hold_id).await;
    wait_for_terminal(&state, started.id).await;

    let run = storage
        .get_workflow_run(started.id)
        .await
        .expect("run")
        .expect("present");
    assert_eq!(run.state, "completed", "{:?}", run.error_message);
    assert_eq!(run.final_output, Some(serde_json::json!([0, 1])));
    assert_eq!(deliveries.load(Ordering::SeqCst), 2);
}
