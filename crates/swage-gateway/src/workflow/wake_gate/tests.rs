use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use serde_json::Value;
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, SqliteStorage, Storage, TopicStore, WorkflowStore,
};
use swage_workflow::{EventDelivery, GateRequest, RunEventPost};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::evaluate_run_gate;

use crate::error::Path;
use crate::state::AppState;
use crate::workflow::host::HostCommand;
use crate::workflow::run_event::complete_event_post;
use crate::workflow::run_projection::get_run;
use crate::workflow::start::source_hash;
use crate::workflow::test_support::{
    ScriptedGateProvider, SharedKeyCatalogues, Withdrawal, event_gate_fixture, send_post_event,
    served_models, spawn_event_loop,
};

struct RecordingGateProvider {
    model_id: &'static str,
    calls: AtomicUsize,
    requests: std::sync::Mutex<Vec<swage_core::CompletionRequest>>,
}

impl RecordingGateProvider {
    fn new(model_id: &'static str) -> Self {
        Self {
            model_id,
            calls: AtomicUsize::new(0),
            requests: std::sync::Mutex::new(Vec::new()),
        }
    }
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for RecordingGateProvider {
    fn model_id(&self) -> &str {
        self.model_id
    }

    async fn complete(
        &self,
        request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().expect("requests").push(request);
        Ok(swage_core::CompletionResponse {
            content: r#"{"wake":true,"reasoning":"event is decisive"}"#.into(),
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

type GateFixture = (
    Arc<SqliteStorage>,
    AppState,
    swage_storage::WorkflowRunRecord,
    Arc<RecordingGateProvider>,
    Arc<RecordingGateProvider>,
);

async fn configured_event_gate_fixture() -> GateFixture {
    event_gate_fixture_with_light_work("").await
}

/// The fixture with `light` as the Light work model, empty for none.
async fn event_gate_fixture_with_light_work(light: &str) -> GateFixture {
    let default_provider_model = "default-provider-model";
    let selected_provider_model = "provider-facing-model";
    let default = Arc::new(RecordingGateProvider::new(default_provider_model));
    let selected = Arc::new(RecordingGateProvider::new(selected_provider_model));
    let provider = Arc::new(swage_provider::failover::FailoverProvider::with_defaults(
        vec![
            Arc::clone(&default) as Arc<dyn swage_provider::LlmProvider>,
            Arc::clone(&selected) as Arc<dyn swage_provider::LlmProvider>,
        ],
    ));
    let config = swage_config::ResolvedConfig {
        models: swage_config::ModelCatalogConfig {
            default: "default".into(),
            light: light.into(),
            entries: [
                (
                    "default".into(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "default-provider".into(),
                        model_id: default_provider_model.into(),
                        ..Default::default()
                    },
                ),
                (
                    "gate-alias".into(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "selected-provider".into(),
                        model_id: selected_provider_model.into(),
                        aliases: vec!["cheap-gate".into()],
                        ..Default::default()
                    },
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        },
        providers: swage_config::ProviderCatalogConfig {
            default: "default-provider".into(),
            entries: ["default-provider", "selected-provider"]
                .into_iter()
                .map(|id| (id.into(), swage_config::ProviderEndpointConfig::default()))
                .collect(),
        },
        ..Default::default()
    };
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        provider,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let run = run_with_a_pending_event(&state, topic.id, Default::default()).await;
    (storage, state, run, default, selected)
}

/// A run in `topic_id` carrying `models`, with one event pending.
async fn run_with_a_pending_event(
    state: &AppState,
    topic_id: uuid::Uuid,
    models: swage_storage::WorkflowRunModels,
) -> swage_storage::WorkflowRunRecord {
    let run = state
        .storage
        .create_workflow_run(NewWorkflowRun {
            source_hash: source_hash("return null"),
            models,
            ..swage_storage::fixtures::new_workflow_run(topic_id)
        })
        .await
        .expect("run");
    let entry = state
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "event".into(),
            args_hash: "test-event".into(),
            request: serde_json::json!({"kind": "completion"}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("event intent");
    complete_event_post(
        state,
        run.id,
        entry.id,
        RunEventPost {
            kind: "worker.completion".into(),
            payload: serde_json::json!({"worker": "w1"}),
        },
    )
    .await
    .expect("pending event");
    run
}

async fn gate_without_a_model(state: &AppState, run_id: uuid::Uuid) {
    Box::pin(evaluate_run_gate(
        state,
        run_id,
        &GateRequest {
            criteria: "wake on completion".into(),
            model: None,
        },
        CancellationToken::new(),
    ))
    .await
    .expect("gate verdict");
}

/// A run a conversation started inherits its model; with no Light work
/// model, a gate that names none runs on it rather than on the Default.
#[tokio::test(flavor = "multi_thread")]
async fn gate_without_a_model_runs_on_the_model_its_run_inherited() {
    let (storage, state, _run, default, selected) = configured_event_gate_fixture().await;
    let topic = storage.general_scope().await.expect("topic");
    let run = run_with_a_pending_event(
        &state,
        topic.id,
        swage_storage::WorkflowRunModels {
            inherited: Some("gate-alias".into()),
            ..Default::default()
        },
    )
    .await;

    Box::pin(gate_without_a_model(&state, run.id)).await;

    assert_eq!(default.calls.load(Ordering::SeqCst), 0);
    assert_eq!(selected.calls.load(Ordering::SeqCst), 1);
}

/// A topic's own Light work model serves the gates of runs in it.
#[tokio::test(flavor = "multi_thread")]
async fn gate_without_a_model_runs_on_its_topics_light_work_model() {
    let (storage, state, _run, default, selected) = configured_event_gate_fixture().await;
    let topic_dir = state.config_root.join("topics/research");
    std::fs::create_dir_all(&topic_dir).expect("topic config directory");
    std::fs::write(
        topic_dir.join("config.toml"),
        "[models]\nlight = \"gate-alias\"\n",
    )
    .expect("topic config");
    let topic = TopicStore::create(
        storage.as_ref(),
        swage_storage::NewTopic {
            name: "research".into(),
            slug: "research".into(),
        },
    )
    .await
    .expect("topic");
    let run = run_with_a_pending_event(&state, topic.id, Default::default()).await;

    Box::pin(gate_without_a_model(&state, run.id)).await;

    assert_eq!(default.calls.load(Ordering::SeqCst), 0);
    assert_eq!(selected.calls.load(Ordering::SeqCst), 1);
}

/// A topic that switches every model off offers its wake checks none: the
/// check is refused, not sent to the installation's provider.
#[tokio::test(flavor = "multi_thread")]
async fn gate_without_a_model_is_refused_where_its_topic_offers_none() {
    let (storage, state, _run, default, selected) = configured_event_gate_fixture().await;
    let topic_dir = state.config_root.join("topics/research");
    std::fs::create_dir_all(&topic_dir).expect("topic config directory");
    std::fs::write(
        topic_dir.join("config.toml"),
        "[models]\ndefault = \"\"\n\n\
         [models.entries.default]\nprovider_id = \"default-provider\"\nmodel_id = \"d\"\noffered = false\n\n\
         [models.entries.gate-alias]\nprovider_id = \"selected-provider\"\nmodel_id = \"s\"\noffered = false\n",
    )
    .expect("topic config");
    let topic = TopicStore::create(
        storage.as_ref(),
        swage_storage::NewTopic {
            name: "research".into(),
            slug: "research".into(),
        },
    )
    .await
    .expect("topic");
    let run = run_with_a_pending_event(&state, topic.id, Default::default()).await;

    let refused = Box::pin(evaluate_run_gate(
        &state,
        run.id,
        &GateRequest {
            criteria: "wake on completion".into(),
            model: None,
        },
        CancellationToken::new(),
    ))
    .await
    .expect_err("no model is offered");

    assert!(refused.contains("switched off"), "{refused}");
    assert_eq!(default.calls.load(Ordering::SeqCst), 0);
    assert_eq!(selected.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn configured_gate_model_sends_the_catalogue_entries_model_id() {
    let (_storage, state, run, _default, selected) = configured_event_gate_fixture().await;

    Box::pin(evaluate_run_gate(
        &state,
        run.id,
        &GateRequest {
            criteria: "wake on completion".into(),
            model: Some("cheap-gate".into()),
        },
        CancellationToken::new(),
    ))
    .await
    .expect("gate verdict");

    let requests = selected.requests.lock().expect("requests");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model.as_deref(), Some("provider-facing-model"));
}

#[tokio::test(flavor = "multi_thread")]
async fn configured_gate_model_reaches_its_non_default_provider() {
    let (_storage, state, run, default, selected) = configured_event_gate_fixture().await;

    Box::pin(evaluate_run_gate(
        &state,
        run.id,
        &GateRequest {
            criteria: "wake on completion".into(),
            model: Some("gate-alias".into()),
        },
        CancellationToken::new(),
    ))
    .await
    .expect("gate verdict");

    assert_eq!(selected.calls.load(Ordering::SeqCst), 1);
    assert_eq!(default.calls.load(Ordering::SeqCst), 0);
}

/// With no Light work model, a gate belonging to no conversation runs on
/// the Default.
#[tokio::test(flavor = "multi_thread")]
async fn gate_without_a_model_or_light_work_model_uses_the_default_model_and_provider() {
    let (_storage, state, run, default, selected) = configured_event_gate_fixture().await;

    Box::pin(evaluate_run_gate(
        &state,
        run.id,
        &GateRequest {
            criteria: "wake on completion".into(),
            model: None,
        },
        CancellationToken::new(),
    ))
    .await
    .expect("gate verdict");

    assert_eq!(default.calls.load(Ordering::SeqCst), 1);
    assert_eq!(selected.calls.load(Ordering::SeqCst), 0);
    let requests = default.requests.lock().expect("requests");
    assert_eq!(requests[0].model.as_deref(), Some("default-provider-model"));
}

/// A gate that names no model is light work, and runs on the Light work
/// model where one is chosen.
#[tokio::test(flavor = "multi_thread")]
async fn gate_without_a_model_runs_on_the_light_work_model() {
    let (_storage, state, run, default, selected) =
        event_gate_fixture_with_light_work("gate-alias").await;

    Box::pin(evaluate_run_gate(
        &state,
        run.id,
        &GateRequest {
            criteria: "wake on completion".into(),
            model: None,
        },
        CancellationToken::new(),
    ))
    .await
    .expect("gate verdict");

    assert_eq!(default.calls.load(Ordering::SeqCst), 0);
    let requests = selected.requests.lock().expect("requests");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model.as_deref(), Some("provider-facing-model"));
}

#[tokio::test(flavor = "multi_thread")]
async fn unknown_gate_model_retains_the_catalogue_error() {
    let (_storage, state, run, default, selected) = configured_event_gate_fixture().await;

    let error = Box::pin(evaluate_run_gate(
        &state,
        run.id,
        &GateRequest {
            criteria: "wake on completion".into(),
            model: Some("missing".into()),
        },
        CancellationToken::new(),
    ))
    .await
    .expect_err("unknown model");

    assert_eq!(
        error,
        "RunEventError: gate model 'missing' is not in the configured model catalogue"
    );
    assert_eq!(default.calls.load(Ordering::SeqCst), 0);
    assert_eq!(selected.calls.load(Ordering::SeqCst), 0);
}

async fn send_gate(
    tx: &mpsc::UnboundedSender<HostCommand>,
    criteria: &str,
) -> Result<Value, String> {
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Gate {
        request: GateRequest {
            criteria: criteria.into(),
            model: None,
        },
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("gate");
    receive.await.expect("gate reply")
}

#[tokio::test(flavor = "multi_thread")]
async fn suppressed_events_ride_the_next_wake_and_metrics_derive() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::from([
            r#"{"wake": false, "reasoning": "only one pipeline has settled"}"#,
            r#"{"wake": true, "reasoning": "both pipelines settled with evidence"}"#,
        ])),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(Arc::clone(&provider)).await;
    let (tx, task) = spawn_event_loop(state.clone(), run.id, run.topic_id, vec![]);

    let first = send_post_event(
        &tx,
        "worker.completion",
        serde_json::json!({"worker": "w1"}),
    )
    .await
    .expect("first post");
    assert_eq!(first["seq"], 1);
    let suppressed = send_gate(&tx, "wake when every pipeline has settled")
        .await
        .expect("first gate");
    assert_eq!(suppressed["wake"], false);
    assert_eq!(suppressed["read_up_to_seq"], 1);

    // The suppressed event is still pending: the next gate reads it
    // again beside the new one — suppression consumes nothing.
    send_post_event(
        &tx,
        "worker.completion",
        serde_json::json!({"worker": "w2"}),
    )
    .await
    .expect("second post");
    let waking = send_gate(&tx, "wake when every pipeline has settled")
        .await
        .expect("second gate");
    assert_eq!(waking["wake"], true);
    assert_eq!(waking["events"].as_array().expect("events").len(), 2);
    assert_eq!(waking["read_up_to_seq"], 2);

    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::DeliverEvents {
        selection: EventDelivery::Through { up_to_seq: 2 },
        reply,
    })
    .expect("deliver");
    let delivered = receive.await.expect("deliver reply").expect("delivered");
    assert_eq!(delivered["delivered"], 2);
    drop(tx);
    task.await.expect("host loop");

    let detail = get_run(State(state), Path(run.id)).await.expect("detail").0;
    assert_eq!(detail.wake_metrics.gate_evaluations, 2);
    assert_eq!(detail.wake_metrics.gate_wakes, 1);
    assert_eq!(detail.wake_metrics.gate_suppressions, 1);
    assert_eq!(detail.wake_metrics.events_posted, 2);
    assert_eq!(detail.wake_metrics.events_pending, 0);
    let kinds: Vec<_> = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal")
        .into_iter()
        .map(|entry| entry.kind)
        .collect();
    assert_eq!(kinds, ["event", "gate", "event", "gate", "event"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn gate_treats_an_unfamiliar_event_kind_as_wakeable_data() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::from([
            r#"{"wake": true, "reasoning": "the custom signal requires attention"}"#,
        ])),
        calls: AtomicUsize::new(0),
    });
    let (_storage, state, run) = event_gate_fixture(Arc::clone(&provider)).await;
    let (tx, task) = spawn_event_loop(state, run.id, run.topic_id, vec![]);

    send_post_event(
        &tx,
        " experiment.signal-v2 ",
        serde_json::json!({"outcome": "unexpected"}),
    )
    .await
    .expect("post unfamiliar kind");
    let verdict = send_gate(&tx, "wake for novel experimental outcomes")
        .await
        .expect("gate unfamiliar kind");

    assert_eq!(verdict["wake"], true);
    assert_eq!(verdict["events"][0]["kind"], "experiment.signal-v2");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
    drop(tx);
    task.await.expect("host loop");
}

#[tokio::test(flavor = "multi_thread")]
async fn replayed_posts_and_gates_return_recorded_results_without_reexecution() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::from([
            r#"{"wake": false, "reasoning": "nothing decisive yet"}"#,
        ])),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(Arc::clone(&provider)).await;
    let (tx, task) = spawn_event_loop(state.clone(), run.id, run.topic_id, vec![]);
    send_post_event(
        &tx,
        "worker.escalation",
        serde_json::json!({"worker": "w1"}),
    )
    .await
    .expect("post");
    let live = send_gate(&tx, "wake on any escalation")
        .await
        .expect("gate");
    assert_eq!(live["wake"], false);
    drop(tx);
    task.await.expect("first loop");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 1);

    // Resume: the same script steps replay against the journal. The post
    // finds its existing row (no duplicate event) and the gate returns
    // its recorded verdict without consulting the model again.
    let replay = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    let (tx, task) = spawn_event_loop(state, run.id, run.topic_id, replay);
    let replayed_post = send_post_event(
        &tx,
        "worker.escalation",
        serde_json::json!({"worker": "w1"}),
    )
    .await
    .expect("replayed post");
    assert_eq!(replayed_post["seq"], 1);
    let replayed_gate = send_gate(&tx, "wake on any escalation")
        .await
        .expect("replayed gate");
    assert_eq!(replayed_gate["wake"], false);
    drop(tx);
    task.await.expect("second loop");
    assert_eq!(
        storage
            .list_workflow_run_events(run.id)
            .await
            .expect("events")
            .len(),
        1,
        "the replayed post duplicated nothing"
    );
    assert_eq!(
        provider.calls.load(Ordering::SeqCst),
        1,
        "the replayed gate never re-consulted the model"
    );
}

/// A gate that says nothing worth waking for is refused before a model is
/// asked, whatever is pending, and the refusal is on record. One a run already
/// recorded with a verdict still replays to that verdict.
#[tokio::test(flavor = "multi_thread")]
async fn a_gate_without_criteria_is_refused_unless_the_run_already_recorded_it() {
    let provider = Arc::new(ScriptedGateProvider {
        replies: std::sync::Mutex::new(std::collections::VecDeque::new()),
        calls: AtomicUsize::new(0),
    });
    let (storage, state, run) = event_gate_fixture(Arc::clone(&provider)).await;
    let (tx, task) = spawn_event_loop(state.clone(), run.id, run.topic_id, vec![]);
    for criteria in ["", " \n"] {
        let refused = send_gate(&tx, criteria).await.expect_err("refused");
        assert!(refused.contains("needs `criteria`"), "{refused}");
    }
    drop(tx);
    task.await.expect("host loop");
    assert_eq!(provider.calls.load(Ordering::SeqCst), 0);
    let refusals = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    assert_eq!(refusals.len(), 2);
    assert!(refusals.iter().all(|entry| entry.status == "failed"));

    // With nothing pending a gate answers without a model, so an accepted
    // gate's record, its criteria then blanked, stands for an older run's.
    let run = storage
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(run.topic_id))
        .await
        .expect("run");
    let (tx, task) = spawn_event_loop(state.clone(), run.id, run.topic_id, vec![]);
    let live = send_gate(&tx, "wake on any escalation")
        .await
        .expect("gate");
    drop(tx);
    task.await.expect("host loop");
    let mut recorded = storage
        .list_workflow_journal(run.id)
        .await
        .expect("journal");
    recorded[0].request["criteria"] = "".into();
    recorded[0].args_hash = swage_workflow::journal_args_hash(&recorded[0].request);
    let (tx, task) = spawn_event_loop(state, run.id, run.topic_id, recorded);
    assert_eq!(send_gate(&tx, "").await.expect("replayed gate"), live);
    drop(tx);
    task.await.expect("host loop");
}

fn agent_layer(state: &AppState, agent: &str, text: &str) {
    let dir = swage_core::ScopeLocation::General.agent_dir(&state.config_root, agent);
    std::fs::create_dir_all(&dir).expect("agent directory");
    std::fs::write(dir.join("config.toml"), text).expect("agent configuration");
}

fn scope(topic_id: uuid::Uuid, agent: &str) -> Option<swage_storage::WorkflowCatalogueScope> {
    Some(swage_storage::WorkflowCatalogueScope {
        topic_id,
        agent_id: Some(agent.into()),
    })
}

/// A run's light work runs on the Light work model of the conversation
/// that started it, from that conversation's own configuration, even where
/// the run works from the catalogue another agent handed it its model from.
#[tokio::test(flavor = "multi_thread")]
async fn gate_without_a_model_runs_on_the_starting_conversations_own_light_work_model() {
    let (storage, state, _run, default, selected) = configured_event_gate_fixture().await;
    let topic = storage.general_scope().await.expect("topic");
    agent_layer(&state, "child", "[models]\nlight = \"gate-alias\"\n");
    let run = run_with_a_pending_event(
        &state,
        topic.id,
        swage_storage::WorkflowRunModels {
            catalogue_scope: scope(topic.id, "child"),
            inherited_scope: scope(topic.id, "root"),
            ..Default::default()
        },
    )
    .await;

    Box::pin(gate_without_a_model(&state, run.id)).await;

    assert_eq!(default.calls.load(Ordering::SeqCst), 0);
    assert_eq!(selected.calls.load(Ordering::SeqCst), 1);
}

/// The Light work model of the agent that handed the conversation its
/// model is not the conversation's: with none of its own, the gate runs on
/// the run catalogue's default.
#[tokio::test(flavor = "multi_thread")]
async fn gate_without_a_model_ignores_the_handing_agents_light_work_model() {
    let (storage, state, _run, default, selected) = configured_event_gate_fixture().await;
    let topic = storage.general_scope().await.expect("topic");
    agent_layer(&state, "root", "[models]\nlight = \"gate-alias\"\n");
    let run = run_with_a_pending_event(
        &state,
        topic.id,
        swage_storage::WorkflowRunModels {
            catalogue_scope: scope(topic.id, "child"),
            inherited_scope: scope(topic.id, "root"),
            ..Default::default()
        },
    )
    .await;

    Box::pin(gate_without_a_model(&state, run.id)).await;

    assert_eq!(default.calls.load(Ordering::SeqCst), 1);
    assert_eq!(selected.calls.load(Ordering::SeqCst), 0);
}

/// A run of `catalogues`' child conversation (or `conversation`), with its
/// models as the launcher captures them, and an event pending.
async fn conversation_run_with_a_pending_event(
    catalogues: &SharedKeyCatalogues,
    conversation: Option<uuid::Uuid>,
) -> swage_storage::WorkflowRunRecord {
    use swage_storage::SessionStore;
    let session = match conversation {
        Some(id) => catalogues
            .storage
            .get_session(id)
            .await
            .expect("session")
            .expect("present"),
        None => catalogues.child.clone(),
    };
    let models =
        crate::workflow::launcher::conversation_run_models(&catalogues.state, &session, None)
            .await
            .expect("run models");
    run_with_a_pending_event(&catalogues.state, catalogues.topic_id, models).await
}

async fn gate_naming(
    state: &AppState,
    run_id: uuid::Uuid,
    model: Option<&str>,
) -> Result<Value, String> {
    Box::pin(evaluate_run_gate(
        state,
        run_id,
        &GateRequest {
            criteria: "wake on completion".into(),
            model: model.map(str::to_owned),
        },
        CancellationToken::new(),
    ))
    .await
}

/// A model a gate names is read in the catalogue of the conversation that
/// started its run, never in the one that conversation's model came from:
/// a key both hold reaches the conversation's own endpoint.
#[tokio::test(flavor = "multi_thread")]
async fn a_gate_naming_a_model_reads_it_in_the_starting_conversations_catalogue() {
    let catalogues = SharedKeyCatalogues::new().await;
    let run = conversation_run_with_a_pending_event(&catalogues, None).await;

    let _ = Box::pin(gate_naming(&catalogues.state, run.id, Some("shared"))).await;

    catalogues.assert_only_the_childs_catalogue_served("a gate naming a model");
}

/// A gate naming no model is light work: it runs on the starting
/// conversation's own Light work model, read in its own catalogue; with
/// none, on the conversation's model, sent to the endpoint of the
/// catalogue that model came from.
#[tokio::test(flavor = "multi_thread")]
async fn a_gate_naming_no_model_runs_on_the_conversations_light_work_or_its_model() {
    let catalogues = SharedKeyCatalogues::new().await;
    let run = conversation_run_with_a_pending_event(&catalogues, None).await;

    let _ = Box::pin(gate_naming(&catalogues.state, run.id, None)).await;

    assert_eq!(
        served_models(&catalogues.root_endpoint),
        vec!["handed-wire".to_owned()]
    );
    assert!(served_models(&catalogues.child_endpoint).is_empty());
    assert!(served_models(&catalogues.default_endpoint).is_empty());

    catalogues.clear_endpoints();
    // The root agent's Light work model is not the conversation's.
    let mut root = std::fs::read_to_string(
        swage_core::ScopeLocation::General
            .agent_dir(&catalogues.state.config_root, "root")
            .join("config.toml"),
    )
    .expect("root configuration");
    root.insert_str(0, "[models]\nlight = \"shared\"\n\n");
    catalogues.agent_layer("root", &root);
    let mut own = std::fs::read_to_string(
        swage_core::ScopeLocation::General
            .agent_dir(&catalogues.state.config_root, &catalogues.child.agent_id)
            .join("config.toml"),
    )
    .expect("the child's configuration");
    own.insert_str(0, "[models]\nlight = \"shared\"\n\n");
    catalogues.agent_layer(&catalogues.child.agent_id, &own);

    let _ = Box::pin(gate_naming(&catalogues.state, run.id, None)).await;

    catalogues.assert_only_the_childs_catalogue_served("a light gate");
}

/// A gate naming no model, in a run whose conversation's model has since
/// been withdrawn where it came from (switched off, its key pointed at a
/// different model, or switched off with everything else its catalogue
/// offers), is refused by that model's name and reaches no model at all,
/// the Default included: for a delegated child's handed model and a
/// conversation's own.
#[tokio::test(flavor = "multi_thread")]
async fn a_gate_naming_no_model_is_refused_once_the_conversations_model_is_withdrawn() {
    let withdrawals = [
        Withdrawal::SwitchedOff,
        Withdrawal::Reassigned,
        Withdrawal::EverythingSwitchedOff,
    ];
    for (conversation, handed) in [
        ("a delegated child", true),
        ("a conversation on its own model", false),
    ] {
        for withdrawal in withdrawals {
            let case = format!("{conversation}, {withdrawal:?}");
            let catalogues = SharedKeyCatalogues::new().await;
            let (run, key) = if handed {
                let run = conversation_run_with_a_pending_event(&catalogues, None).await;
                catalogues.withdraw_handed_model(withdrawal);
                (run, "handed")
            } else {
                let session = catalogues.conversation_on_its_own_shared_model().await;
                let run = conversation_run_with_a_pending_event(&catalogues, Some(session)).await;
                catalogues.withdraw_the_childs_shared_model(withdrawal);
                (run, "shared")
            };

            let refused = Box::pin(gate_naming(&catalogues.state, run.id, None))
                .await
                .expect_err("the gate is refused");

            assert!(
                refused.contains(&format!("'{key}'")) && refused.contains(withdrawal.reason()),
                "{case}: {refused}"
            );
            catalogues.assert_nothing_served(&case);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_check_stops_while_the_model_is_being_greeted() {
    let asked = Arc::new(tokio::sync::Notify::new());
    let notify = asked.clone();
    let router = axum::Router::new().fallback(move || {
        notify.notify_one();
        std::future::pending::<String>()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let (storage, state, _, _, _) = configured_event_gate_fixture().await;
    let topic = TopicStore::create(
        storage.as_ref(),
        swage_storage::NewTopic {
            name: "Waiting".into(),
            slug: "waiting".into(),
        },
    )
    .await
    .unwrap();
    let dir = topic.location().data_dir(&state.config_root);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.toml"),
        format!(
            "[providers.entries.default-provider]\nprotocol = \"openai\"\nbase_url = {url:?}\n"
        ),
    )
    .unwrap();
    let run = run_with_a_pending_event(&state, topic.id, Default::default()).await;
    state.model_checks.start();
    let stop = CancellationToken::new();
    let request = GateRequest {
        criteria: "wake on completion".into(),
        model: None,
    };
    let gate = Box::pin(evaluate_run_gate(&state, run.id, &request, stop.clone()));
    let cancel = async {
        asked.notified().await;
        stop.cancel();
    };
    let ended = tokio::time::timeout(crate::test_support::HANG_BOUND, async {
        tokio::join!(gate, cancel).0
    })
    .await;
    state.model_checks.stop();
    state.model_checks.drained().await;
    assert!(
        ended
            .expect("Stop ends the wait")
            .unwrap_err()
            .contains("WorkflowCancelledError")
    );
}
