//! Fixtures the tests of more than one workflow module share.
//!
//! A fixture that only one module's tests use lives in that module's
//! `tests.rs`; it moves here when a second module's tests need it.

use std::sync::{
    Arc,
    atomic::{AtomicU32, AtomicU64},
};

use serde_json::Value;
use swage_protocol::client::workflow::{
    StartInlineWorkflowRunRequest, WorkflowBudget, WorkflowRun, WorkflowRunDetailResponse,
};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, ProviderRoundStore, SessionStore, SqliteStorage,
    Storage, ThreadStore, TopicStore, TurnStore, WorkflowRunRecord, WorkflowStore,
};
use swage_workflow::{
    AgentCallRequest, AgentCallResult, ResolvedWorkerPlacement, WorkflowHostError,
};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::journal::{open_agent_call_attempt, resolve_agent_call_attempt};
use super::{
    BARE_WORKFLOW_AGENT_ID, HostCommand, PARK_TIMER_THRESHOLD_MS, run_host_commands, source_hash,
};
use crate::state::AppState;

/// A run and a started journal entry for a worker call, as the host
/// would have created them before dispatching one.
///
/// A call's dispatch record attaches to its journal entry, so a fixture
/// driving `run_ephemeral_agent_call` needs a real entry rather than a
/// fresh UUID standing in for one.
pub(super) async fn journalled_agent_call(storage: &SqliteStorage, topic_id: Uuid) -> (Uuid, Uuid) {
    let run = storage
        .create_workflow_run(NewWorkflowRun {
            source: Some("agent call fixture".into()),
            source_hash: source_hash("agent call fixture"),
            ..swage_storage::fixtures::new_workflow_run(topic_id)
        })
        .await
        .expect("run");
    let request = serde_json::json!({"kind": "agent_call"});
    let entry = storage
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 0,
            kind: "agent_call".into(),
            args_hash: swage_workflow::journal_args_hash(&request),
            request,
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .expect("started entry");
    (run.id, entry.id)
}

/// Streams scripted outputs in order and records each request's message
/// texts, so a test can assert what history a turn actually carried.
pub(super) struct ScriptedRecordingProvider {
    pub(super) outputs: std::sync::Mutex<std::collections::VecDeque<Vec<swage_core::StreamChunk>>>,
    pub(super) requests: std::sync::Mutex<Vec<swage_core::CompletionRequest>>,
}

pub(super) fn scripted_text_output(content: &str) -> Vec<swage_core::StreamChunk> {
    scripted_text_output_with_usage(content, 1, 1)
}

pub(super) fn scripted_text_output_with_usage(
    content: &str,
    input_tokens: u32,
    output_tokens: u32,
) -> Vec<swage_core::StreamChunk> {
    vec![
        swage_core::StreamChunk::Delta {
            content: content.into(),
        },
        swage_core::StreamChunk::Usage(swage_core::TokenUsage {
            input_tokens,
            output_tokens,
        }),
        swage_core::StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for ScriptedRecordingProvider {
    fn model_id(&self) -> &str {
        "scripted-model"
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
        self.requests.lock().expect("requests").push(request);
        match self.outputs.lock().expect("outputs").pop_front() {
            Some(output) => Box::pin(futures::stream::iter(output)),
            None => Box::pin(futures::stream::pending()),
        }
    }
}

pub(super) async fn wait_for_run_state(
    storage: &SqliteStorage,
    run_id: Uuid,
    expected: &str,
) -> WorkflowRunRecord {
    wait_for_run_state_in(storage, run_id, &[expected]).await
}

pub(super) async fn wait_for_run_state_in(
    storage: &SqliteStorage,
    run_id: Uuid,
    expected: &[&str],
) -> WorkflowRunRecord {
    loop {
        let run = storage
            .get_workflow_run(run_id)
            .await
            .expect("get workflow run")
            .expect("workflow run");
        if expected.contains(&run.state.as_str()) {
            return run;
        }
        if matches!(run.state.as_str(), "completed" | "failed" | "cancelled") {
            panic!(
                "run {run_id} reached {} instead of one of {expected:?}: {:?}",
                run.state, run.error_message
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

pub(super) async fn stored_worker_liveness(
    storage: &SqliteStorage,
    entry_id: Uuid,
) -> Option<swage_workflow::WorkerLiveness> {
    let metadata = storage
        .with_conn(move |connection| {
            connection.query_row(
                "SELECT terminal_metadata_json FROM workflow_journal WHERE id = ?1",
                [entry_id.to_string()],
                |row| row.get::<_, Option<String>>(0),
            )
        })
        .await
        .expect("read durable terminal metadata")?;
    let metadata: Value = serde_json::from_str(&metadata).expect("terminal metadata JSON");
    serde_json::from_value(metadata.get("liveness")?.clone()).expect("stored worker liveness shape")
}

// Worker fixtures use the test-harness sandbox path, independent of the
// product's sandbox default and its degradation audit.
pub(super) fn workflow_worker_test_config() -> swage_config::ResolvedConfig {
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = true;
    config
}

/// Completion is event/state driven; this bound only diagnoses a hung journey.
pub(super) fn workflow_journey(
    journey: impl std::future::Future<Output = ()>,
) -> impl std::future::Future<Output = ()> {
    let journey = Box::pin(journey);
    async move {
        tokio::time::timeout(std::time::Duration::from_secs(180), journey)
            .await
            .expect("workflow journey hung before its required event or state");
    }
}

pub(super) struct WorkflowTestApi {
    pub(super) address: std::net::SocketAddr,
    pub(super) server: tokio::task::JoinHandle<()>,
}

impl WorkflowTestApi {
    pub(super) async fn start(state: AppState) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind isolated workflow gateway");
        let address = listener.local_addr().expect("workflow gateway address");
        let router = crate::server::build_router(state);
        let server = tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("serve workflow gateway");
        });
        Self { address, server }
    }

    pub(super) fn run_url(&self, id: Uuid) -> String {
        format!("http://{}/api/workflow-runs/{id}", self.address)
    }

    pub(super) async fn start_inline(
        &self,
        topic: Uuid,
        request: StartInlineWorkflowRunRequest,
    ) -> WorkflowRun {
        reqwest::Client::new()
            .post(format!(
                "http://{}/api/topics/{topic}/workflow-runs",
                self.address
            ))
            .json(&request)
            .send()
            .await
            .expect("start workflow over HTTP")
            .error_for_status()
            .expect("workflow start succeeds")
            .json()
            .await
            .expect("workflow start deserialises")
    }

    pub(super) async fn detail(&self, id: Uuid) -> WorkflowRunDetailResponse {
        reqwest::get(self.run_url(id))
            .await
            .expect("request workflow detail")
            .error_for_status()
            .expect("workflow detail succeeds")
            .json()
            .await
            .expect("workflow detail deserialises")
    }

    pub(super) async fn cancel(&self, id: Uuid) -> WorkflowRun {
        reqwest::Client::new()
            .post(format!("{}/cancel", self.run_url(id)))
            .send()
            .await
            .expect("request workflow cancellation")
            .error_for_status()
            .expect("workflow cancellation succeeds")
            .json()
            .await
            .expect("workflow cancellation deserialises")
    }
}

impl Drop for WorkflowTestApi {
    fn drop(&mut self) {
        self.server.abort();
    }
}

pub(super) async fn wait_for_terminal(state: &AppState, id: Uuid) {
    tokio::time::timeout(std::time::Duration::from_secs(45), async {
        loop {
            let run = state
                .storage
                .get_workflow_run(id)
                .await
                .expect("run")
                .expect("present");
            if run.state != "running" {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("terminal run");
}

pub(super) async fn wait_for_open_worker_round(storage: &SqliteStorage) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let sessions = storage
                .list_sessions_by_agent_id(BARE_WORKFLOW_AGENT_ID)
                .await
                .expect("worker sessions");
            for session in sessions {
                for thread in storage
                    .list_by_session(session.id)
                    .await
                    .expect("worker threads")
                {
                    for turn in storage
                        .list_turns_by_thread(thread.id)
                        .await
                        .expect("worker turns")
                    {
                        if !storage
                            .list_provider_rounds_by_turn(turn.id)
                            .await
                            .expect("provider rounds")
                            .is_empty()
                        {
                            return;
                        }
                    }
                }
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("open worker provider round");
}

/// The fixture behind the worker-call-record tests: one run, one host
/// loop, and a provider scripted with whatever the case needs.
pub(super) async fn worker_call_record_fixture(
    provider: Arc<ScriptedRecordingProvider>,
) -> (Arc<SqliteStorage>, AppState, WorkflowRunRecord) {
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
        provider as Arc<dyn swage_provider::LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (storage, state, run)
}

pub(super) fn worker_call_request(prompt: &str) -> AgentCallRequest {
    AgentCallRequest {
        agent: Some("default".into()),
        tools: Some(vec!["file_read".into()]),
        effort: Some(swage_protocol::client::settings::Effort::Low),
        ..swage_workflow::fixtures::agent_call_request(prompt.into())
    }
}

pub(super) fn spawn_worker_call_host(
    state: AppState,
    run: &WorkflowRunRecord,
) -> (
    mpsc::UnboundedSender<HostCommand>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let task = tokio::spawn(run_host_commands(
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
        Arc::new(AtomicU64::new(0)),
        Arc::new(Mutex::new(std::collections::HashMap::new())),
        CancellationToken::new(),
        PARK_TIMER_THRESHOLD_MS,
        rx,
    ));
    (tx, task)
}

pub(super) async fn send_worker_call(
    tx: &mpsc::UnboundedSender<HostCommand>,
    request: AgentCallRequest,
    resolved_working_directory: Option<ResolvedWorkerPlacement>,
) -> Result<AgentCallResult, WorkflowHostError> {
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::Agent {
        request,
        resolved_working_directory,
        cancellation: CancellationToken::new(),
        reply,
    })
    .expect("send agent call");
    receive.await.expect("agent reply")
}

pub(super) fn attempt_on_turn(
    turn_id: Uuid,
) -> swage_protocol::client::workflow::WorkflowAttemptResolution {
    swage_protocol::client::workflow::WorkflowAttemptResolution {
        model: Some("scripted-model".into()),
        effort: None,
        session_id: None,
        thread_id: None,
        turn_id: Some(turn_id),
    }
}

/// Open an attempt for `cause` and resolve it on `turn_id`, as the run and
/// the turn do between them.
pub(super) async fn dispatch_attempt(
    storage: &dyn Storage,
    entry_id: Uuid,
    cause: swage_protocol::client::workflow::WorkflowAttemptCause,
    turn_id: Uuid,
) {
    open_agent_call_attempt(storage, entry_id, cause)
        .await
        .expect("open attempt");
    resolve_agent_call_attempt(
        storage,
        entry_id,
        serde_json::to_value(attempt_on_turn(turn_id)).expect("attempt"),
    )
    .await
    .expect("resolve attempt");
}

pub(super) fn only_agent_call(
    detail: &WorkflowRunDetailResponse,
) -> &swage_protocol::client::workflow::WorkflowAgentCallDetail {
    detail
        .journal
        .iter()
        .find_map(|entry| entry.agent_call.as_ref())
        .expect("the run detail carries an agent call")
}

/// Opens the provider round and then blocks on a gate the test holds, so
/// the worker is demonstrably mid-round — a request went out and no
/// answer can arrive — when the run is cancelled underneath it.
pub(super) struct GatedRoundProvider {
    pub(super) round_opened: Arc<Notify>,
    pub(super) release: Arc<Notify>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for GatedRoundProvider {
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
        Box::pin(futures::stream::once(async move {
            release.notified().await;
            swage_core::StreamChunk::Done {
                finish_reason: None,
            }
        }))
    }
}
