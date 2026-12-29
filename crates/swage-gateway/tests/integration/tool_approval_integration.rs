//! Integration tests for tool approval controls.
//!
//! These tests verify interactions between multiple tasks' outputs — behaviour
//! that emerges only when the full stack is wired together.
//!
//! ## What these tests prove
//!
//! | Test | Journey / Proof | Spans tasks |
//! |------|----------------|-------------|
//! | `tool_approval_approve_continues_turn` | Config approval → WS lifecycle → tool executes | config + permission + dispatch + agent gate + events + WS [ServerEvent, ClientEvent] + storage |
//! | `tool_approval_reject_delivers_feedback` | Rejection delivers feedback, turn continues | permission + agent gate + events + WS events |
//! | `tool_approval_timeout_reject_policy` | Timeout fires → reject policy → agent continues | config + agent gate timeout handling + events |
//! | `tool_approval_timeout_interrupt_policy` | Timeout fires → interrupt policy → turn fails | config + agent gate + TurnState |
//! | `pending_approval_survives_reconnect` | Persistence & re-emission on reconnect | storage + WS reconnect |

#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite;
use tower::ServiceExt;

use swage_config::ResolvedConfig;
use swage_core::{
    CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_gateway::{server::build_router, state::AppState};
use swage_provider::LlmProvider;
use swage_storage::{
    SqliteStorage,
    store::{
        ApprovalStore, AuditStore, ScheduleStore, SessionStore, ThreadStore, ToolCallStore,
        TopicStore, TurnStore, WorkspaceAttachmentStore,
    },
};

use crate::support::{
    ProcessEnvGuard, WsStream, live_http_json, start_live_server, ws_recv_lenient,
};

const WEBSOCKET_EVENT_DEADLINE: Duration = Duration::from_secs(120);

struct SwageHomeGuard {
    _env_guard: ProcessEnvGuard,
    _temp_dir: tempfile::TempDir,
}

impl SwageHomeGuard {
    fn isolate() -> Self {
        let temp_dir = tempfile::TempDir::new().unwrap();
        let mut env_guard = ProcessEnvGuard::new();
        env_guard.set_swage_home(temp_dir.path());
        Self {
            _env_guard: env_guard,
            _temp_dir: temp_dir,
        }
    }
}

// Mock tool for approval testing
struct WriteFileTool;

#[async_trait]
impl swage_tool::tool::Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "Writes content to a file (mock for approval testing)."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" }
            },
            "required": ["path", "content"]
        })
    }

    async fn execute(
        &self,
        params: Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        Ok(params)
    }
}

// ---------------------------------------------------------------------------
// Mock provider — streams tool calls and text responses
// ---------------------------------------------------------------------------

struct MockProvider {
    rounds: std::sync::Mutex<Vec<Vec<StreamChunk>>>,
    /// What a plain completion answers — the judge's verdict in the tests
    /// that configure a judge; the streaming turns never use it.
    completion_reply: Option<&'static str>,
    completion_requests: Arc<std::sync::Mutex<Vec<CompletionRequest>>>,
}

impl MockProvider {
    fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            rounds: std::sync::Mutex::new(rounds),
            completion_reply: None,
            completion_requests: Arc::default(),
        }
    }

    fn with_completion_reply(rounds: Vec<Vec<StreamChunk>>, reply: &'static str) -> Self {
        Self {
            rounds: std::sync::Mutex::new(rounds),
            completion_reply: Some(reply),
            completion_requests: Arc::default(),
        }
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    fn model_id(&self) -> &str {
        "mock-model"
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.completion_requests.lock().unwrap().push(request);
        let Some(reply) = self.completion_reply else {
            unimplemented!("not used in streaming tests")
        };
        Ok(CompletionResponse {
            content: reply.to_owned(),
            usage: Some(swage_core::TokenUsage::new(1, 1)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("not used in streaming tests")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let mut rounds = self.rounds.lock().unwrap();
        let chunks = if rounds.is_empty() {
            vec![StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            }]
        } else {
            rounds.remove(0)
        };
        Box::pin(futures::stream::iter(chunks))
    }
}

// ---------------------------------------------------------------------------
// Test helpers
// ---------------------------------------------------------------------------

async fn start_test_server_with_config(
    provider: impl LlmProvider + 'static,
    config: ResolvedConfig,
) -> (Router, SocketAddr, Arc<SqliteStorage>) {
    start_test_server_with_tools(
        provider,
        config,
        vec![Arc::new(WriteFileTool) as Arc<dyn swage_tool::tool::Tool>],
    )
    .await
}

async fn start_test_server_with_tools(
    provider: impl LlmProvider + 'static,
    config: ResolvedConfig,
    tools: Vec<Arc<dyn swage_tool::tool::Tool>>,
) -> (Router, SocketAddr, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(tools),
        None,
    );
    let router = build_router(state);

    let (addr, _server) = start_live_server(router.clone()).await;

    (router, addr, storage)
}

/// Like `start_test_server_with_tools`, but serving from `data_root`, so a test
/// can place gateway-owned files there before the gateway reads them.
async fn start_test_server_with_tools_at(
    provider: impl LlmProvider + 'static,
    config: ResolvedConfig,
    tools: Vec<Arc<dyn swage_tool::tool::Tool>>,
    data_root: &std::path::Path,
) -> (Router, SocketAddr, Arc<SqliteStorage>) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(tools),
        None,
        data_root.to_path_buf(),
    );
    let router = build_router(state);

    let (addr, _server) = start_live_server(router.clone()).await;

    (router, addr, storage)
}

async fn http(router: &Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, body)
}

type WsSink = futures::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tungstenite::Message,
>;

async fn connect_ws(addr: SocketAddr, conversation_id: &str) -> (WsSink, WsStream) {
    let url = format!("ws://{addr}/api/conversations/{conversation_id}/ws");
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .expect("WebSocket connection should succeed");
    ws.split()
}

async fn ws_send(sink: &mut WsSink, payload: Value) {
    sink.send(tungstenite::Message::Text(payload.to_string().into()))
        .await
        .expect("ws send should succeed");
}

async fn ws_collect_events(stream: &mut WsStream, timeout: Duration) -> Vec<Value> {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    while let Ok(Some(event)) = tokio::time::timeout_at(deadline, ws_recv_lenient(stream)).await {
        events.push(event);
    }
    events
}

/// Wait for a specific event type, ignoring others.
async fn ws_wait_for_event(
    stream: &mut WsStream,
    event_type: &str,
    timeout: Duration,
) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::time::timeout_at(deadline, ws_recv_lenient(stream)).await {
            Ok(Some(event)) => {
                if event.get("type").and_then(|t| t.as_str()) == Some(event_type) {
                    return Some(event);
                }
                // Not the event we're waiting for — keep going.
            }
            Ok(None) | Err(_) => return None,
        }
    }
}

/// Build a config with require_approval for a specific tool.
///
/// Configures the tool permission system so the named tool requires human
/// approval before execution, with a specified timeout and policy.
fn config_with_approval(tool_name: &str, timeout_secs: u64, policy: &str) -> ResolvedConfig {
    use swage_config::model::RequireApprovalEntry;
    use swage_core::ApprovalTimeoutPolicy;

    let mut config =
        crate::support::sandboxed_config_with_approvals(vec![RequireApprovalEntry::Simple(
            tool_name.to_string(),
        )]);
    config.runtime.hitl.timeout = Some(timeout_secs);
    config.runtime.hitl.timeout_policy = policy
        .parse::<ApprovalTimeoutPolicy>()
        .expect("invalid timeout policy");
    config
}

/// A config whose `[judge]` names a catalogue entry served by the mock
/// provider, or no judge when `judge_model` is empty.
fn config_with_judge(judge_model: &str) -> ResolvedConfig {
    let mut config = ResolvedConfig::default();
    config.providers.entries.insert(
        "judge-provider".into(),
        swage_config::ProviderEndpointConfig::default(),
    );
    config.models.entries.insert(
        "judge-model".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "judge-provider".into(),
            model_id: "small-judge".into(),
            ..Default::default()
        },
    );
    config.runtime.judge.model = judge_model.to_owned();
    config
}

/// Two rounds: the model reads a file outside its grants (with a reason),
/// then replies with whatever it was told.
fn outside_read_rounds(plan: &std::path::Path) -> Vec<Vec<StreamChunk>> {
    vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "rest-outside".into(),
                name: "file_read".into(),
                arguments: json!({
                    "path": plan,
                    "justification": "the plan the task is about"
                }),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Done".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]
}

/// A plan kept in a folder no session has.
fn plan_outside() -> (tempfile::TempDir, std::path::PathBuf) {
    let folder = tempfile::tempdir().unwrap();
    let plan = folder.path().canonicalize().unwrap().join("plan.md");
    std::fs::write(&plan, "the plan").unwrap();
    (folder, plan)
}

/// An unattended REST turn that made the outside read, and how it settled.
struct UnattendedRead {
    address: SocketAddr,
    storage: Arc<SqliteStorage>,
    status: Option<String>,
    judgements: Vec<Value>,
}

/// Drive an unattended REST turn through the outside read.
async fn unattended_outside_read(provider: MockProvider, config: ResolvedConfig) -> UnattendedRead {
    let (_router, address, storage) = start_test_server_with_tools(
        provider,
        config,
        vec![Arc::new(swage_gateway::tool::file_read::FileReadTool {
            max_output_bytes: 64 * 1024,
        }) as Arc<dyn swage_tool::tool::Tool>],
    )
    .await;
    let (status, conversation) =
        live_http_json(address, reqwest::Method::POST, "/api/conversations", None).await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, submitted) = live_http_json(
        address,
        reqwest::Method::POST,
        "/api/turns",
        Some(json!({
            "conversation_id": conversation["id"],
            "thread_id": null,
            "message": "Read the plan",
            "output_schema": null
        })),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let turn_id = submitted["turn_id"].as_str().expect("turn id").to_owned();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (_, turn) = live_http_json(
                address,
                reqwest::Method::GET,
                &format!("/api/turns/{turn_id}"),
                None,
            )
            .await;
            if turn["state"] == "completed" {
                break;
            }
            assert_ne!(turn["state"], "failed", "turn failed: {turn:?}");
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("unattended REST turn completes");
    let calls = storage
        .list_tool_calls_by_turn(turn_id.parse().expect("turn UUID"))
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    let session_id: uuid::Uuid = conversation["id"].as_str().unwrap().parse().unwrap();
    let judgements = storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            session_id: Some(session_id),
            event_kind: Some("request_judged".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    UnattendedRead {
        address,
        storage,
        status: calls[0].status.clone(),
        judgements: judgements.into_iter().map(|event| event.metadata).collect(),
    }
}

/// Journey: an unattended REST turn reaches outside its grants with no judge
/// configured, the default → the call does not run, no judgement is recorded,
/// since no judge made one, and the question waits for the person after the
/// turn has ended. Their yes takes the work up again, and the call runs.
#[tokio::test(flavor = "multi_thread")]
async fn unattended_rest_turn_leaves_an_out_of_grant_location_with_the_person_without_a_judge() {
    let _guard = SwageHomeGuard::isolate();
    let (folder, plan) = plan_outside();
    let read = unattended_outside_read(
        MockProvider::new([outside_read_rounds(&plan), outside_read_rounds(&plan)].concat()),
        config_with_judge(""),
    )
    .await;
    assert_eq!(read.status.as_deref(), Some("waiting"));
    assert!(read.judgements.is_empty(), "{:?}", read.judgements);

    let (_, waiting) =
        live_http_json(read.address, reqwest::Method::GET, "/api/approvals", None).await;
    let [question] = waiting["approvals"].as_array().unwrap().as_slice() else {
        panic!("one question waits: {waiting}");
    };
    assert!(
        question["prompt"]
            .as_str()
            .unwrap()
            .contains(folder.path().canonicalize().unwrap().to_str().unwrap()),
        "{question}"
    );
    let (status, answered) = live_http_json(
        read.address,
        reqwest::Method::POST,
        &format!("/api/approvals/{}", question["id"].as_str().unwrap()),
        Some(json!({"decision": "approved", "scope": "once"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answered}");

    let session_id = read.storage.list_approvals().await.unwrap()[0]
        .session_id
        .unwrap();
    let thread = read.storage.list_by_session(session_id).await.unwrap()[0].id;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            for turn in read.storage.list_turns_by_thread(thread).await.unwrap() {
                let calls = read.storage.list_tool_calls_by_turn(turn.id).await.unwrap();
                if calls
                    .iter()
                    .any(|call| call.status.as_deref() == Some("success"))
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the work is taken up again and the call runs");
    assert!(read.storage.list_all_pending().await.unwrap().is_empty());
}

/// Journey: the same turn with a judge configured whose verdict is a yes →
/// the call runs once, and the judgement names the judge and its reason.
#[tokio::test(flavor = "multi_thread")]
async fn unattended_rest_turn_runs_an_out_of_grant_location_the_judge_allowed() {
    let _guard = SwageHomeGuard::isolate();
    let (_folder, plan) = plan_outside();
    let UnattendedRead {
        status,
        judgements,
        storage,
        ..
    } = unattended_outside_read(
        MockProvider::with_completion_reply(
            outside_read_rounds(&plan),
            r#"{"decision": "allow", "reason": "the task names this plan"}"#,
        ),
        config_with_judge("judge-model"),
    )
    .await;
    assert_eq!(status.as_deref(), Some("success"));
    assert!(storage.list_approvals().await.unwrap().is_empty());
    let [judgement] = judgements.as_slice() else {
        panic!("one judgement recorded: {judgements:?}");
    };
    assert_eq!(judgement["verdict"], "allowed");
    assert_eq!(judgement["judge"], "judge-model");
    assert_eq!(judgement["reason"], "the task names this plan");
}

// ---------------------------------------------------------------------------
// Tests — each proves a end-to-end journey through approval routing and storage
// ---------------------------------------------------------------------------

/// One round in which the model writes the report, and one in which it says
/// so, whatever it was told.
fn report_rounds() -> Vec<Vec<StreamChunk>> {
    vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "write-report".into(),
                name: "write_file".into(),
                arguments: json!({"path": "report.txt", "content": "unattended"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Done".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]
}

/// How the calls of the schedule's runs ended, in order, once there are
/// `count` of them and no run is under way.
async fn calls_of_runs(
    storage: &SqliteStorage,
    schedule_id: uuid::Uuid,
    count: usize,
) -> Vec<String> {
    use swage_storage::ScheduleRunState;
    let read = async || {
        let mut ended = Vec::new();
        for run in storage.list_schedule_runs(schedule_id).await.unwrap() {
            if matches!(
                run.state,
                ScheduleRunState::Pending | ScheduleRunState::Running
            ) {
                return Vec::new();
            }
            for thread in storage
                .list_by_session(run.session_id.unwrap())
                .await
                .unwrap()
            {
                for turn in storage.list_turns_by_thread(thread.id).await.unwrap() {
                    let calls = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
                    ended.extend(
                        calls
                            .into_iter()
                            .filter_map(|call| Some((turn.created_at, call.status?))),
                    );
                }
            }
        }
        ended.sort();
        ended
    };
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let ended = read().await;
            if ended.len() >= count {
                return ended.into_iter().map(|(_, status)| status).collect();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the runs end")
}

/// Journey: the person has a tool wait for their yes, and an agent makes
/// itself a schedule that calls it → the run does not have the tool. Its
/// question waits with the person, their yes for the schedule takes the work
/// up again, and the next run asks nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_schedule_asks_for_the_tool_its_agent_must_ask_for() {
    let _guard = SwageHomeGuard::isolate();
    let provider = MockProvider::new([report_rounds(), report_rounds(), report_rounds()].concat());
    let config = config_with_approval("write_file", 300, "reject");
    let (_router, address, storage) = start_test_server_with_config(provider, config).await;
    let (_, conversation) =
        live_http_json(address, reqwest::Method::POST, "/api/conversations", None).await;
    let (status, schedule) = live_http_json(
        address,
        reqwest::Method::POST,
        "/api/schedules",
        Some(json!({
            "message": "Write the report",
            "spec": {"kind": "interval", "every": "every 7 days"},
            "session": {"policy": "fresh", "agent_id": conversation["agent_id"]},
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{schedule}");
    let id: uuid::Uuid = schedule["id"].as_str().unwrap().parse().unwrap();
    let run = async || {
        let uri = format!("/api/schedules/{id}/trigger");
        let (status, run) = live_http_json(address, reqwest::Method::POST, &uri, None).await;
        assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    };

    run().await;
    assert_eq!(calls_of_runs(&storage, id, 1).await, ["waiting"]);
    let [question] = storage
        .list_all_pending()
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(question.place.as_ref().unwrap().schedule_id, Some(id));

    let (status, answered) = live_http_json(
        address,
        reqwest::Method::POST,
        &format!("/api/approvals/{}", question.id),
        Some(json!({"decision": "approved", "scope": "schedule"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    assert_eq!(
        calls_of_runs(&storage, id, 2).await,
        ["approved", "success"],
        "the yes updates the waiting call and takes the work up again"
    );

    run().await;
    assert_eq!(
        calls_of_runs(&storage, id, 3).await,
        ["approved", "success", "success"],
        "the next run has what the schedule was allowed"
    );
    assert_eq!(storage.list_approvals().await.unwrap().len(), 1);
}

/// Journey: Configure approval → trigger tool → approve → tool executes → turn completes.
///
/// Proves: config + permission + dispatch
///       + agent gate + events + WS events + storage
#[tokio::test(flavor = "multi_thread")]
async fn tool_approval_approve_continues_turn() {
    let _guard = SwageHomeGuard::isolate();

    // Provider produces a tool call, after approval a final text response.
    let provider = MockProvider::new(vec![
        // Round 1: agent calls write_file (which requires approval).
        vec![
            StreamChunk::ToolUse {
                call_id: "call_01".into(),
                name: "write_file".into(),
                arguments: json!({"path": "/tmp/test.txt", "content": "hello"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        // Round 2: after tool executes, agent produces final text.
        vec![
            StreamChunk::Delta {
                content: "Done.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]);

    let config = config_with_approval("write_file", 300, "reject");
    let (router, addr, _storage) = start_test_server_with_config(provider, config).await;

    // Create a conversation.
    let (status, body) = http(&router, "POST", "/api/conversations").await;
    assert!(status.is_success(), "create conversation failed: {status}");
    let conversation_id = body["id"].as_str().unwrap();

    // Connect via WebSocket and send a message.
    let (mut sink, mut stream) = connect_ws(addr, conversation_id).await;
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "Write a file"}),
    )
    .await;

    // Expect an ApprovalRequired event (the turn pauses).
    let approval_event =
        ws_wait_for_event(&mut stream, "approval_required", WEBSOCKET_EVENT_DEADLINE)
            .await
            .expect("should receive ApprovalRequired event");

    let approval_id = approval_event["approval_id"]
        .as_str()
        .expect("should have approval_id");
    assert_eq!(approval_event["subject"]["kind"], "tool_call");
    assert_eq!(approval_event["tool_name"], "write_file");

    // Approve the request.
    ws_send(
        &mut sink,
        json!({
            "type": "approval_decision",
            "approval_id": approval_id,
            "decision": "approved",
            "reason": "Looks safe"
        }),
    )
    .await;

    // Expect ApprovalConfirmed and then the turn completing normally.
    let confirmed = ws_wait_for_event(&mut stream, "approval_confirmed", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("should receive ApprovalConfirmed");
    assert_eq!(confirmed["decision"], "approved");

    // The tool should execute and the turn should complete.
    let complete = ws_wait_for_event(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("turn should complete after approval");
    assert!(complete["turn_id"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn session_location_approval_authorises_only_the_granting_sessions_delegated_worker() {
    let _guard = SwageHomeGuard::isolate();
    let location = tempfile::TempDir::new().expect("approved location");
    let readable = location.path().join("readable.txt");
    std::fs::write(&readable, "session-scoped delegated proof").expect("write location fixture");
    let location_path = location.path().to_string_lossy().into_owned();
    let readable_path = readable.to_string_lossy().into_owned();

    let provider = MockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "request-location".into(),
                name: "file_read".into(),
                arguments: json!({"path": readable_path}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::ToolUse {
                call_id: "delegate-with-session-grant".into(),
                name: "delegate".into(),
                arguments: json!({
                    "target_agent": "agent-b",
                    "task": "Read readable.txt and report its contents",
                    "cwd": location_path,
                    "completion_mode": "wait"
                }),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::ToolUse {
                call_id: "delegated-read".into(),
                name: "file_read".into(),
                arguments: json!({"path": "readable.txt"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "delegated read completed".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "granting session completed".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
        vec![
            StreamChunk::ToolUse {
                call_id: "delegate-without-session-grant".into(),
                name: "delegate".into(),
                arguments: json!({
                    "target_agent": "agent-b",
                    "task": "Read readable.txt and report its contents",
                    "cwd": location.path().to_string_lossy(),
                    "completion_mode": "wait"
                }),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "non-granting session completed".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]);
    let mut config = crate::support::unsandboxed_config_with_approvals(vec![]);
    config.runtime.communication.context_transfer.mode =
        swage_config::ContextTransferMode::Explicit;
    config
        .runtime
        .communication
        .context_transfer
        .allowed_fields
        .clear();
    let (router, addr, storage) = start_test_server_with_tools(
        provider,
        config,
        vec![
            Arc::new(swage_gateway::tool::file_read::FileReadTool {
                max_output_bytes: 64 * 1024,
            }) as Arc<dyn swage_tool::tool::Tool>,
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn swage_tool::tool::Tool>,
        ],
    )
    .await;
    crate::support::register_agent(storage.as_ref(), "agent-b").await;
    allow_tools_everywhere(&storage, &["delegate"]).await;

    let (status, granting_conversation) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let granting_id = granting_conversation["id"]
        .as_str()
        .expect("granting session id");
    let (mut granting_sink, mut granting_stream) = connect_ws(addr, granting_id).await;
    ws_send(
        &mut granting_sink,
        json!({"type": "send_message", "content": "Request the location, then delegate there"}),
    )
    .await;

    let mut granting_events = Vec::new();
    let approval = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let event = ws_recv_lenient(&mut granting_stream)
                .await
                .expect("granting session websocket closed");
            if event["type"] == "approval_required" {
                break event;
            }
            assert_ne!(
                event["type"], "error",
                "turn failed before approval: {event:?}"
            );
            assert_ne!(
                event["type"], "turn_complete",
                "turn completed without requesting approval: {granting_events:?}"
            );
            granting_events.push(event);
        }
    })
    .await
    .unwrap_or_else(|_| panic!("the turn should request location approval: {granting_events:?}"));
    assert_eq!(approval["subject"]["kind"], "location");
    assert_eq!(
        approval["subject"]["path"],
        location.path().to_string_lossy().as_ref()
    );
    assert_eq!(approval["subject"]["access"], "read");
    let approval_id = approval["approval_id"].as_str().expect("approval id");

    let (approval_status, approval_body) = live_http_json(
        addr,
        reqwest::Method::POST,
        &format!("/api/approvals/{approval_id}"),
        Some(json!({
            "decision": "approved",
            "scope": "session",
            "reason": "delegated location proof"
        })),
    )
    .await;
    assert_eq!(approval_status, StatusCode::OK, "{approval_body:?}");
    assert_eq!(approval_body["decision"], "approved");
    ws_wait_for_event(
        &mut granting_stream,
        "turn_complete",
        WEBSOCKET_EVENT_DEADLINE,
    )
    .await
    .expect("the granting session should complete its delegated turn");

    let child_sessions = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list delegated sessions");
    assert_eq!(
        child_sessions.len(),
        1,
        "the approved delegation should create one child"
    );
    let child_threads = storage
        .list_by_session(child_sessions[0].id)
        .await
        .expect("list delegated threads");
    let child_turns = storage
        .list_turns_by_thread(child_threads[0].id)
        .await
        .expect("list delegated turns");
    let child_calls = storage
        .list_tool_calls_by_turn(child_turns[0].id)
        .await
        .expect("list delegated tool calls");
    assert_eq!(child_calls.len(), 1);
    assert_eq!(child_calls[0].call_id, "delegated-read");
    assert_eq!(child_calls[0].status.as_deref(), Some("success"));
    assert!(
        child_calls[0]
            .result
            .as_deref()
            .is_some_and(|result| result.contains("session-scoped delegated proof")),
        "the delegated worker must read through the session grant: {child_calls:?}"
    );

    let (status, other_conversation) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let other_id = other_conversation["id"].as_str().expect("other session id");
    let (mut other_sink, mut other_stream) = connect_ws(addr, other_id).await;
    ws_send(
        &mut other_sink,
        json!({"type": "send_message", "content": "Try the same delegated location without a grant"}),
    )
    .await;
    ws_wait_for_event(&mut other_stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("the non-granting control turn should report the refused delegation");

    assert_eq!(
        storage
            .list_sessions_by_agent_id("agent-b")
            .await
            .expect("list delegated sessions after control")
            .len(),
        1,
        "another session must not inherit the location grant"
    );
    let other_session_id = other_id.parse().expect("other session UUID");
    let other_threads = storage
        .list_by_session(other_session_id)
        .await
        .expect("list other session threads");
    let other_turns = storage
        .list_turns_by_thread(other_threads[0].id)
        .await
        .expect("list other session turns");
    let other_calls = storage
        .list_tool_calls_by_turn(other_turns[0].id)
        .await
        .expect("list other session tool calls");
    assert_eq!(other_calls.len(), 1);
    assert_eq!(other_calls[0].call_id, "delegate-without-session-grant");
    assert_eq!(other_calls[0].status.as_deref(), Some("error"));
    assert!(
        other_calls[0]
            .result
            .as_deref()
            .is_some_and(|result| result.contains(
                "outside the dispatching context's permitted workspace roots and location grants"
            )),
        "the non-granting session should be refused at worker placement: {other_calls:?}"
    );
}

/// Journey: Reject an approval → agent receives feedback → turn continues.
///
/// Proves: permission + agent gate + events
#[tokio::test(flavor = "multi_thread")]
async fn tool_approval_reject_delivers_feedback() {
    let _guard = SwageHomeGuard::isolate();

    // Provider produces a tool round 1, then after rejection feedback,
    // produces a final text response (round 2).
    let provider = MockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "call_01".into(),
                name: "write_file".into(),
                arguments: json!({"path": "/etc/passwd", "content": "bad"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        // After rejection: agent gets feedback and produces a text response.
        vec![
            StreamChunk::Delta {
                content: "I'll try a different approach.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]);

    let config = config_with_approval("write_file", 300, "reject");
    let (router, addr, _storage) = start_test_server_with_config(provider, config).await;

    let (status, body) = http(&router, "POST", "/api/conversations").await;
    assert!(status.is_success(), "create conversation failed: {status}");
    let conversation_id = body["id"].as_str().unwrap();

    let (mut sink, mut stream) = connect_ws(addr, conversation_id).await;
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "Write to /etc/passwd"}),
    )
    .await;

    let approval_event =
        ws_wait_for_event(&mut stream, "approval_required", WEBSOCKET_EVENT_DEADLINE)
            .await
            .expect("should receive ApprovalRequired");
    let approval_id = approval_event["approval_id"].as_str().unwrap();

    // Reject.
    ws_send(
        &mut sink,
        json!({
            "type": "approval_decision",
            "approval_id": approval_id,
            "decision": "rejected",
            "reason": "Dangerous path"
        }),
    )
    .await;

    let confirmed = ws_wait_for_event(&mut stream, "approval_confirmed", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("should receive ApprovalConfirmed");
    assert_eq!(confirmed["decision"], "rejected");

    // Turn should still complete — agent adjusted after rejection feedback.
    let complete = ws_wait_for_event(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("turn should complete after rejection (agent adjusts)");
    assert!(complete["turn_id"].is_string());
}

/// Journey: Approval times out → reject policy → agent continues.
///
/// Proves: config + agent gate + timeout handling + events
#[tokio::test(flavor = "multi_thread")]
async fn tool_approval_timeout_reject_policy() {
    let _guard = SwageHomeGuard::isolate();

    let provider = MockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "call_01".into(),
                name: "write_file".into(),
                arguments: json!({"path": "/tmp/test.txt", "content": "hello"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        // After timeout (treated as rejection): agent produces final text.
        vec![
            StreamChunk::Delta {
                content: "Approval timed out, moving on.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]);

    // Very short timeout to make the test fast.
    let config = config_with_approval("write_file", 1, "reject");
    let (router, addr, _storage) = start_test_server_with_config(provider, config).await;

    let (status, body) = http(&router, "POST", "/api/conversations").await;
    assert!(status.is_success(), "create conversation failed: {status}");
    let conversation_id = body["id"].as_str().unwrap();

    let (mut sink, mut stream) = connect_ws(addr, conversation_id).await;
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "Write a file"}),
    )
    .await;

    // Wait for ApprovalRequired...
    let _approval = ws_wait_for_event(&mut stream, "approval_required", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("should receive ApprovalRequired");

    // Don't respond — let it timeout.
    let expired = ws_wait_for_event(&mut stream, "approval_expired", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("should receive ApprovalExpired after timeout");
    assert_eq!(expired["timeout_policy"], "reject");

    // Turn should complete (reject policy = agent continues with feedback).
    let complete = ws_wait_for_event(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("turn should complete after timeout with reject policy");
    assert!(complete["turn_id"].is_string());
}

/// Journey: Approval times out → interrupt policy → turn is interrupted.
///
/// Proves: config + agent gate + TurnState::AwaitingApproval
#[tokio::test(flavor = "multi_thread")]
async fn tool_approval_timeout_interrupt_policy() {
    let _guard = SwageHomeGuard::isolate();

    let provider = MockProvider::new(vec![vec![
        StreamChunk::ToolUse {
            call_id: "call_01".into(),
            name: "write_file".into(),
            arguments: json!({"path": "/tmp/test.txt", "content": "hello"}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]);

    // Interrupt policy with short timeout.
    let config = config_with_approval("write_file", 1, "interrupt");
    let (router, addr, _storage) = start_test_server_with_config(provider, config).await;

    let (status, body) = http(&router, "POST", "/api/conversations").await;
    assert!(status.is_success(), "create conversation failed: {status}");
    let conversation_id = body["id"].as_str().unwrap();

    let (mut sink, mut stream) = connect_ws(addr, conversation_id).await;
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "Write a file"}),
    )
    .await;

    let approval = ws_wait_for_event(&mut stream, "approval_required", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("should receive ApprovalRequired");

    // Don't respond — let it timeout with interrupt policy.
    let expired = ws_wait_for_event(&mut stream, "approval_expired", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("should receive ApprovalExpired");
    assert_eq!(expired["timeout_policy"], "interrupt");

    let remaining = ws_collect_events(&mut stream, Duration::from_secs(2)).await;
    assert!(
        remaining
            .iter()
            .all(|event| event["type"] != "turn_complete"),
        "the interrupted turn should not complete"
    );
    let error = remaining
        .iter()
        .find(|event| event["type"] == "error")
        .expect("the live conversation should receive the interruption");
    assert_eq!(error["code"], "approval_timeout");
    let reason = "approval timed out before tool execution; turn interrupted";
    assert_eq!(error["message"], reason);

    let (status, conversation) = http(
        &router,
        "GET",
        &format!("/api/conversations/{conversation_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let message = conversation["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|message| message["turn_id"] == approval["turn_id"])
        .expect("the reloaded conversation should include the interrupted turn");
    assert_eq!(message["turn_state"], "interrupted");
    assert_eq!(message["failure_message"], error["message"]);

    let turn_id = approval["turn_id"].as_str().unwrap();
    let (status, audit) = http(
        &router,
        "GET",
        &format!("/api/operator/audit-events?entity_kind=turn&entity_id={turn_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let interruption = audit["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|event| {
            event["event_kind"] == "state_transition"
                && event["metadata"]["to_state"] == "interrupted"
        })
        .expect("approval timeout should record an interruption");
    assert_eq!(interruption["metadata"]["reason"], reason);
}

/// Journey: Pending approval survives WebSocket reconnection — re-emitted to
/// the new client, which then receives the rest of the turn.
///
/// Proves: storage + WS reconnect re-emission + delivery to the session
#[tokio::test(flavor = "multi_thread")]
async fn pending_approval_survives_reconnect() {
    let _guard = SwageHomeGuard::isolate();

    let provider = MockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "call_01".into(),
                name: "write_file".into(),
                arguments: json!({"path": "/tmp/test.txt", "content": "hello"}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        // Round 2 for after approval.
        vec![
            StreamChunk::Delta {
                content: "Done.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]);

    // Long timeout so the approval doesn't expire during the test.
    let config = config_with_approval("write_file", 300, "reject");
    let (router, addr, _storage) = start_test_server_with_config(provider, config).await;

    let (status, body) = http(&router, "POST", "/api/conversations").await;
    assert!(status.is_success(), "create conversation failed: {status}");
    let conversation_id = body["id"].as_str().unwrap();

    // Connect, trigger approval, then disconnect.
    {
        let (mut sink, mut stream) = connect_ws(addr, conversation_id).await;
        ws_send(
            &mut sink,
            json!({"type": "send_message", "content": "Write a file"}),
        )
        .await;

        let _approval =
            ws_wait_for_event(&mut stream, "approval_required", WEBSOCKET_EVENT_DEADLINE)
                .await
                .expect("should receive ApprovalRequired");

        // Close the WebSocket without responding to the approval.
        drop(sink);
        drop(stream);
    }

    // Brief pause for the server to register the disconnection.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Reconnect — the pending approval should be re-emitted.
    let (mut sink2, mut stream2) = connect_ws(addr, conversation_id).await;

    let re_emitted = ws_wait_for_event(&mut stream2, "approval_required", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("pending approval should be re-emitted on reconnect");

    // Now approve it.
    let approval_id = re_emitted["approval_id"].as_str().unwrap();
    ws_send(
        &mut sink2,
        json!({
            "type": "approval_decision",
            "approval_id": approval_id,
            "decision": "approved",
        }),
    )
    .await;

    let _confirmed =
        ws_wait_for_event(&mut stream2, "approval_confirmed", WEBSOCKET_EVENT_DEADLINE)
            .await
            .expect("should receive ApprovalConfirmed after reconnect approval");
    // The turn the first connection started settles on the one open now.
    ws_wait_for_event(&mut stream2, "turn_complete", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("the reconnected view should receive the turn's completion");
}

// ---------------------------------------------------------------------------
// Re-emission tests
// ---------------------------------------------------------------------------

/// Journey: A pending approval seeded in storage is re-emitted to a newly
/// connecting client.
///
/// Proves: storage + WS connect re-emission
///
/// Directly seeds an approval into storage (bypassing the approval gate) so
/// the test does not depend on the full agent/tool dispatch stack being wired.
/// This isolates the re-emission behaviour from unrelated behaviour.
#[tokio::test(flavor = "multi_thread")]
async fn pending_approval_re_emitted_on_connect() {
    use swage_core::ApprovalTimeoutPolicy;
    use swage_storage::model::{NewApprovalRequest, NewTurn, TurnState};
    use swage_storage::store::{ApprovalStore, ThreadStore, TurnStore};
    use uuid::Uuid;

    let _guard = SwageHomeGuard::isolate();

    let provider = MockProvider::new(vec![]);
    let config = ResolvedConfig::default();
    let (router, addr, storage) = start_test_server_with_config(provider, config).await;

    // Create a conversation — the session gets agent_id "gateway".
    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conversation_id = body["id"].as_str().unwrap();
    let session_id: Uuid = conversation_id.parse().unwrap();

    // Seed a pending approval directly into storage for this session's agent.
    {
        let threads = storage.list_by_session(session_id).await.unwrap();
        let thread_id = threads[0].id;

        // A turn in AwaitingApproval state — the approval gate holds it here.
        let turn = storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::AwaitingApproval,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        storage
            .create_approval(NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
                agent_id: "gateway".to_string(),
                subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                    tool: "write_file".to_string(),
                    action: None,
                },
                offered: vec![swage_protocol::client::question::AnswerScope::Once],
                tool_name: Some("write_file".to_string()),
                tool_arguments: Some(serde_json::json!({"path": "/tmp/test.txt"})),
                hook_name: None,
                prompt: "Allow write_file execution?".to_string(),
                context: None,
                timeout_at: Some(chrono::Utc::now() + chrono::Duration::seconds(300)),
                timeout_policy: ApprovalTimeoutPolicy::Reject,
                place: None,
            })
            .await
            .unwrap();
    }

    // Connect via WebSocket — the pending approval should be emitted immediately.
    let (_sink, mut stream) = connect_ws(addr, conversation_id).await;
    let event = ws_wait_for_event(&mut stream, "approval_required", Duration::from_secs(2))
        .await
        .expect("pending approval should be re-emitted on WebSocket connect");

    assert_eq!(event["tool_name"], "write_file");
    assert_eq!(event["subject"]["kind"], "tool_call");
    assert_eq!(event["agent_id"], "gateway");
    assert!(event["approval_id"].is_string(), "should carry approval_id");
    assert!(event["timeout_at"].is_string(), "should carry timeout_at");
}

/// No pending approvals → no `approval_required` event arrives on connect.
///
/// The negative counterpart to `pending_approval_re_emitted_on_connect`:
/// a fresh session with nothing pending must stay silent on connect.
#[tokio::test(flavor = "multi_thread")]
async fn no_pending_approvals_no_event_on_connect() {
    let _guard = SwageHomeGuard::isolate();

    let provider = MockProvider::new(vec![]);
    let config = ResolvedConfig::default();
    let (router, addr, _storage) = start_test_server_with_config(provider, config).await;

    let (_, body) = http(&router, "POST", "/api/conversations").await;
    let conversation_id = body["id"].as_str().unwrap();

    let (_sink, mut stream) = connect_ws(addr, conversation_id).await;

    // Brief collection window — nothing should arrive.
    let events = ws_collect_events(&mut stream, Duration::from_millis(200)).await;
    let has_approval = events
        .iter()
        .any(|e| e.get("type").and_then(|t| t.as_str()) == Some("approval_required"));
    assert!(
        !has_approval,
        "no approval_required events expected when no approvals are pending"
    );
}

/// Pending approvals for a different agent are NOT re-emitted to this client.
///
/// Re-emission is scoped to the connecting session's own agent_id. An approval
/// for "other-agent" must not appear on a "gateway" session's WebSocket.
#[tokio::test(flavor = "multi_thread")]
async fn approvals_for_other_session_not_re_emitted_on_connect() {
    use swage_core::ApprovalTimeoutPolicy;
    use swage_storage::model::{NewApprovalRequest, NewTurn, TurnState};
    use swage_storage::store::{ApprovalStore, ThreadStore, TurnStore};
    use uuid::Uuid;

    let _guard = SwageHomeGuard::isolate();

    let provider = MockProvider::new(vec![]);
    let config = ResolvedConfig::default();
    let (router, addr, storage) = start_test_server_with_config(provider, config).await;

    // Create two conversations (sessions).
    let (_, body_a) = http(&router, "POST", "/api/conversations").await;
    let conv_a = body_a["id"].as_str().unwrap();
    let _session_a: Uuid = conv_a.parse().unwrap();

    let (_, body_b) = http(&router, "POST", "/api/conversations").await;
    let session_b: Uuid = body_b["id"].as_str().unwrap().parse().unwrap();

    // Seed a pending approval in session B's thread.
    {
        let threads = storage.list_by_session(session_b).await.unwrap();
        let thread_id = threads[0].id;

        let turn = storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::AwaitingApproval,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();

        storage
            .create_approval(NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
                agent_id: "gateway".to_string(),
                subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                    tool: "read_file".to_string(),
                    action: None,
                },
                offered: vec![swage_protocol::client::question::AnswerScope::Once],
                tool_name: Some("read_file".to_string()),
                tool_arguments: None,
                hook_name: None,
                prompt: "Allow?".to_string(),
                context: None,
                timeout_at: Some(chrono::Utc::now() + chrono::Duration::seconds(300)),
                timeout_policy: ApprovalTimeoutPolicy::Reject,
                place: None,
            })
            .await
            .unwrap();
    }

    // Connect to session A — should NOT receive session B's approval.
    let (_sink, mut stream) = connect_ws(addr, conv_a).await;
    let events = ws_collect_events(&mut stream, Duration::from_millis(200)).await;
    let has_approval = events
        .iter()
        .any(|e| e.get("type").and_then(|t| t.as_str()) == Some("approval_required"));
    assert!(
        !has_approval,
        "approvals from another session must not be re-emitted to this session's client"
    );
}

/// Allow `tools` as a person who has answered "everywhere" has. An
/// unsandboxed workspace session asks before each call that can change
/// something; these tests are about the location gate behind it.
async fn allow_tools_everywhere(storage: &SqliteStorage, tools: &[&str]) {
    use swage_protocol::client::question::{QuestionSubject, RememberedAnswer, RememberedFor};
    for tool in tools {
        storage
            .remember_answer(
                RememberedAnswer {
                    subject: QuestionSubject::ToolCall {
                        tool: tool.to_string(),
                        action: None,
                    },
                    remembered_for: RememberedFor::Everywhere,
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
    }
}

const FILE_WRITERS: &[&str] = &["file_write", "file_edit"];

fn native_file_tools() -> Vec<Arc<dyn swage_tool::tool::Tool>> {
    vec![
        Arc::new(swage_gateway::tool::file_read::FileReadTool {
            max_output_bytes: 65536,
        }),
        Arc::new(swage_gateway::tool::file_write::FileWriteTool),
        Arc::new(swage_gateway::tool::file_list::FileListTool {
            max_output_bytes: 100_000,
        }),
        Arc::new(swage_gateway::tool::file_search::FileSearchTool {
            max_output_bytes: 65536,
        }),
    ]
}

fn native_call(id: &str, name: &str, arguments: Value) -> Vec<StreamChunk> {
    vec![
        StreamChunk::ToolUse {
            call_id: id.into(),
            name: name.into(),
            arguments,
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]
}

fn native_done() -> Vec<StreamChunk> {
    // Each scripted turn has a final reply before the next turn's tool call.
    vec![
        StreamChunk::Delta {
            content: "Finished processing the tool result.".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]
}

async fn attach_native_workspace(
    storage: &SqliteStorage,
    conversation: &str,
    path: &std::path::Path,
) {
    // Attaching a folder records its own path, whatever link it was named by.
    let path = path.canonicalize().unwrap();
    let session_id = conversation.parse().unwrap();
    let session = storage.get_session(session_id).await.unwrap().unwrap();
    let workspace = match storage
        .list_workspace_attachments_by_topic(session.topic_id)
        .await
        .unwrap()
        .into_iter()
        .find(|workspace| workspace.path == path.to_string_lossy())
    {
        Some(workspace) => workspace,
        None => storage
            .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                topic_id: session.topic_id,
                label: "Working files".into(),
                path: path.to_string_lossy().into_owned(),
                permissions: vec!["read".into(), "write".into()],
                is_trusted: true,
            })
            .await
            .unwrap(),
    };
    storage
        .set_session_active_workspace(session_id, Some(workspace.id))
        .await
        .unwrap();
}

async fn native_result(
    storage: &SqliteStorage,
    complete: &Value,
    call_id: &str,
) -> swage_storage::ToolCallRecord {
    let turn_id = complete["turn_id"].as_str().unwrap().parse().unwrap();
    storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .unwrap()
        .into_iter()
        .find(|call| call.call_id == call_id)
        .expect("native call was recorded")
}

async fn native_approval_scope(scope: &str, read: bool) {
    native_approval_scope_with_workspace(scope, read, false).await;
}

async fn native_approval_scope_with_workspace(scope: &str, read: bool, symlink: bool) {
    let _guard = SwageHomeGuard::isolate();
    let files = tempfile::TempDir::new().unwrap();
    let project = files.path().join("project");
    let annexe = files.path().join("project-Annexe");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&annexe).unwrap();
    let project = if symlink {
        let links = files.path().join("links");
        std::fs::create_dir(&links).unwrap();
        let link = links.join("project");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&project, &link).unwrap();
        link
    } else {
        project
    };
    // Only the input to the read is seeded; the write's effect must come from the native tool.
    std::fs::write(annexe.join("source.txt"), "native approval marker").unwrap();
    let write = || {
        native_call(
            "write",
            "file_write",
            json!({"path": "../project-Annexe/build/reviews/README.md", "content": "native approval marker"}),
        )
    };
    let list = || {
        native_call(
            "list",
            "file_list",
            json!({"path": if read { "../project-Annexe" } else { "../project-Annexe/build/reviews" }}),
        )
    };
    let search = || {
        native_call(
            "search",
            "file_search",
            json!({"path": if read { "../project-Annexe" } else { "../project-Annexe/build/reviews" }, "pattern": "native approval marker"}),
        )
    };
    let next = || {
        if read {
            native_call("next", "file_list", json!({"path": "../project-Annexe"}))
        } else {
            native_call(
                "next",
                "file_write",
                json!({"path": "../project-Annexe/build/reviews/VERIFICATION.md", "content": "new session write"}),
            )
        }
    };
    let mut responses = vec![
        if read { list() } else { write() },
        native_done(),
        if read { search() } else { list() },
        native_done(),
        if read { list() } else { search() },
        native_done(),
    ];
    if !read {
        responses.extend([
            native_call(
                "outside",
                "file_write",
                json!({"path": "../project-Annexe/outside.md", "content": "must not be written"}),
            ),
            native_done(),
        ]);
    }
    responses.extend([next(), native_done()]);
    let provider = MockProvider::new(responses);
    // Only the out-of-workspace location gate is under test here.
    let config = crate::support::unsandboxed_config_with_approvals(vec![]);
    let (router, addr, storage) =
        start_test_server_with_tools(provider, config.clone(), native_file_tools()).await;
    allow_tools_everywhere(&storage, FILE_WRITERS).await;
    let (_, conversation) = http(&router, "POST", "/api/conversations").await;
    let id = conversation["id"].as_str().unwrap();
    attach_native_workspace(&storage, id, &project).await;
    let (mut sink, mut stream) = connect_ws(addr, id).await;
    let calls = if read {
        ["list", "search", "list"]
    } else {
        ["write", "list", "search"]
    };
    for (index, call_id) in calls.into_iter().enumerate() {
        let needs_approval = index == 0 || scope == "once";
        ws_send(
            &mut sink,
            json!({"type": "send_message", "content": call_id}),
        )
        .await;
        let mut prompts = 0;
        let complete = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = ws_recv_lenient(&mut stream).await.unwrap();
                if event["type"] == "approval_required" {
                    prompts += 1;
                    assert!(
                        needs_approval,
                        "matching {scope} grant must suppress another prompt: {event}"
                    );
                    assert_eq!(event["subject"]["kind"], "location");
                    if !read && index == 0 {
                        assert_eq!(
                            event["subject"]["path"],
                            annexe.join("build/reviews").to_string_lossy().as_ref()
                        );
                    }
                    let (status, body) = live_http_json(
                        addr,
                        reqwest::Method::POST,
                        &format!("/api/approvals/{}", event["approval_id"].as_str().unwrap()),
                        Some(json!({"decision": "approved", "scope": scope})),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                }
                if event["type"] == "turn_complete" {
                    break event;
                }
                assert_ne!(event["type"], "error", "{event}");
            }
        })
        .await
        .expect("native turn completes");
        assert_eq!(
            prompts,
            usize::from(needs_approval),
            "approval scope must govern matching prompts"
        );
        let call = native_result(&storage, &complete, call_id).await;
        assert_eq!(
            call.status.as_deref(),
            Some("success"),
            "approved native {call_id} must execute: {:?}",
            call.result
        );
        let result = call.result.as_deref().unwrap();
        if call_id == "write" {
            assert_eq!(
                std::fs::read_to_string(annexe.join("build/reviews/README.md")).unwrap(),
                "native approval marker"
            );
        } else if call_id == "list" {
            assert!(
                result.contains(if read { "source.txt" } else { "README.md" }),
                "native list must see the tool's write: {result}"
            );
        } else {
            assert!(
                result.contains(if read { "source.txt" } else { "README.md" })
                    && result.contains("native approval marker"),
                "native search must read the written content: {result}"
            );
        }
    }
    if !read {
        ws_send(
            &mut sink,
            json!({"type": "send_message", "content": "outside"}),
        )
        .await;
        let mut prompts = 0;
        let complete = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = ws_recv_lenient(&mut stream).await.unwrap();
                if event["type"] == "approval_required" {
                    prompts += 1;
                    ws_send(&mut sink, json!({"type": "approval_decision", "approval_id": event["approval_id"], "decision": "rejected"})).await;
                }
                if event["type"] == "turn_complete" { break event; }
                assert_ne!(event["type"], "error", "{event}");
            }
        }).await.expect("outside-root turn completes");
        assert_eq!(
            prompts, 1,
            "a directory grant must not authorise its parent"
        );
        assert_eq!(
            native_result(&storage, &complete, "outside")
                .await
                .status
                .as_deref(),
            Some("rejected")
        );
        assert!(!annexe.join("outside.md").exists());
    }
    // A fresh gateway reads the remembered answer from storage.
    let (router, addr) = if scope == "everywhere" {
        let provider = MockProvider::new(vec![next(), native_done()]);
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::new(provider),
            config,
            swage_gateway::tool::ToolDispatcher::allow_all(native_file_tools()),
            None,
        );
        let router = build_router(state);
        let (addr, _server) = start_live_server(router.clone()).await;
        (router, addr)
    } else {
        (router, addr)
    };
    let (_, other) = http(&router, "POST", "/api/conversations").await;
    let other_id = other["id"].as_str().unwrap();
    attach_native_workspace(&storage, other_id, &project).await;
    let (mut other_sink, mut other_stream) = connect_ws(addr, other_id).await;
    ws_send(
        &mut other_sink,
        json!({"type": "send_message", "content": "next"}),
    )
    .await;
    let mut prompts = 0;
    let complete = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = ws_recv_lenient(&mut other_stream).await.unwrap();
            if event["type"] == "approval_required" {
                prompts += 1;
                assert_ne!(scope, "everywhere", "a location allowed everywhere must reach a new session");
                ws_send(&mut other_sink, json!({"type": "approval_decision", "approval_id": event["approval_id"], "decision": "rejected"})).await;
            }
            if event["type"] == "turn_complete" { break event; }
            assert_ne!(event["type"], "error", "{event}");
        }
    }).await.expect("new session turn completes");
    let call = native_result(&storage, &complete, "next").await;
    if scope == "everywhere" {
        assert_eq!(prompts, 0);
        assert_eq!(call.status.as_deref(), Some("success"), "{:?}", call.result);
        if read {
            assert!(call.result.as_deref().unwrap().contains("source.txt"));
        } else {
            assert_eq!(
                std::fs::read_to_string(annexe.join("build/reviews/VERIFICATION.md")).unwrap(),
                "new session write"
            );
        }
    } else {
        assert_eq!(
            prompts, 1,
            "once and session grants must not reach another session"
        );
        assert_eq!(call.status.as_deref(), Some("rejected"));
        assert!(!annexe.join("build/reviews/VERIFICATION.md").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_once_releases_only_the_pending_call() {
    native_approval_scope("once", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_session_releases_matching_calls_in_one_session() {
    native_approval_scope("session", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_everywhere_releases_calls_in_new_sessions() {
    native_approval_scope("everywhere", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_timeout_records_expired_result_and_takes_a_late_yes() {
    let _guard = SwageHomeGuard::isolate();
    let project = tempfile::TempDir::new().unwrap();
    let provider = MockProvider::new(vec![
        native_call(
            "expired-write",
            "file_write",
            json!({"path": "README.md", "content": "written once allowed"}),
        ),
        native_done(),
        native_call(
            "allowed-write",
            "file_write",
            json!({"path": "README.md", "content": "written once allowed"}),
        ),
        native_done(),
    ]);
    let config = config_with_approval("file_write", 1, "reject");
    let (router, addr, storage) =
        start_test_server_with_tools(provider, config, native_file_tools()).await;
    let (_, conversation) = http(&router, "POST", "/api/conversations").await;
    let id = conversation["id"].as_str().unwrap();
    attach_native_workspace(&storage, id, project.path()).await;
    let (mut sink, mut stream) = connect_ws(addr, id).await;
    ws_send(
        &mut sink,
        json!({"type": "send_message", "content": "write"}),
    )
    .await;
    let approval = ws_wait_for_event(&mut stream, "approval_required", Duration::from_secs(20))
        .await
        .unwrap();
    ws_wait_for_event(&mut stream, "approval_expired", Duration::from_secs(20))
        .await
        .unwrap();
    let complete = ws_wait_for_event(&mut stream, "turn_complete", Duration::from_secs(20))
        .await
        .unwrap();
    let call = native_result(&storage, &complete, "expired-write").await;
    assert_eq!(
        call.status.as_deref(),
        Some("expired"),
        "timeout must be classified separately from a reviewer refusal: {:?}",
        call.result
    );
    assert_eq!(
        call.result.as_deref(),
        Some("Tool call rejected: approval timed out"),
        "existing timeout wording is preserved"
    );
    assert!(!project.path().join("README.md").exists());
    let approval_id = approval["approval_id"].as_str().unwrap();
    let (status, body) = live_http_json(
        addr,
        reqwest::Method::POST,
        &format!("/api/approvals/{approval_id}"),
        Some(json!({"decision": "approved", "scope": "session"})),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CONFLICT,
        "an ordinary approval click must not reopen an expired question: {body}"
    );
    let (status, body) = live_http_json(
        addr,
        reqwest::Method::POST,
        &format!("/api/approvals/{approval_id}"),
        Some(json!({"decision": "approved", "scope": "session", "allow_after_all": true})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    ws_wait_for_event(&mut stream, "turn_complete", Duration::from_secs(20))
        .await
        .expect("the work is taken up again");
    assert_eq!(
        std::fs::read_to_string(project.path().join("README.md")).unwrap(),
        "written once allowed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_once_releases_the_pending_read() {
    native_approval_scope("once", true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_session_releases_matching_reads_in_one_session() {
    native_approval_scope("session", true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_everywhere_releases_reads_in_new_sessions() {
    native_approval_scope("everywhere", true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_missing_read_keeps_workspace_and_granted_path_readable() {
    let _guard = SwageHomeGuard::isolate();
    let files = tempfile::TempDir::new().unwrap();
    let project = files.path().join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("inside.txt"), "existing workspace content").unwrap();
    let provider = MockProvider::new(vec![
        native_call(
            "missing-first",
            "file_read",
            json!({"path": "../missing/notes.md"}),
        ),
        native_done(),
        native_call("inside", "file_read", json!({"path": "inside.txt"})),
        native_done(),
        native_call(
            "missing-again",
            "file_read",
            json!({"path": "../missing/notes.md"}),
        ),
        native_done(),
    ]);
    let config = crate::support::unsandboxed_config_with_approvals(vec![]);
    let (router, addr, storage) =
        start_test_server_with_tools(provider, config, native_file_tools()).await;
    let (_, conversation) = http(&router, "POST", "/api/conversations").await;
    let id = conversation["id"].as_str().unwrap();
    attach_native_workspace(&storage, id, &project).await;
    let (mut sink, mut stream) = connect_ws(addr, id).await;
    for (index, call_id) in ["missing-first", "inside", "missing-again"]
        .into_iter()
        .enumerate()
    {
        ws_send(
            &mut sink,
            json!({"type": "send_message", "content": call_id}),
        )
        .await;
        let mut prompts = 0;
        let complete = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = ws_recv_lenient(&mut stream).await.unwrap();
                if event["type"] == "approval_required" {
                    prompts += 1;
                    assert_eq!(
                        index, 0,
                        "a missing read grant must not cause another approval: {event}"
                    );
                    assert_eq!(
                        event["subject"]["path"],
                        files.path().join("missing").to_string_lossy().as_ref()
                    );
                    let (status, body) = live_http_json(
                        addr,
                        reqwest::Method::POST,
                        &format!("/api/approvals/{}", event["approval_id"].as_str().unwrap()),
                        Some(json!({"decision": "approved", "scope": "session"})),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                }
                if event["type"] == "turn_complete" {
                    break event;
                }
                assert_ne!(event["type"], "error", "{event}");
            }
        })
        .await
        .expect("read turn completes");
        assert_eq!(prompts, usize::from(index == 0));
        let call = native_result(&storage, &complete, call_id).await;
        let result = call.result.as_deref().unwrap();
        assert!(
            !result.contains("requires read approval"),
            "granted read must reach the filesystem: {result}"
        );
        if call_id == "inside" {
            assert_eq!(call.status.as_deref(), Some("success"), "{result}");
            assert!(result.contains("existing workspace content"), "{result}");
        } else {
            assert_eq!(call.status.as_deref(), Some("error"), "{result}");
            assert!(
                result.contains("File not found: ../missing/notes.md"),
                "{result}"
            );
        }
        assert!(
            !files.path().join("missing").exists(),
            "a read grant must not create its missing location"
        );
    }
}

async fn native_missing_directory_approval(tool_name: &str) {
    let _guard = SwageHomeGuard::isolate();
    let files = tempfile::TempDir::new().unwrap();
    let project = files.path().join("project");
    let sibling = files.path().join("other-Annexe");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&sibling).unwrap();
    let arguments = |path: &str| {
        if tool_name == "file_search" {
            json!({"path": path, "pattern": "marker"})
        } else {
            json!({"path": path})
        }
    };
    let provider = MockProvider::new(vec![
        native_call("missing", tool_name, arguments("../not-created-Annexe")),
        native_done(),
        native_call("sibling", tool_name, arguments("../other-Annexe")),
        native_done(),
    ]);
    let mut config = ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.sandbox.allow_degraded_execution = true;
    let (router, addr, storage) =
        start_test_server_with_tools(provider, config, native_file_tools()).await;
    let (_, conversation) = http(&router, "POST", "/api/conversations").await;
    let id = conversation["id"].as_str().unwrap();
    attach_native_workspace(&storage, id, &project).await;
    let (mut sink, mut stream) = connect_ws(addr, id).await;
    for call_id in ["missing", "sibling"] {
        ws_send(
            &mut sink,
            json!({"type": "send_message", "content": call_id}),
        )
        .await;
        let mut prompts = 0;
        let complete = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = ws_recv_lenient(&mut stream).await.unwrap();
                if event["type"] == "approval_required" {
                    prompts += 1;
                    let expected = files.path().join(if call_id == "missing" { "not-created-Annexe" } else { "other-Annexe" });
                    assert_eq!(event["subject"]["path"], expected.to_string_lossy().as_ref(), "a directory approval must not cover its siblings");
                    assert_eq!(event["subject"]["access"], "read");
                    let approval_id = event["approval_id"].as_str().unwrap();
                    let (status, body) = live_http_json(addr, reqwest::Method::POST,
                        &format!("/api/approvals/{approval_id}"),
                        Some(json!({"decision": if call_id == "missing" { "approved" } else { "rejected" }, "scope": "session"}))).await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                    let approval = storage.get_approval(approval_id.parse().unwrap()).await.unwrap().unwrap();
                    assert_eq!(
                        approval.subject,
                        swage_protocol::client::question::QuestionSubject::Location {
                            path: expected.to_string_lossy().into_owned(),
                            access: swage_protocol::client::question::LocationAccess::Read,
                        }
                    );
                }
                if event["type"] == "turn_complete" { break event; }
                assert_ne!(event["type"], "error", "{event}");
            }
        }).await.expect("directory-read turn completes");
        assert_eq!(
            prompts, 1,
            "a grant must not suppress another sibling's approval"
        );
        let call = native_result(&storage, &complete, call_id).await;
        if call_id == "missing" {
            let result = call.result.as_deref().unwrap();
            assert!(!result.contains("requires read approval"), "{result}");
            assert_eq!(call.status.as_deref(), Some("error"), "{result}");
            if tool_name == "file_list" {
                assert!(
                    result.contains("Directory not found: ../not-created-Annexe"),
                    "{result}"
                );
            } else {
                assert!(result.contains("Cannot search"), "{result}");
                assert!(result.contains("not-created-Annexe"), "{result}");
                assert!(result.contains("No such file or directory"), "{result}");
            }
        } else {
            assert_eq!(call.status.as_deref(), Some("rejected"));
        }
        assert!(!files.path().join("not-created-Annexe").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_missing_list_grants_only_that_directory() {
    native_missing_directory_approval("file_list").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn native_file_approval_missing_search_grants_only_that_directory() {
    native_missing_directory_approval("file_search").await;
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_file_approval_symlinked_workspace_releases_sibling_write() {
    native_approval_scope_with_workspace("session", false, true).await;
}

async fn reaching_tool_justification(name: &str) {
    let _guard = SwageHomeGuard::isolate();
    let files = tempfile::TempDir::new().unwrap();
    let project = files.path().join("project");
    let outside = files.path().join("outside");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&outside).unwrap();
    let path = outside.join("plan.md");
    std::fs::write(&path, "original plan").unwrap();
    let reason = "the task names the plan outside this workspace";
    let mut args = match name {
        "file_write" => json!({"path": path, "content": "updated plan"}),
        "file_edit" => {
            json!({"changes": [{"path": path, "edits": [{"type":"replace", "old_text":"original", "new_text":"updated"}]}]})
        }
        "file_list" => json!({"path": outside}),
        "file_search" => json!({"path": outside, "pattern": "original plan"}),
        _ => unreachable!(),
    };
    args["justification"] = json!(7);
    let invalid = native_call("invalid-reason", name, args.clone());
    args["justification"] = json!(reason);
    let provider = MockProvider::with_completion_reply(
        vec![
            invalid,
            native_done(),
            native_call("valid-reason", name, args),
            native_done(),
        ],
        r#"{"decision":"allow","reason":"the task needs it","confident":true}"#,
    );
    let requests = provider.completion_requests.clone();
    let mut config = config_with_judge("judge-model");
    config.sandbox.enabled = false;
    config.sandbox.allow_degraded_execution = true;
    config.runtime.tools.permissions.require_approval.clear();
    let mut tools = native_file_tools();
    tools.push(Arc::new(swage_gateway::tool::file_edit::FileEditTool));
    let (router, addr, storage) = start_test_server_with_tools(provider, config, tools).await;
    allow_tools_everywhere(&storage, FILE_WRITERS).await;
    let (_, conv) = http(&router, "POST", "/api/conversations").await;
    let id = conv["id"].as_str().unwrap();
    attach_native_workspace(&storage, id, &project).await;
    let (mut sink, mut stream) = connect_ws(addr, id).await;
    for call_id in ["invalid-reason", "valid-reason"] {
        ws_send(
            &mut sink,
            json!({"type":"send_message", "content":"read or update the named plan"}),
        )
        .await;
        let completed = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = ws_recv_lenient(&mut stream).await.unwrap();
                assert_ne!(
                    event["type"], "approval_required",
                    "a confident judge decides: {event}"
                );
                assert_ne!(event["type"], "error", "{event}");
                if event["type"] == "turn_complete" {
                    break event;
                }
            }
        })
        .await
        .expect("native turn completes");
        let call = native_result(&storage, &completed, call_id).await;
        if call_id == "invalid-reason" {
            assert_ne!(
                call.status.as_deref(),
                Some("success"),
                "a non-text justification must fail validation"
            );
            assert!(
                requests.lock().unwrap().is_empty(),
                "invalid reasons never reach the judge"
            );
        } else {
            assert_eq!(call.status.as_deref(), Some("success"), "{:?}", call.result);
            let result = call.result.as_deref().unwrap();
            assert!(
                result.contains(match name {
                    "file_write" => "Wrote",
                    "file_edit" => "plan.md",
                    "file_list" => "plan.md",
                    _ => "original plan",
                }),
                "{result}"
            );
        }
    }
    {
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let prompt = requests[0].messages[0].text_content();
        assert!(
            prompt.contains(&format!("```text\n{reason}\n```")),
            "{prompt}"
        );
    }
    let records = storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            session_id: Some(id.parse().unwrap()),
            event_kind: Some("request_judged".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].metadata["justification"], reason);
    if matches!(name, "file_write" | "file_edit") {
        assert_eq!(std::fs::read_to_string(path).unwrap(), "updated plan");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_write_justification_reaches_the_judge() {
    reaching_tool_justification("file_write").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_edit_justification_reaches_the_judge() {
    reaching_tool_justification("file_edit").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_list_justification_reaches_the_judge() {
    reaching_tool_justification("file_list").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_search_justification_reaches_the_judge() {
    reaching_tool_justification("file_search").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_edits_answer_each_location_before_writing() {
    let files = tempfile::tempdir().unwrap();
    let workspace = files.path().join("project");
    let private = workspace.join("swage-data");
    let first = files.path().join("first");
    let second = files.path().join("second");
    let locations = [&first, &second, &private];
    for directory in locations {
        std::fs::create_dir_all(directory).unwrap();
        std::fs::write(directory.join("notes.txt"), "original").unwrap();
    }
    let changes: Vec<_> = locations
        .into_iter()
        .map(|directory| {
            json!({
                "path": directory.join("notes.txt"),
                "edits": [{"type": "replace", "old_text": "original", "new_text": "edited"}],
            })
        })
        .collect();
    let provider = MockProvider::new(vec![
        native_call("edit", "file_edit", json!({"changes": changes})),
        native_done(),
    ]);
    let mut config = ResolvedConfig::default();
    config.sandbox.enabled = false;
    let mut tools = native_file_tools();
    tools.push(Arc::new(swage_gateway::tool::file_edit::FileEditTool));
    let (router, addr, storage) =
        start_test_server_with_tools_at(provider, config, tools, &private).await;
    allow_tools_everywhere(&storage, FILE_WRITERS).await;
    let (status, conversation) = http(&router, "POST", "/api/conversations").await;
    assert_eq!(status, StatusCode::CREATED);
    let id = conversation["id"].as_str().unwrap();
    attach_native_workspace(&storage, id, &workspace).await;

    let (mut sink, mut stream) = connect_ws(addr, id).await;
    ws_send(
        &mut sink,
        json!({"type":"send_message", "content":"Edit the three notes"}),
    )
    .await;
    let complete = tokio::time::timeout(Duration::from_secs(20), async {
        let mut asked = 0;
        loop {
            let event = ws_recv_lenient(&mut stream)
                .await
                .expect("conversation event");
            match event["type"].as_str() {
                Some("approval_required") => {
                    assert_eq!(event["subject"]["kind"], "location", "{event}");
                    assert_eq!(event["subject"]["access"], "write", "{event}");
                    assert_eq!(event["subject"]["path"], json!(locations[asked]));
                    for directory in locations {
                        assert_eq!(
                            std::fs::read_to_string(directory.join("notes.txt")).unwrap(),
                            "original"
                        );
                    }
                    let (status, body) = live_http_json(
                        addr,
                        reqwest::Method::POST,
                        &format!("/api/approvals/{}", event["approval_id"].as_str().unwrap()),
                        Some(json!({"decision":"approved","scope":"once"})),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                    asked += 1;
                }
                Some("turn_complete") => {
                    assert_eq!(asked, locations.len(), "one question per location");
                    break event;
                }
                Some("error" | "turn_failed") => panic!("{event}"),
                _ => {}
            }
        }
    })
    .await
    .expect("edit turn completes");
    let call = native_result(&storage, &complete, "edit").await;
    assert_eq!(call.status.as_deref(), Some("success"), "{:?}", call.result);
    for directory in locations {
        assert_eq!(
            std::fs::read_to_string(directory.join("notes.txt")).unwrap(),
            "edited"
        );
    }
}

async fn attended_repeated_reads(confident: bool) {
    let _guard = SwageHomeGuard::isolate();
    let files = tempfile::TempDir::new().unwrap();
    let project = files.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let path = files.path().join("plan.md");
    std::fs::write(&path, "the plan the task needs").unwrap();
    let read = || {
        native_call(
            "read",
            "file_read",
            json!({"path": path, "justification":"the task names the plan"}),
        )
    };
    let provider = MockProvider::with_completion_reply(
        vec![read(), native_done(), read(), native_done()],
        if confident {
            r#"{"decision":"allow","reason":"needed","confident":true}"#
        } else {
            r#"{"decision":"allow","reason":"uncertain","confident":false}"#
        },
    );
    let requests = provider.completion_requests.clone();
    let mut config = config_with_judge("judge-model");
    config.sandbox.enabled = false;
    config.sandbox.allow_degraded_execution = true;
    config.runtime.tools.permissions.require_approval.clear();
    let (router, addr, storage) =
        start_test_server_with_tools(provider, config, native_file_tools()).await;
    allow_tools_everywhere(&storage, FILE_WRITERS).await;
    let (_, conv) = http(&router, "POST", "/api/conversations").await;
    let id = conv["id"].as_str().unwrap();
    attach_native_workspace(&storage, id, &project).await;
    let (mut sink, mut stream) = connect_ws(addr, id).await;
    let mut cards = 0;
    for _ in 0..2 {
        ws_send(
            &mut sink,
            json!({"type":"send_message", "content":"read the named plan"}),
        )
        .await;
        let complete = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = ws_recv_lenient(&mut stream).await.unwrap();
                assert_ne!(event["type"], "error", "{event}");
                if event["type"] == "approval_required" {
                    cards += 1;
                    let (status, body) = live_http_json(
                        addr,
                        reqwest::Method::POST,
                        &format!("/api/approvals/{}", event["approval_id"].as_str().unwrap()),
                        Some(json!({"decision":"approved","scope":"session"})),
                    )
                    .await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                }
                if event["type"] == "turn_complete" {
                    break event;
                }
            }
        })
        .await
        .expect("attended read completes");
        let call = native_result(&storage, &complete, "read").await;
        assert_eq!(call.status.as_deref(), Some("success"), "{:?}", call.result);
        assert!(call.result.unwrap().contains("the plan the task needs"));
    }
    assert_eq!(cards, if confident { 0 } else { 1 });
    assert_eq!(
        requests.lock().unwrap().len(),
        if confident { 2 } else { 1 },
        "only the person's session approval suppresses later judgements"
    );
    let records = storage
        .list_audit_events_filtered(swage_storage::AuditEventFilter {
            session_id: Some(id.parse().unwrap()),
            event_kind: Some("request_judged".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(records.len(), if confident { 2 } else { 1 });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attended_judged_yes_is_not_remembered() {
    attended_repeated_reads(true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attended_persons_session_approval_is_remembered() {
    attended_repeated_reads(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn shipped_guidance_reads_without_approval_and_stays_read_only() {
    let guard = SwageHomeGuard::isolate();
    let data_root = guard._temp_dir.path();
    let files = tempfile::tempdir().unwrap();
    let project = files.path().join("project");
    std::fs::create_dir(&project).unwrap();
    let projection = data_root.join("generated/shipped-skills");
    let skill = projection.join("workflow-authoring/SKILL.md");
    let workflow = projection.join("research/workflows/research-sweep.js");
    let source = include_str!("../../../../shipped/skills/workflow-authoring/SKILL.md");
    let script = include_str!("../../../../shipped/skills/research/workflows/research-sweep.js");
    // These are read inputs only; authority comes from the real turn context.
    std::fs::create_dir_all(skill.parent().unwrap()).unwrap();
    std::fs::create_dir_all(workflow.parent().unwrap()).unwrap();
    std::fs::write(&skill, source).unwrap();
    std::fs::write(&workflow, script).unwrap();
    let outside = files.path().join("outside.txt");
    std::fs::write(&outside, "outside marker").unwrap();
    let sibling = data_root.join("generated/unrelated.txt");
    std::fs::write(&sibling, "unrelated generated marker").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, projection.join("escape.txt")).unwrap();

    // Reconstruct the gateway state under the same data root, without carrying
    // any approval or workspace grant for shipped content to the next instance.
    for _ in 0..2 {
        let mut calls = vec![
            ("skill", "file_read", json!({"path": skill}), false),
            ("workflow", "file_read", json!({"path": workflow}), false),
            (
                "list",
                "file_list",
                json!({"path": projection.join("research/workflows")}),
                false,
            ),
            (
                "search",
                "file_search",
                json!({"path": projection.join("research/workflows"), "pattern": "export const defaults"}),
                false,
            ),
            ("outside", "file_read", json!({"path": outside}), true),
            ("sibling", "file_read", json!({"path": sibling}), true),
            (
                "parent",
                "file_list",
                json!({"path": data_root.join("generated")}),
                true,
            ),
        ];
        #[cfg(unix)]
        calls.push((
            "escape",
            "file_read",
            json!({"path": projection.join("escape.txt")}),
            true,
        ));
        calls.push((
            "write",
            "file_write",
            json!({"path": skill, "content": "mutated"}),
            false,
        ));
        let responses = calls
            .iter()
            .flat_map(|(id, tool, args, _)| [native_call(id, tool, args.clone()), native_done()])
            .collect();
        let mut config = ResolvedConfig::default();
        config.sandbox.enabled = false;
        config.sandbox.allow_degraded_execution = true;
        // Exercise location approvals, without per-tool write approval masking
        // the projection's own write refusal.
        config.runtime.tools.permissions.require_approval.clear();
        let (router, addr, storage) = start_test_server_with_tools_at(
            MockProvider::new(responses),
            config,
            native_file_tools(),
            data_root,
        )
        .await;
        allow_tools_everywhere(&storage, FILE_WRITERS).await;
        let (_, conversation) = http(&router, "POST", "/api/conversations").await;
        let id = conversation["id"].as_str().unwrap();
        attach_native_workspace(&storage, id, &project).await;
        let (mut sink, mut stream) = connect_ws(addr, id).await;
        for (call_id, _, _, needs_approval) in calls {
            if call_id == "write" {
                // Even an explicit overlapping read-write workspace must not
                // turn shipped product content into an editable resource.
                attach_native_workspace(&storage, id, &projection).await;
            }
            let approvals_before = storage.list_approvals().await.unwrap().len();
            ws_send(
                &mut sink,
                json!({"type": "send_message", "content": call_id}),
            )
            .await;
            let complete = tokio::time::timeout(Duration::from_secs(20), async {
                loop {
                    let event = ws_recv_lenient(&mut stream).await.unwrap();
                    if event["type"] == "approval_required" {
                        assert!(
                            needs_approval,
                            "shipped call {call_id} requested approval: {event}"
                        );
                        assert_eq!(event["subject"]["kind"], "location");
                        let (status, body) = live_http_json(
                            addr,
                            reqwest::Method::POST,
                            &format!("/api/approvals/{}", event["approval_id"].as_str().unwrap()),
                            Some(json!({"decision": "rejected", "scope": "once"})),
                        )
                        .await;
                        assert_eq!(status, StatusCode::OK, "{body}");
                    }
                    if event["type"] == "turn_complete" {
                        break event;
                    }
                    assert_ne!(event["type"], "error", "{event}");
                }
            })
            .await
            .expect("native shipped-content turn completes");
            assert_eq!(
                storage.list_approvals().await.unwrap().len() - approvals_before,
                usize::from(needs_approval),
                "approval rows for {call_id}"
            );
            let call = native_result(&storage, &complete, call_id).await;
            let result = call.result.as_deref().unwrap();
            if needs_approval {
                assert_ne!(call.status.as_deref(), Some("success"), "{result}");
            } else if call_id == "write" {
                assert_eq!(call.status.as_deref(), Some("error"), "{result}");
                assert!(
                    result.contains("shipped skills have read-only access"),
                    "{result}"
                );
                assert_eq!(std::fs::read_to_string(&skill).unwrap(), source);
            } else {
                assert_eq!(call.status.as_deref(), Some("success"), "{result}");
                let expected = match call_id {
                    // The skill's own title, read from the file the tool
                    // was pointed at, so the check is on what was read.
                    "skill" => source
                        .lines()
                        .find_map(|line| line.strip_prefix("# "))
                        .expect("the skill has a title"),
                    "workflow" => "export const defaults",
                    "list" | "search" => "research-sweep.js",
                    _ => unreachable!(),
                };
                assert!(result.contains(expected), "{result}");
            }
        }
        sink.close().await.unwrap();
    }
}

/// What stands around provider calls is placed by the person at the
/// machine alone: a file tool can neither place a wrapper nor take one off,
/// by the file's own name or another, even with the data root itself
/// attached read-write.
#[tokio::test(flavor = "multi_thread")]
async fn the_placement_around_provider_calls_is_never_written_by_a_file_tool() {
    let guard = SwageHomeGuard::isolate();
    let data_root = guard._temp_dir.path().canonicalize().unwrap();
    let placement = data_root.join("provider-calls.toml");
    let placed = "[[wrappers]]\nplugin = \"sealed-calls\"\nwrapper = \"sealed\"\nrevision = 1\n";
    // The same file under another name in a writable grant (a hard link)
    // is refused by that name too.
    let linked = data_root.join("linked").join("placed.toml");
    let calls = [
        (
            "create",
            json!({"path": placement, "content": "wrappers = []\n"}),
        ),
        (
            "overwrite",
            json!({"path": placement, "content": "wrappers = []\n"}),
        ),
        (
            "linked",
            json!({"path": linked, "content": "wrappers = []\n"}),
        ),
    ];
    let responses = calls
        .iter()
        .flat_map(|(id, args)| [native_call(id, "file_write", args.clone()), native_done()])
        .collect();
    let mut config = ResolvedConfig::default();
    config.sandbox.enabled = false;
    config.sandbox.allow_degraded_execution = true;
    config.runtime.tools.permissions.require_approval.clear();
    let (router, addr, storage) = start_test_server_with_tools_at(
        MockProvider::new(responses),
        config,
        native_file_tools(),
        &data_root,
    )
    .await;
    allow_tools_everywhere(&storage, FILE_WRITERS).await;
    let (_, conversation) = http(&router, "POST", "/api/conversations").await;
    let id = conversation["id"].as_str().unwrap();
    attach_native_workspace(&storage, id, &data_root).await;
    let (mut sink, mut stream) = connect_ws(addr, id).await;
    for (call_id, _) in calls {
        if call_id == "overwrite" {
            std::fs::write(&placement, placed).unwrap();
        }
        if call_id == "linked" {
            std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
            std::fs::hard_link(&placement, &linked).unwrap();
        }
        ws_send(
            &mut sink,
            json!({"type": "send_message", "content": call_id}),
        )
        .await;
        let complete = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let event = ws_recv_lenient(&mut stream).await.unwrap();
                assert_ne!(event["type"], "approval_required", "{event}");
                if event["type"] == "turn_complete" {
                    break event;
                }
                assert_ne!(event["type"], "error", "{event}");
            }
        })
        .await
        .expect("the turn completes");
        let call = native_result(&storage, &complete, call_id).await;
        let result = call.result.as_deref().unwrap();
        assert_eq!(call.status.as_deref(), Some("error"), "{result}");
        assert!(
            result.contains("what stands around provider calls is changed in Settings"),
            "{result}"
        );
        match call_id {
            "create" => assert!(!placement.exists()),
            "linked" => assert_eq!(std::fs::read_to_string(&placement).unwrap(), placed),
            _ => assert_eq!(std::fs::read_to_string(&placement).unwrap(), placed),
        }
    }
    sink.close().await.unwrap();
}

/// Capture the actual Chat Completions body after each equal-sized file read.
#[tokio::test(flavor = "multi_thread")]
async fn successive_file_reads_grow_the_wire_request_by_one_result_each() {
    use swage_provider::{openai::OpenAiProvider, provider::ProviderConfig};

    let _home = SwageHomeGuard::isolate();
    let project = crate::support::scratch_tempdir();
    let page = "a line of file content\n".repeat(128);
    for i in 0..16 {
        std::fs::write(project.path().join(format!("page-{i:02}.txt")), &page).unwrap();
    }
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let capture = Arc::clone(&requests);
    let upstream = Router::new().route("/chat/completions", axum::routing::post(move |body: bytes::Bytes| {
        let capture = Arc::clone(&capture);
        async move {
            let mut requests = capture.lock().unwrap();
            let round = requests.len();
            requests.push(body);
            let choice = if round < 16 {
                json!({"delta":{"tool_calls":[{"index":0,"id":format!("read-{round:02}"),"type":"function","function":{"name":"file_read","arguments":json!({"path":format!("page-{round:02}.txt")}).to_string()}}]},"finish_reason":"tool_calls"})
            } else {
                json!({"delta":{"content":"Read all pages."},"finish_reason":"stop"})
            };
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], format!("data: {}\n\ndata: [DONE]\n\n",json!({"choices":[choice]})))
        }
    }));
    let (address, upstream) = start_live_server(upstream).await;
    let provider = OpenAiProvider::from_config(ProviderConfig::new(
        "test-key",
        "mock-model",
        format!("http://{address}"),
    ));
    let (router, addr, storage) = start_test_server_with_tools(
        provider,
        crate::support::unsandboxed_config_with_approvals(vec![]),
        native_file_tools(),
    )
    .await;
    let (_, conversation) = http(&router, "POST", "/api/conversations").await;
    let id = conversation["id"].as_str().unwrap();
    attach_native_workspace(&storage, id, project.path()).await;
    let (mut sink, mut stream) = connect_ws(addr, id).await;
    ws_send(
        &mut sink,
        json!({"type":"send_message","content":"Read the sixteen pages."}),
    )
    .await;
    ws_wait_for_event(&mut stream, "turn_complete", WEBSOCKET_EVENT_DEADLINE)
        .await
        .expect("all file reads finish");
    upstream.abort();
    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 17);
    let increment = requests[1].len() - requests[0].len();
    for (round, body) in requests.iter().enumerate() {
        let request: Value = serde_json::from_slice(body).unwrap();
        let results: Vec<_> = request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "tool")
            .collect();
        assert_eq!(results.len(), round);
        for result in results {
            let payload: Value = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
            assert_eq!(payload["output"], page.as_str());
        }
        assert_eq!(body.len(), requests[0].len() + round * increment);
    }
    eprintln!(
        "Wire bytes after 1, 2, 4, 8 and 16 reads: {:?}",
        [1, 2, 4, 8, 16].map(|i| requests[i].len())
    );
}

/// Holds a turn between two of its calls, so that a test can act as the
/// person does while the turn runs.
struct HoldTool {
    reached: Arc<tokio::sync::Notify>,
    go_on: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl swage_tool::tool::Tool for HoldTool {
    fn name(&self) -> &str {
        "hold"
    }

    fn description(&self) -> &str {
        "Waits to be told to go on."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "properties": {} })
    }

    async fn execute(
        &self,
        _params: Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        self.reached.notify_one();
        self.go_on.notified().await;
        Ok(json!({ "output": "went on" }))
    }
}

/// How a person comes to take a folder back from a running turn.
#[derive(Clone, Copy, Debug, PartialEq)]
enum TakenAway {
    Detached,
    Untrusted,
}

/// A turn is given a folder, and the person takes it away between two of the
/// turn's calls. The calls after that ask for the folder, and with the answer
/// no they neither read nor write in it. Where the person has also allowed the
/// place in answer to a question, it stays open and nothing is asked.
async fn folder_taken_away_during_a_turn(
    permissions: &[&str],
    is_working_folder: bool,
    taken: TakenAway,
    also_allowed: bool,
) {
    use swage_protocol::client::question::{
        LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
    };
    let case = format!("{permissions:?}, working {is_working_folder}, {taken:?}");
    let _guard = SwageHomeGuard::isolate();
    let files = tempfile::TempDir::new().unwrap();
    let folder = files.path().canonicalize().unwrap().join("folder");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("notes.txt"), "the person's notes").unwrap();
    // A path from the working folder, where the folder is that.
    let named = |file: &str| match is_working_folder {
        true => file.to_owned(),
        false => folder.join(file).to_string_lossy().into_owned(),
    };
    let provider = MockProvider::new(vec![
        native_call("before", "file_read", json!({"path": named("notes.txt")})),
        native_call("hold", "hold", json!({})),
        native_call(
            "write",
            "file_write",
            json!({"path": named("new.txt"), "content": "written after"}),
        ),
        native_call("read", "file_read", json!({"path": named("notes.txt")})),
        native_call("list", "file_list", json!({"path": named(".")})),
        native_done(),
    ]);
    let (reached, go_on) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let mut tools = native_file_tools();
    tools.push(Arc::new(HoldTool {
        reached: Arc::clone(&reached),
        go_on: Arc::clone(&go_on),
    }));
    let config = crate::support::unsandboxed_config_with_approvals(vec![]);
    let (router, addr, storage) = start_test_server_with_tools(provider, config, tools).await;
    allow_tools_everywhere(&storage, &["file_write", "hold"]).await;
    let (_, conversation) = http(&router, "POST", "/api/conversations").await;
    let id = conversation["id"].as_str().unwrap();
    let session_id = id.parse().unwrap();
    let topic = storage
        .get_session(session_id)
        .await
        .unwrap()
        .unwrap()
        .topic_id;
    let attached = storage
        .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
            topic_id: topic,
            label: "Folder".into(),
            path: folder.to_string_lossy().into_owned(),
            permissions: permissions.iter().map(ToString::to_string).collect(),
            is_trusted: true,
        })
        .await
        .unwrap();
    if is_working_folder {
        storage
            .set_session_active_workspace(session_id, Some(attached.id))
            .await
            .unwrap();
    }
    if also_allowed {
        storage
            .remember_answer(
                RememberedAnswer {
                    subject: QuestionSubject::Location {
                        path: folder.to_string_lossy().into_owned(),
                        access: LocationAccess::Write,
                    },
                    remembered_for: RememberedFor::Everywhere,
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
    }
    let (mut sink, mut stream) = connect_ws(addr, id).await;
    ws_send(&mut sink, json!({"type": "send_message", "content": "go"})).await;
    tokio::time::timeout(Duration::from_secs(20), reached.notified())
        .await
        .expect("the turn reaches its hold");
    let attachment = format!("/api/topics/{topic}/workspaces/{}", attached.id);
    let (status, body) = match taken {
        TakenAway::Detached => {
            live_http_json(addr, reqwest::Method::DELETE, &attachment, None).await
        }
        TakenAway::Untrusted => {
            live_http_json(
                addr,
                reqwest::Method::PUT,
                &format!("{attachment}/trust"),
                Some(json!({"is_trusted": false})),
            )
            .await
        }
    };
    assert!(status.is_success(), "{case}: {status} {body}");
    go_on.notify_one();

    let mut asked = Vec::new();
    let complete = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = ws_recv_lenient(&mut stream).await.unwrap();
            if event["type"] == "approval_required" {
                asked.push(event["subject"].clone());
                ws_send(
                    &mut sink,
                    json!({"type": "approval_decision", "approval_id": event["approval_id"], "decision": "rejected"}),
                )
                .await;
            }
            if event["type"] == "turn_complete" {
                break event;
            }
            assert_ne!(event["type"], "error", "{case}: {event}");
        }
    })
    .await
    .expect("the turn completes");

    let before = native_result(&storage, &complete, "before").await;
    assert_eq!(before.status.as_deref(), Some("success"), "{case}");
    for call_id in ["write", "read", "list"] {
        let call = native_result(&storage, &complete, call_id).await;
        let expected = if also_allowed { "success" } else { "rejected" };
        assert_eq!(
            call.status.as_deref(),
            Some(expected),
            "{case}: {call_id} after the folder was taken away: {:?}",
            call.result
        );
    }
    assert_eq!(folder.join("new.txt").exists(), also_allowed, "{case}");
    assert_eq!(
        asked.len(),
        if also_allowed { 0 } else { 3 },
        "{case}: {asked:?}"
    );
    for subject in asked {
        assert_eq!(subject["path"], folder.to_string_lossy().as_ref(), "{case}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_read_only_folder_taken_away_during_a_turn_is_closed_to_its_file_tools() {
    folder_taken_away_during_a_turn(&["read"], false, TakenAway::Detached, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_no_longer_trusted_during_a_turn_is_closed_to_its_file_tools() {
    folder_taken_away_during_a_turn(&["read", "write"], false, TakenAway::Untrusted, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_working_folder_taken_away_during_a_turn_is_closed_to_its_file_tools() {
    folder_taken_away_during_a_turn(&["read"], true, TakenAway::Detached, false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_taken_away_stays_open_where_the_person_also_allowed_the_place() {
    folder_taken_away_during_a_turn(&["read", "write"], false, TakenAway::Detached, true).await;
}
