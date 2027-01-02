//! Fixtures the tests of more than one workflow module share.
//!
//! A fixture that only one module's tests use lives in that module's
//! `tests.rs`; it moves here when a second module's tests need it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use axum::extract::State;
use serde_json::Value;
use swage_protocol::client::workflow::{
    AnswerWorkflowRunHoldRequest, StartInlineWorkflowRunRequest, WorkflowBudget, WorkflowRun,
    WorkflowRunDetailResponse, WorkflowRunTerminalAccount,
};
use swage_storage::{
    NewWorkflowJournalIntent, NewWorkflowRun, NewWorkspaceAttachment, ProviderRoundStore,
    SessionStore, SqliteStorage, Storage, ThreadStore, TopicStore, TurnState, TurnStore,
    WorkflowJournalRecord, WorkflowRunRecord, WorkflowStore, WorkspaceAttachmentStore,
};
use swage_workflow::{
    AgentCallRequest, AgentCallResult, ResolvedWorkerPlacement, RunEventPost, WorkflowHostError,
};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::agent_call::BARE_WORKFLOW_AGENT_ID;
use super::command_loop::{PARK_TIMER_THRESHOLD_MS, run_host_commands};
use super::hold::answer_run_hold;
use super::host::HostCommand;
use super::journal::{open_agent_call_attempt, resolve_agent_call_attempt};
use super::resolution::CARRIED_WORKFLOW_ID_DOMAIN;
use super::run_event::RunEventSource;
use super::start::{source_hash, start_inline_run};

use crate::error::{Json, Path};
use crate::state::AppState;

/// Create a committed local repository for worktree and placement tests.
pub(super) fn seed_git_repo(repo: &std::path::Path) {
    std::fs::create_dir(repo).expect("create repository");
    for args in [
        &["init"][..],
        &["config", "user.email", "test@example.invalid"][..],
        &["config", "user.name", "Test"][..],
    ] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .status()
                .expect("configure repository")
                .success()
        );
    }
    std::fs::write(repo.join("seed"), "seed").expect("write seed");
    for args in [&["add", "seed"][..], &["commit", "-m", "seed"][..]] {
        assert!(
            std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .status()
                .expect("commit seed")
                .success()
        );
    }
}

/// The research sweep as the shipped research skill carries it.
pub(super) fn research_sweep_source() -> &'static str {
    crate::shipped_skills::workflow_files("research")
        .find(|file| file.path.ends_with("/research-sweep.js"))
        .expect("embedded research sweep")
        .contents
}

/// The carried workflow's per-topic identity, as listing assigns it.
pub(super) fn research_sweep_id(topic_id: Uuid) -> Uuid {
    crate::synthetic_id::synthetic_id(
        CARRIED_WORKFLOW_ID_DOMAIN,
        topic_id,
        "shipped:research/research-sweep",
    )
}

pub(super) fn workflow_test_state() -> (AppState, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        workflow_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (state, storage)
}

pub(super) async fn grant_workspace(
    storage: &SqliteStorage,
    topic_id: Uuid,
    path: &std::path::Path,
) -> Uuid {
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id,
            label: "test workspace".into(),
            path: path.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .expect("grant test workspace")
        .id
}

#[derive(Default)]
pub(super) struct PlacementWritingProvider {
    pub(super) calls: std::sync::Mutex<std::collections::HashMap<&'static str, u32>>,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for PlacementWritingProvider {
    fn model_id(&self) -> &str {
        "placement-writer"
    }
    async fn complete(
        &self,
        _: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        unimplemented!()
    }
    async fn complete_with_tools(
        &self,
        _: swage_core::ToolCompletionRequest,
    ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
        unimplemented!()
    }
    fn stream(
        &self,
        request: swage_core::CompletionRequest,
    ) -> std::pin::Pin<Box<dyn futures::Stream<Item = swage_core::StreamChunk> + Send>> {
        let text = request
            .messages
            .iter()
            .map(swage_core::ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n");
        if text.contains("leave worktree unchanged") {
            return Box::pin(futures::stream::iter(scripted_text_output("unchanged")));
        }
        let file = if text.contains("retained marker") {
            "retained-marker"
        } else if text.contains("first-marker") {
            "first-marker"
        } else {
            "second-marker"
        };
        let mut calls = self.calls.lock().expect("placement calls");
        let count = calls.entry(file).or_default();
        *count += 1;
        if *count > 1 {
            return Box::pin(futures::stream::iter(scripted_text_output("written")));
        }
        Box::pin(futures::stream::iter(vec![
            swage_core::StreamChunk::ToolUse {
                call_id: format!("write-{file}"),
                name: "placement_write".into(),
                arguments: serde_json::json!({"file": file}),
            },
            swage_core::StreamChunk::Done {
                finish_reason: None,
            },
        ]))
    }
}

#[derive(Default)]
pub(super) struct PlacementWriteTool {
    pub(super) writes: std::sync::Mutex<Vec<(String, std::path::PathBuf)>>,
}

#[async_trait::async_trait]
impl crate::tool::Tool for PlacementWriteTool {
    fn name(&self) -> &str {
        "placement_write"
    }
    fn description(&self) -> &str {
        "Write a marker in the worker's working directory"
    }
    fn parameters(&self) -> Value {
        serde_json::json!({"type":"object","properties":{"file":{"type":"string"}},"required":["file"]})
    }
    async fn execute(
        &self,
        arguments: Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        let file =
            arguments["file"]
                .as_str()
                .ok_or_else(|| swage_core::ToolError::InvalidParameters {
                    name: self.name().into(),
                    message: "file is required".into(),
                })?;
        std::fs::write(ctx.working_directory().join(file), file).map_err(|error| {
            swage_core::ToolError::ExecutionFailed {
                name: self.name().into(),
                message: error.to_string(),
            }
        })?;
        self.writes
            .lock()
            .expect("placement writes")
            .push((file.to_string(), ctx.working_directory().to_path_buf()));
        Ok(serde_json::json!({"written": file}))
    }
}

/// Serves scripted gate verdicts through `complete` and counts calls, so
/// tests can assert a replayed gate never re-consults the model.
pub(super) struct ScriptedGateProvider {
    pub(super) replies: std::sync::Mutex<std::collections::VecDeque<&'static str>>,
    pub(super) calls: AtomicUsize,
}

#[async_trait::async_trait]
impl swage_provider::LlmProvider for ScriptedGateProvider {
    fn model_id(&self) -> &str {
        "gate-model"
    }

    async fn complete(
        &self,
        _request: swage_core::CompletionRequest,
    ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let content = self
            .replies
            .lock()
            .expect("replies")
            .pop_front()
            .expect("scripted gate reply");
        Ok(swage_core::CompletionResponse {
            content: content.into(),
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

pub(super) async fn event_gate_fixture<P: swage_provider::LlmProvider + 'static>(
    provider: Arc<P>,
) -> (
    Arc<SqliteStorage>,
    AppState,
    swage_storage::WorkflowRunRecord,
) {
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
        provider,
        workflow_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (storage, state, run)
}

pub(super) fn workflow_thread_exists(run_id: Uuid) -> bool {
    let expected: String = format!("workflow-{run_id}").chars().take(15).collect();
    std::fs::read_dir("/proc/self/task")
        .expect("read process tasks")
        .filter_map(Result::ok)
        .any(|task| {
            std::fs::read_to_string(task.path().join("comm"))
                .is_ok_and(|name| name.trim() == expected)
        })
}

pub(super) const HOLD_SCRIPT: &str = r#"
    const decision = await hold({
        content: "Ship the release?",
        verdicts: ["ship", "hold"],
    });
    return { verdict: decision.verdict, by: decision.answered_by.agent_id };
"#;

/// A run parked on a decision, with its engine torn down and the
/// decision waiting in the answering queue.
pub(super) async fn parked_on_a_hold(
    state: &AppState,
    topic_id: Uuid,
    storage: &Arc<SqliteStorage>,
) -> (WorkflowRun, Uuid) {
    let Json(started) = start_inline_run(
        State(state.clone()),
        Path(topic_id),
        Json(StartInlineWorkflowRunRequest {
            source: HOLD_SCRIPT.into(),
            args: Value::Null,
            budget: None,
        }),
    )
    .await
    .expect("start held run");
    wait_for_run_state(storage, started.id, "parked").await;
    wait_for_active_workflow_run_release(state, started.id).await;
    let hold_id = wait_for_open_hold(storage, started.id).await;
    (started, hold_id)
}

pub(super) async fn workflow_thread_exit(run_id: Uuid) {
    while workflow_thread_exists(run_id) {
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

pub(super) async fn active_workflow_run_release(state: &AppState, run_id: Uuid) {
    while state
        .active_workflow_runs
        .lock()
        .await
        .contains_key(&run_id)
    {
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

pub(super) async fn wait_for_workflow_thread_exit(run_id: Uuid) {
    tokio::time::timeout(
        std::time::Duration::from_millis(250),
        workflow_thread_exit(run_id),
    )
    .await
    .unwrap_or_else(|_| panic!("workflow thread for run {run_id} remained alive"));
}

pub(super) async fn wait_for_active_workflow_run_release(state: &AppState, run_id: Uuid) {
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        active_workflow_run_release(state, run_id),
    )
    .await
    .unwrap_or_else(|_| panic!("active workflow registration for run {run_id} remained installed"));
}

pub(super) fn spawn_event_loop(
    state: AppState,
    run_id: Uuid,
    topic_id: Uuid,
    replay: Vec<WorkflowJournalRecord>,
) -> (
    mpsc::UnboundedSender<HostCommand>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, host) = queued_event_loop(state, run_id, topic_id, replay);
    (tx, tokio::spawn(host))
}

pub(super) fn queued_event_loop(
    state: AppState,
    run_id: Uuid,
    topic_id: Uuid,
    replay: Vec<WorkflowJournalRecord>,
) -> (
    mpsc::UnboundedSender<HostCommand>,
    impl std::future::Future<Output = ()> + Send + 'static,
) {
    let (tx, rx) = mpsc::unbounded_channel();
    let host = run_host_commands(
        state,
        run_id,
        topic_id,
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
    );
    (tx, host)
}

pub(super) async fn send_post_event(
    tx: &mpsc::UnboundedSender<HostCommand>,
    kind: &str,
    payload: Value,
) -> Result<Value, String> {
    let (reply, receive) = oneshot::channel();
    tx.send(HostCommand::PostEvent {
        event: RunEventPost {
            kind: kind.into(),
            payload,
        },
        reply,
    })
    .expect("post event");
    receive.await.expect("post reply")
}

pub(super) async fn wait_for_open_hold(storage: &Arc<SqliteStorage>, run_id: Uuid) -> Uuid {
    crate::test_support::observe_until(async || {
        storage
            .list_workflow_run_holds(run_id)
            .await
            .expect("list holds")
            .first()
            .map(|hold| hold.id)
    })
    .await
    .expect("the hold is opened")
}

pub(super) async fn answer_open_hold(state: &AppState, hold_id: Uuid) {
    Box::pin(answer_run_hold(
        state,
        AnswerWorkflowRunHoldRequest {
            hold_id,
            verdict: "ship".into(),
            note: None,
        },
        None,
        RunEventSource {
            surface: "operator",
            agent_id: None,
            session_id: None,
            turn_id: None,
        },
    ))
    .await
    .expect("answer the open hold");
}

pub(super) fn fallback_test_config() -> swage_config::ResolvedConfig {
    let mut config = workflow_test_config();
    config.providers.entries.insert(
        "primary-route".into(),
        swage_config::ProviderEndpointConfig {
            worker_staleness_threshold_ms: Some(111),
            ..Default::default()
        },
    );
    config.providers.entries.insert(
        "fallback-route".into(),
        swage_config::ProviderEndpointConfig {
            worker_staleness_threshold_ms: Some(222),
            ..Default::default()
        },
    );
    config.models.default = "pinned".into();
    config.models.entries.insert(
        "pinned".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "primary-route".into(),
            model_id: "pinned-wire".into(),
            ..Default::default()
        },
    );
    config.models.entries.insert(
        "fallback".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "fallback-route".into(),
            model_id: "fallback-wire".into(),
            ..Default::default()
        },
    );
    config
}

pub(super) async fn fallback_test_state(
    outputs: Vec<Vec<swage_core::StreamChunk>>,
) -> (
    AppState,
    Arc<SqliteStorage>,
    Arc<ScriptedRecordingProvider>,
    Uuid,
) {
    fallback_test_state_with_tools(outputs, vec![]).await
}

pub(super) async fn fallback_test_state_with_tools(
    outputs: Vec<Vec<swage_core::StreamChunk>>,
    tools: Vec<Arc<dyn crate::tool::Tool>>,
) -> (
    AppState,
    Arc<SqliteStorage>,
    Arc<ScriptedRecordingProvider>,
    Uuid,
) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("topic");
    let mut config = fallback_test_config();
    config.runtime.tools.permissions.allow =
        tools.iter().map(|tool| tool.name().to_string()).collect();
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(outputs.into()),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(tools),
        None,
    );
    (state, storage, provider, topic.id)
}

/// How often a wait below reads the state it is waiting for. Each read takes
/// the store's lock, so a wait that read without pausing would compete with
/// the run it waits on for every query that run makes.
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(5);

pub(super) async fn wait_for_provider_requests(
    provider: &ScriptedRecordingProvider,
    expected: usize,
) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if provider.requests.lock().expect("requests").len() >= expected {
                return;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .expect("provider request");
}

pub(super) async fn wait_for_worker_turn_cancelled(storage: &SqliteStorage) {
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
                        match turn.state {
                            TurnState::Cancelled => return,
                            TurnState::Interrupted | TurnState::Completed | TurnState::Failed => {
                                panic!("cancelled worker turn ended {:?}", turn.state)
                            }
                            _ => {}
                        }
                    }
                }
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .expect("worker turn becomes cancelled");
}

pub(super) async fn terminal_account_of(
    storage: &SqliteStorage,
    run_id: Uuid,
) -> WorkflowRunTerminalAccount {
    let record = storage
        .get_workflow_run(run_id)
        .await
        .expect("run")
        .expect("present");
    let account = record
        .terminal_account
        .unwrap_or_else(|| panic!("run {run_id} recorded no terminal account"));
    serde_json::from_value(account).expect("terminal account matches the recorded contract")
}

pub(super) fn scripted_state(
    storage: &Arc<SqliteStorage>,
    outputs: Vec<Vec<swage_core::StreamChunk>>,
) -> (AppState, Arc<ScriptedRecordingProvider>) {
    let provider = Arc::new(ScriptedRecordingProvider {
        outputs: std::sync::Mutex::new(std::collections::VecDeque::from(outputs)),
        requests: std::sync::Mutex::new(Vec::new()),
    });
    let state = AppState::for_test(
        Arc::clone(storage) as Arc<dyn Storage>,
        Arc::clone(storage) as Arc<dyn TopicStore>,
        Arc::clone(&provider) as Arc<dyn swage_provider::LlmProvider>,
        workflow_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (state, provider)
}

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
        swage_core::StreamChunk::Usage(swage_core::TokenUsage::new(input_tokens, output_tokens)),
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
    let deadline = tokio::time::Instant::now() + crate::test_support::HANG_BOUND;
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
        assert!(
            tokio::time::Instant::now() < deadline,
            "run {run_id} stayed {} instead of reaching one of {expected:?}",
            run.state
        );
        tokio::time::sleep(POLL_INTERVAL).await;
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

/// Request the Workspace preset and sandbox isolation with no call
/// approvals. The harness skips enforcement unless the test opts in,
/// as described by [`crate::fixtures::sandboxed_config_with_approvals`].
pub(super) fn workflow_test_config() -> swage_config::ResolvedConfig {
    crate::fixtures::sandboxed_config_with_approvals(vec![])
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
    /// One client for every request the test makes: building one loads the
    /// platform's certificate store, which a polling loop must not repeat.
    client: reqwest::Client,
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
        Self {
            address,
            server,
            client: reqwest::Client::new(),
        }
    }

    pub(super) fn run_url(&self, id: Uuid) -> String {
        format!("http://{}/api/workflow-runs/{id}", self.address)
    }

    pub(super) async fn start_inline(
        &self,
        topic: Uuid,
        request: StartInlineWorkflowRunRequest,
    ) -> WorkflowRun {
        self.client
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
        self.client
            .get(self.run_url(id))
            .send()
            .await
            .expect("request workflow detail")
            .error_for_status()
            .expect("workflow detail succeeds")
            .json()
            .await
            .expect("workflow detail deserialises")
    }

    pub(super) async fn cancel(&self, id: Uuid) -> WorkflowRun {
        self.client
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

    /// The run's holds once it has raised `count` of them; panics if it has
    /// not within ten seconds.
    pub(super) async fn wait_for_holds(
        &self,
        id: Uuid,
        count: usize,
    ) -> Vec<swage_protocol::client::workflow::WorkflowRunHold> {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let holds = self.detail(id).await.holds;
                if holds.len() == count {
                    return holds;
                }
                tokio::time::sleep(POLL_INTERVAL).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("run {id} did not raise {count} holds"))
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
            tokio::time::sleep(POLL_INTERVAL).await;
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
            tokio::time::sleep(POLL_INTERVAL).await;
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
        workflow_test_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    (storage, state, run)
}

pub(super) fn worker_call_request(prompt: &str) -> AgentCallRequest {
    AgentCallRequest {
        agent: Some("gateway".into()),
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
        Arc::default(),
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

/// A worker turn standing in for one attempt of a call: its own session,
/// thread, and turn, so the provider rounds hang off a real row.
pub(super) async fn worker_turn(storage: &SqliteStorage, topic_id: Uuid, input: &str) -> Uuid {
    let session = storage
        .create_session(swage_storage::NewSession {
            agent_id: BARE_WORKFLOW_AGENT_ID.into(),
            metadata: Some(serde_json::json!({})),
            ..swage_storage::fixtures::new_session(topic_id)
        })
        .await
        .expect("worker session");
    let thread = swage_storage::store::ThreadStore::create(
        storage,
        swage_storage::NewThread {
            session_id: session.id,
            agent_id: BARE_WORKFLOW_AGENT_ID.into(),
        },
    )
    .await
    .expect("worker thread");
    storage
        .create_turn(swage_storage::NewTurn {
            thread_id: thread.id,
            agent_id: BARE_WORKFLOW_AGENT_ID.into(),
            state: TurnState::Processing,
            user_input: Some(input.into()),
            parent_turn_id: None,
        })
        .await
        .expect("worker turn")
        .id
}

/// Open an attempt for `cause` and resolve it on `turn_id`, as the run and
/// the turn do between them.
pub(super) async fn dispatch_attempt(
    storage: &dyn Storage,
    entry_id: Uuid,
    cause: swage_protocol::client::workflow::WorkflowAttemptCause,
    turn_id: Uuid,
) {
    open_agent_call_attempt(storage, entry_id, cause, None)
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

/// Requests a capture endpoint received, as the JSON bodies sent to it.
pub(super) type CapturedBodies = Arc<std::sync::Mutex<Vec<Value>>>;

/// The provider-facing model ids of the requests an endpoint received.
pub(super) fn served_models(bodies: &CapturedBodies) -> Vec<String> {
    bodies
        .lock()
        .expect("captured bodies")
        .iter()
        .filter_map(|body| body["model"].as_str().map(str::to_owned))
        .collect()
}

/// How a person takes a conversation's model away from where it came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Withdrawal {
    /// It stays offered.
    None,
    /// It is switched off.
    SwitchedOff,
    /// Its key is pointed at a different model.
    Reassigned,
    /// It and every other model its catalogue offers are switched off.
    EverythingSwitchedOff,
}

impl Withdrawal {
    /// What a refusal says of a model withdrawn this way.
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::None => "offered",
            Self::SwitchedOff | Self::EverythingSwitchedOff => "switched off",
            Self::Reassigned => "different model",
        }
    }
}

/// A conversation that is a delegated child on a model another agent's
/// catalogue handed it, where that agent's catalogue and the child's own
/// both hold a model under the same key, `shared`, each served by a
/// provider of the same id at an endpoint of its own; and an installation
/// Default served at a third. Each endpoint records what reaches it and
/// refuses it, so a test reads which catalogue served a choice.
///
/// - `root`'s catalogue: `shared` (sent as `root-shared-wire`) and the
///   handed model `handed` (sent as `handed-wire`).
/// - the child's own catalogue: `shared` (sent as `child-shared-wire`).
/// - the installation: the Default `install-default` (sent as
///   `default-wire`).
pub(super) struct SharedKeyCatalogues {
    pub(super) state: AppState,
    pub(super) storage: Arc<SqliteStorage>,
    pub(super) topic_id: Uuid,
    pub(super) child: swage_storage::Session,
    pub(super) root_endpoint: CapturedBodies,
    pub(super) child_endpoint: CapturedBodies,
    pub(super) default_endpoint: CapturedBodies,
    root_url: String,
    child_url: String,
}

impl SharedKeyCatalogues {
    /// The catalogues, with every endpoint refusing what reaches it.
    pub(super) async fn new() -> Self {
        Self::with_endpoints(false).await
    }

    /// The catalogues, with every endpoint answering what reaches it.
    pub(super) async fn answering() -> Self {
        Self::with_endpoints(true).await
    }

    async fn with_endpoints(answering: bool) -> Self {
        let storage = Arc::new(SqliteStorage::in_memory().expect("storage"));
        let topic = storage.general_scope().await.expect("topic");
        let route = "/v1/chat/completions";
        let endpoint = async || {
            if answering {
                crate::test_support::spawn_answering_capture_endpoint(route).await
            } else {
                crate::test_support::spawn_rejecting_capture_endpoint(route).await
            }
        };
        let (root_url, root_endpoint) = endpoint().await;
        let (child_url, child_endpoint) = endpoint().await;
        let (default_url, default_endpoint) = endpoint().await;
        let mut config = workflow_test_config();
        config.providers.entries.insert(
            "install".into(),
            swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::OpenAi,
                base_url: Some(default_url),
                ..Default::default()
            },
        );
        config.models.entries.insert(
            "install-default".into(),
            swage_config::ModelEndpointConfig {
                provider_id: "install".into(),
                model_id: "default-wire".into(),
                ..Default::default()
            },
        );
        config.models.default = "install-default".into();
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            crate::test_support::with_mock_provider_entries(config),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        let child = storage
            .create_session_with_runtime(
                swage_storage::fixtures::new_session(topic.id),
                swage_storage::SessionRuntime {
                    delegated_selection: Some(swage_storage::DelegatedSelection {
                        model_key: "handed".into(),
                        model_id: "handed-wire".into(),
                        model: Some(Box::new(swage_config::ModelEndpointConfig {
                            provider_id: "own".into(),
                            model_id: "handed-wire".into(),
                            ..Default::default()
                        })),
                        preset: None,
                        effort: None,
                        prompt: None,
                        model_source: Some(swage_storage::DelegatedModelSource::Conversation),
                        provider_scope: Some(swage_storage::ModelProviderScope {
                            topic_id: topic.id,
                            agent_id: "root".into(),
                        }),
                    }),
                    ..Default::default()
                },
            )
            .await
            .expect("child session");
        let catalogues = Self {
            state,
            storage,
            topic_id: topic.id,
            child,
            root_endpoint,
            child_endpoint,
            default_endpoint,
            root_url,
            child_url,
        };
        catalogues.root_layer(Withdrawal::None);
        catalogues.child_layer(Withdrawal::None);
        catalogues
    }

    /// The endpoint behind `root`'s catalogue.
    pub(super) fn root_url(&self) -> &str {
        &self.root_url
    }

    /// Write the child agent's own catalogue, with `shared` as `shared`
    /// says.
    fn child_layer(&self, shared: Withdrawal) {
        let url = &self.child_url;
        let (shared_wire, shared_offered) = match shared {
            Withdrawal::None => ("child-shared-wire", ""),
            Withdrawal::SwitchedOff | Withdrawal::EverythingSwitchedOff => {
                ("child-shared-wire", "offered = false\n")
            }
            Withdrawal::Reassigned => ("replacement-wire", ""),
        };
        let (no_default, others_offered) = if shared == Withdrawal::EverythingSwitchedOff {
            ("[models]\ndefault = \"\"\n\n", "offered = false\n")
        } else {
            ("", "")
        };
        self.agent_layer(
            &self.child.agent_id,
            &format!(
                "{no_default}[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
                 [models.entries.install-default]\nprovider_id = \"install\"\nmodel_id = \"default-wire\"\n{others_offered}\n\
                 [models.entries.shared]\nprovider_id = \"own\"\nmodel_id = \"{shared_wire}\"\n{shared_offered}"
            ),
        );
    }

    /// The person withdraws the child agent's own `shared`, as `withdrawal`
    /// says.
    pub(super) fn withdraw_the_childs_shared_model(&self, withdrawal: Withdrawal) {
        self.child_layer(withdrawal);
    }

    /// A conversation of the child's agent, delegated nothing, that chose
    /// `shared` from its own catalogue.
    pub(super) async fn conversation_on_its_own_shared_model(&self) -> Uuid {
        let session = self
            .storage
            .create_session(swage_storage::fixtures::new_session(self.topic_id))
            .await
            .expect("conversation");
        self.storage
            .set_session_selected_model(session.id, Some("shared".into()))
            .await
            .expect("choose the conversation's model");
        session.id
    }

    /// Write `agent`'s own configuration layer.
    pub(super) fn agent_layer(&self, agent: &str, text: &str) {
        let dir = swage_core::ScopeLocation::General.agent_dir(&self.state.config_root, agent);
        std::fs::create_dir_all(&dir).expect("agent directory");
        std::fs::write(dir.join("config.toml"), text).expect("agent configuration");
    }

    /// Write `root`'s catalogue, with the handed model as `handed` says.
    fn root_layer(&self, handed: Withdrawal) {
        let url = &self.root_url;
        let (handed_wire, handed_offered) = match handed {
            Withdrawal::None => ("handed-wire", ""),
            Withdrawal::SwitchedOff | Withdrawal::EverythingSwitchedOff => {
                ("handed-wire", "offered = false\n")
            }
            Withdrawal::Reassigned => ("replacement-wire", ""),
        };
        let (no_default, others_offered) = if handed == Withdrawal::EverythingSwitchedOff {
            ("[models]\ndefault = \"\"\n\n", "offered = false\n")
        } else {
            ("", "")
        };
        self.agent_layer(
            "root",
            &format!(
                "{no_default}[providers.entries.own]\nprotocol = \"openai\"\nbase_url = {url:?}\n\n\
                 [models.entries.shared]\nprovider_id = \"own\"\nmodel_id = \"root-shared-wire\"\n{others_offered}\n\
                 [models.entries.install-default]\nprovider_id = \"install\"\nmodel_id = \"default-wire\"\n{others_offered}\n\
                 [models.entries.handed]\nprovider_id = \"own\"\nmodel_id = \"{handed_wire}\"\n{handed_offered}"
            ),
        );
    }

    /// The person withdraws the handed model where it came from, as
    /// `withdrawal` says.
    pub(super) fn withdraw_handed_model(&self, withdrawal: Withdrawal) {
        self.root_layer(withdrawal);
    }

    /// Start `source` as a workflow of the child conversation and wait for
    /// it to settle.
    pub(super) async fn run_for_child(&self, source: &str) -> Result<Value, String> {
        use super::launcher::{GatewayWorkflowLauncher, WorkflowLauncher};
        GatewayWorkflowLauncher::new(self.state.clone())
            .start_inline(self.child.id, source, Value::Null, None, true)
            .await
    }

    /// The child conversation's latest run.
    pub(super) async fn latest_run(&self) -> WorkflowRunRecord {
        self.storage
            .list_workflow_runs(self.topic_id)
            .await
            .expect("runs")
            .pop()
            .expect("a run")
    }

    /// Assert that only the child's own catalogue served what the run sent.
    pub(super) fn assert_only_the_childs_catalogue_served(&self, case: &str) {
        let served = served_models(&self.child_endpoint);
        assert!(
            !served.is_empty() && served.iter().all(|model| model == "child-shared-wire"),
            "{case}: the child's own `shared` serves it; got {served:?}"
        );
        assert_eq!(
            served_models(&self.root_endpoint),
            Vec::<String>::new(),
            "{case}: nothing reaches the other catalogue's `shared`"
        );
        assert_eq!(
            served_models(&self.default_endpoint),
            Vec::<String>::new(),
            "{case}: nothing reaches the Default"
        );
    }

    /// Assert that no endpoint received anything.
    pub(super) fn assert_nothing_served(&self, case: &str) {
        for (name, bodies) in [
            ("root", &self.root_endpoint),
            ("child", &self.child_endpoint),
            ("default", &self.default_endpoint),
        ] {
            assert_eq!(
                served_models(bodies),
                Vec::<String>::new(),
                "{case}: nothing reaches the {name} endpoint"
            );
        }
    }

    /// Forget what the endpoints have received.
    pub(super) fn clear_endpoints(&self) {
        for bodies in [
            &self.root_endpoint,
            &self.child_endpoint,
            &self.default_endpoint,
        ] {
            bodies.lock().expect("captured bodies").clear();
        }
    }
}

/// Ask the specialist on a running board as the person using the page.
pub(super) async fn ask_specialist(state: &AppState, run: Uuid) {
    ask_specialist_for(state, run, "Compare print days").await;
}

/// The same for a task of the test's own. Gives back the request's post.
pub(super) async fn ask_specialist_for(state: &AppState, run: Uuid, task: &str) -> Uuid {
    use super::board::{BoardAccess, BoardCaller};
    use swage_protocol::client::workflow::board::{
        BoardDestination, BoardPostRequest, BoardRole, BoardTarget,
    };
    let access = BoardAccess::resolve(state.storage.as_ref(), run, BoardCaller::Operator)
        .await
        .unwrap();
    let specialist = access
        .directory()
        .members
        .iter()
        .find(|member| matches!(member.role, BoardRole::Specialist))
        .unwrap();
    access
        .send(
            state,
            BoardPostRequest {
                request_id: Uuid::new_v4(),
                destination: BoardDestination::Open {
                    title: "Print days".into(),
                },
                body: "Which day?".into(),
                addressed: vec![BoardTarget::Specialist {
                    member_id: specialist.id,
                    task: task.into(),
                }],
                answers: None,
                reply_to: None,
            },
            vec![],
        )
        .await
        .unwrap()
        .post
        .id
}
