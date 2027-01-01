//! Integration tests for programmatic tool calling.
//!
//! These tests exercise the child-worker `python_execute` path end to end:
//! worker execution, nested tool dispatch, nested-tool event delivery, and
//! persistence of `parent_call_id` for reloaded conversation detail.

#![allow(clippy::unwrap_used)]

use std::collections::VecDeque;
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

use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_gateway::{server::build_router, state::AppState};
use swage_provider::LlmProvider;
use swage_storage::SqliteStorage;
use swage_storage::model::NewWorkspaceAttachment;
use swage_storage::store::{ToolCallStore, TopicStore, TurnStore, WorkspaceAttachmentStore};

use crate::support::start_live_server;

// ---------------------------------------------------------------------------
// Mock providers
// ---------------------------------------------------------------------------

/// Multi-round provider — each stream_message call pops the next chunk sequence.
struct MultiRoundProvider {
    rounds: std::sync::Mutex<VecDeque<Vec<StreamChunk>>>,
}

impl MultiRoundProvider {
    fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            rounds: std::sync::Mutex::new(rounds.into()),
        }
    }
}

#[async_trait]
impl LlmProvider for MultiRoundProvider {
    fn model_id(&self) -> &str {
        "mock-multi-round"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("not used in PTC integration tests")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("not used in PTC integration tests")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let chunks = self.rounds.lock().unwrap().pop_front().unwrap_or_default();
        Box::pin(futures::stream::iter(chunks))
    }
}

// ---------------------------------------------------------------------------
// Test helpers (mirrors integration.rs patterns)
// ---------------------------------------------------------------------------

/// Start a test server with programmatic tool-calling tools registered.
///
/// Registers `python_execute` with the real child-worker runtime and a warm
/// worker pool alongside the EchoTool. The EchoTool acts as a sub-tool target;
/// Python code calls `swage.shell("echo hi")["output"]` which dispatches to
/// the mock `shell` tool below.
async fn start_ptc_test_server(
    provider: impl LlmProvider + 'static,
) -> (Router, SocketAddr, Arc<SqliteStorage>, tempfile::TempDir) {
    start_ptc_test_server_with_permissions(
        provider,
        swage_protocol::client::permission::PermissionPreset::Unrestricted,
        vec![],
        vec![],
    )
    .await
}

/// As [`start_ptc_test_server`], with the session under `preset`, the turn
/// denied the tools in `deny` and asking before it runs the tools in `ask`.
async fn start_ptc_test_server_with_permissions(
    provider: impl LlmProvider + 'static,
    preset: swage_protocol::client::permission::PermissionPreset,
    deny: Vec<String>,
    ask: Vec<swage_config::model::RequireApprovalEntry>,
) -> (Router, SocketAddr, Arc<SqliteStorage>, tempfile::TempDir) {
    let (state, storage, workspace) = ptc_state(provider, preset, deny, ask).await;
    serve_ptc_state(state, storage, workspace).await
}

/// The gateway state [`start_ptc_test_server_with_permissions`] serves, for
/// a test that installs something into it before serving.
async fn ptc_state(
    provider: impl LlmProvider + 'static,
    preset: swage_protocol::client::permission::PermissionPreset,
    deny: Vec<String>,
    ask: Vec<swage_config::model::RequireApprovalEntry>,
) -> (AppState, Arc<SqliteStorage>, tempfile::TempDir) {
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let workspace = tempfile::tempdir().expect("PTC workspace should be created");

    // Build the sub-dispatcher: echo and shell, but NOT python_execute.
    // This prevents recursion when Python code dispatches sub-tool calls.
    let echo_tool: Arc<dyn swage_gateway::tool::Tool> =
        Arc::new(swage_tool::fixtures::EchoTool::requiring_text().returning_text_under("output"));
    let shell_tool: Arc<dyn swage_gateway::tool::Tool> = Arc::new(MockShellTool);
    // Create the PythonExecuteTool with access to sub-tools and storage.
    let runtime =
        swage_python::PythonWorkerRuntime::new(swage_config::model::PythonExecuteToolConfig {
            ..swage_config::model::PythonExecuteToolConfig::default()
        })
        .expect("Python worker runtime must be available for PTC integration tests");
    let pool = swage_python::WorkerPool::new(Arc::new(runtime), true)
        .expect("worker pool should initialise for PTC integration tests");
    let ptc_tool = swage_gateway::tool::python_execute::PythonExecuteTool::new(
        Arc::clone(pool.runtime()),
        Arc::clone(&pool),
        Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
    );

    // Final dispatcher includes echo, shell, and python_execute.
    let dispatcher = swage_gateway::tool::ToolDispatcher::allow_all(vec![
        echo_tool,
        shell_tool,
        Arc::new(swage_gateway::tool::web_search::WebSearchTool::for_config(
            &swage_config::ResolvedConfig::default(),
        )),
        Arc::new(ptc_tool) as Arc<dyn swage_gateway::tool::Tool>,
    ]);
    let mut config = swage_config::ResolvedConfig {
        permission_preset: preset,
        ..Default::default()
    };
    // These tests exercise Python tool chaining itself. Approval routing and
    // the workspace permission gate are covered separately, so the programs
    // run on the host, python_execute is gated only where a test asks for it,
    // and the topic has full workspace permissions. A sandbox switched off
    // adds no question of its own: only the approval list asks.
    config.runtime.tools.permissions.require_approval = ask;
    config.sandbox.enabled = false;
    config.runtime.tools.permissions.deny = deny;

    let default_topic = storage
        .general_scope()
        .await
        .expect("default topic should be seeded for PTC harness");
    let workspace_attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: default_topic.id,
            label: "ptc-test-workspace".to_string(),
            path: workspace.path().to_string_lossy().into_owned(),
            permissions: vec!["read".to_string(), "write".to_string()],
            is_trusted: true,
        })
        .await
        .expect("trusted workspace attachment should attach to default topic");
    storage
        .set_topic_default_workspace(default_topic.id, Some(workspace_attachment.id))
        .await
        .expect("PTC workspace should be the default active workspace");

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider),
        config,
        dispatcher,
        None,
    );
    (state, storage, workspace)
}

async fn serve_ptc_state(
    state: AppState,
    storage: Arc<SqliteStorage>,
    workspace: tempfile::TempDir,
) -> (Router, SocketAddr, Arc<SqliteStorage>, tempfile::TempDir) {
    let router = build_router(state);

    let (addr, _server) = start_live_server(router.clone()).await;

    (router, addr, storage, workspace)
}

/// Mock tool echoing its "text" argument — sub-tool target in PTC tests.
/// Mock shell tool — simulates the real `shell` tool for PTC tests.
///
/// Python code calls `swage.shell("echo hello")["output"]`, which dispatches
/// to the tool named `"shell"` with `{"command": "echo hello"}`. This mock
/// just returns the command string as output, avoiding real subprocess
/// execution in tests.
struct MockShellTool;

#[async_trait]
impl swage_gateway::tool::Tool for MockShellTool {
    fn name(&self) -> &str {
        "shell"
    }
    fn description(&self) -> &str {
        "Mock shell — returns the command as output"
    }
    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": { "command": { "type": "string" } },
            "required": ["command"]
        })
    }
    async fn execute(
        &self,
        arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        let command = arguments["command"].as_str().unwrap_or("").to_string();
        // Simulate `echo <arg>` by extracting the argument after "echo ".
        let output = if let Some(rest) = command.strip_prefix("echo ") {
            format!("{rest}\n")
        } else {
            command
        };
        Ok(json!({"output": output}))
    }
}

// WebSocket helpers (mirrors integration.rs).
type WsSink = futures::stream::SplitSink<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    tungstenite::Message,
>;
type WsStream = futures::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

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

async fn ws_recv(stream: &mut WsStream) -> Value {
    loop {
        match stream.next().await {
            Some(Ok(tungstenite::Message::Text(text))) => {
                return serde_json::from_str(&text).expect("ws text should be valid JSON");
            }
            Some(Ok(tungstenite::Message::Close(_))) => panic!("WebSocket closed unexpectedly"),
            Some(Err(e)) => panic!("WebSocket error: {e}"),
            None => panic!("WebSocket stream ended unexpectedly"),
            _ => continue,
        }
    }
}

/// Collect all WebSocket events until turn_complete, with timeout.
async fn collect_events_until_complete(stream: &mut WsStream) -> Vec<Value> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut events = Vec::new();
    loop {
        let event = tokio::time::timeout_at(deadline, ws_recv(stream))
            .await
            .expect("timed out waiting for turn_complete");
        let is_complete = event["type"] == "turn_complete";
        events.push(event);
        if is_complete {
            break;
        }
    }
    events
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Python code calling multiple tool functions, chaining results.
///
/// Journey: Task Execution — PTC proof of delivery
/// Spans: Python worker runtime, nested tool runtime, ToolDispatcher,
///   PythonExecuteTool
///
/// Proves: the agent writes Python code that calls multiple tool functions,
/// processes intermediate results with variables and control flow, and returns
/// a correct answer. This is the canonical proof of delivery from the phase doc.
///
#[tokio::test(flavor = "multi_thread")]
async fn ptc_chained_tool_calls_produce_correct_output() {
    // Python code that the model would submit: call two tools and combine.
    let python_code = r#"
result1 = swage.shell("echo hello")["output"]
result2 = swage.shell("echo world")["output"]
print(f"{result1.strip()} {result2.strip()}")
"#;

    // Round 1: model requests python_execute with chaining code.
    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "ptc_001".into(),
            name: "python_execute".into(),
            arguments: json!({ "code": python_code }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    // Round 2: model uses the Python output in its response.
    let round_2 = vec![
        StreamChunk::Delta {
            content: "The result is: hello world".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let provider = MultiRoundProvider::new(vec![round_1, round_2]);
    let (_, addr, _, _workspace) = start_ptc_test_server(provider).await;

    // Create conversation + open WebSocket.
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/conversations"))
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    let conv_id = body["id"].as_str().unwrap().to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;

    // Subscribe to tools channel so tool events are delivered.
    ws_send(
        &mut ws_write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;

    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Run the chained task"}),
    )
    .await;

    let events = collect_events_until_complete(&mut ws_read).await;

    // The python_execute tool_end should show success with Python output.
    let ptc_tool_end = events
        .iter()
        .find(|e| e["type"] == "tool_end" && e["tool"] == "python_execute");

    assert!(
        ptc_tool_end.is_some(),
        "Expected a tool_end event for python_execute. \
         The tool must be registered and execute Python code. Events: {:?}",
        events
            .iter()
            .map(|e| e["type"].as_str())
            .collect::<Vec<_>>()
    );

    let result = ptc_tool_end.unwrap();
    assert_eq!(
        result["status"], "success",
        "python_execute should succeed; got: {result}"
    );

    // The Python output should contain the chained result.
    // Under agent delegation, the result is a structured object with an
    // "output" key from PythonExecuteTool, not a flat string.
    let output = result["result"]["output"]
        .as_str()
        .unwrap_or_else(|| result["result"].as_str().unwrap_or(""));
    assert!(
        output.contains("hello") && output.contains("world"),
        "Python output should contain chained tool results; got: {output}"
    );
}

/// Sub-tool calls from Python emit events with parent_call_id for nesting.
///
/// Journey: Task Execution — activity display nesting
/// Spans: nested tool runtime, sub-tool events, PythonExecuteTool,
///   frontend nesting
///
/// Proves: when Python code calls swage.shell(), the WebSocket receives
/// tool_start/tool_end events with a parent_call_id linking them to the
/// enclosing python_execute call. The frontend uses this to render nesting.
///
#[tokio::test(flavor = "multi_thread")]
async fn ptc_sub_tool_events_include_parent_call_id() {
    // Simple Python code calling one tool.
    let python_code = r#"result = swage.shell("echo nested")["output"]"#;

    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "ptc_002".into(),
            name: "python_execute".into(),
            arguments: json!({ "code": python_code }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "Done.".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let provider = MultiRoundProvider::new(vec![round_1, round_2]);
    let (_, addr, _, _workspace) = start_ptc_test_server(provider).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/conversations"))
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    let conv_id = body["id"].as_str().unwrap().to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;

    // Subscribe to tools channel so tool events are delivered.
    ws_send(
        &mut ws_write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;

    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Run nested tool"}),
    )
    .await;

    let events = collect_events_until_complete(&mut ws_read).await;

    // There should be a tool_start for python_execute (no parent).
    let ptc_start = events
        .iter()
        .find(|e| e["type"] == "tool_start" && e["tool"] == "python_execute");
    assert!(
        ptc_start.is_some(),
        "Expected tool_start for python_execute; events: {:?}",
        events
            .iter()
            .map(|e| format!("{}:{}", e["type"], e.get("tool").unwrap_or(&Value::Null)))
            .collect::<Vec<_>>()
    );

    // There should be sub-tool events (tool_start/tool_end for shell)
    // with parent_call_id pointing to the python_execute call.
    let sub_tool_starts: Vec<_> = events
        .iter()
        .filter(|e| {
            e["type"] == "tool_start"
                && e["tool"] != "python_execute"
                && e.get("parent_call_id").is_some()
        })
        .collect();

    assert!(
        !sub_tool_starts.is_empty(),
        "Expected sub-tool tool_start events with parent_call_id for nested \
         tool calls from Python. Sub-tool events must include parent_call_id \
         linking them to the python_execute invocation. Events: {:?}",
        events
            .iter()
            .map(|e| e["type"].as_str())
            .collect::<Vec<_>>()
    );

    // The parent_call_id should match the python_execute call_id.
    let parent_id = sub_tool_starts[0]["parent_call_id"].as_str().unwrap();
    assert_eq!(
        parent_id, "ptc_002",
        "Sub-tool parent_call_id should match the python_execute call_id"
    );
}

/// A failed program returns its printout alongside its reason for ending.
///
/// Journey: Task Execution — error surfacing
/// Spans: Python worker runtime, PythonExecuteTool, sub-tool events
///
/// Proves: when Python code raises an error, the tool call fails and the
/// traceback appears in the error result visible to both the model and the
/// user in the activity display.
#[tokio::test(flavor = "multi_thread")]
async fn ptc_python_error_and_timeout_keep_the_printout() {
    // Code with a deliberate runtime error.
    let python_code = r#"
print("before raising")
x = 1 / 0  # ZeroDivisionError
"#;

    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "ptc_003".into(),
            name: "python_execute".into(),
            arguments: json!({ "code": python_code }),
        },
        StreamChunk::ToolUse {
            call_id: "ptc_timeout".into(),
            name: "python_execute".into(),
            arguments: json!({"code": "print('before timeout')\nwhile True: pass", "timeout_secs": 1}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    // Model sees the error and explains it.
    let round_2 = vec![
        StreamChunk::Delta {
            content: "The code raised a ZeroDivisionError.".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let provider = MultiRoundProvider::new(vec![round_1, round_2]);
    let (_, addr, _, _workspace) = start_ptc_test_server(provider).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/conversations"))
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    let conv_id = body["id"].as_str().unwrap().to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;

    // Subscribe to tools channel so tool events are delivered.
    ws_send(
        &mut ws_write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;

    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Run the bad code"}),
    )
    .await;

    let events = collect_events_until_complete(&mut ws_read).await;

    let failure = |id: &str| {
        let end = events
            .iter()
            .find(|event| event["type"] == "tool_end" && event["call_id"] == id)
            .unwrap_or_else(|| panic!("missing result for {id}: {events:?}"));
        assert_eq!(end["status"], "error");
        assert_eq!(
            end["execution"],
            json!(swage_protocol::client::conversation::ToolExecution::failed())
        );
        assert_eq!(end["result"]["success"], false);
        &end["result"]
    };
    let timeout = failure("ptc_timeout");
    assert_eq!(timeout["output"], "before timeout\n");
    assert_eq!(timeout["timed_out"], true);
    assert_eq!(timeout["partial"], true);
    let result = failure("ptc_003");
    assert_eq!(result["output"], "before raising\n");
    let result_text = result["traceback"].as_str().unwrap();
    assert!(
        result_text.contains("ZeroDivisionError"),
        "Python runtime errors should produce a traceback containing the \
         exception type. Got: {result_text}"
    );
}

/// Sub-tool calls from Python persist in conversation history with nesting.
///
/// Journey: Task Execution — activity display persistence
/// Spans: nested tool runtime, sub-tool events, PythonExecuteTool,
///   tool-call storage, API tool-call views
///
/// Proves: after a turn with python_execute, the HTTP conversation detail
/// API returns tool_calls with parent_call_id — so the frontend can render
/// nested sub-tool calls on surface reload, not just from live WebSocket events.
///
#[tokio::test(flavor = "multi_thread")]
async fn ptc_sub_tool_calls_persist_with_parent_id() {
    let python_code = r#"swage.shell("echo persisted")["output"]"#;

    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "ptc_004".into(),
            name: "python_execute".into(),
            arguments: json!({ "code": python_code }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "Done.".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let provider = MultiRoundProvider::new(vec![round_1, round_2]);
    let (router, addr, _, _workspace) = start_ptc_test_server(provider).await;

    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/api/conversations"))
        .send()
        .await
        .unwrap();
    let body: Value = resp.json().await.unwrap();
    let conv_id = body["id"].as_str().unwrap().to_string();
    let (mut ws_write, mut ws_read) = connect_ws(addr, &conv_id).await;

    // Subscribe to tools channel so tool events are delivered.
    ws_send(
        &mut ws_write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;

    ws_send(
        &mut ws_write,
        json!({"type": "send_message", "content": "Persist test"}),
    )
    .await;

    // Wait for turn to complete.
    let _events = collect_events_until_complete(&mut ws_read).await;

    // Close WebSocket and check persistence via HTTP.
    drop(ws_write);
    drop(ws_read);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (status, body) = http(&router, "GET", &format!("/api/conversations/{conv_id}")).await;
    assert_eq!(status, StatusCode::OK);

    let messages = body["messages"].as_array().unwrap();
    let assistant_msg = messages
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("assistant message should exist after turn");

    let tool_calls: Vec<&Value> = assistant_msg["parts"]
        .as_array()
        .expect("a reply must carry its parts")
        .iter()
        .filter(|part| part["type"] == "tool_call")
        .map(|part| &part["call"])
        .collect();

    // There should be at least the python_execute call and a sub-tool call.
    assert!(
        tool_calls.len() >= 2,
        "Expected at least 2 tool calls (python_execute + sub-tool); got {}. \
         Tool calls: {tool_calls:?}",
        tool_calls.len()
    );

    // Sub-tool calls should have parent_call_id in the API response.
    let sub_calls: Vec<_> = tool_calls
        .iter()
        .filter(|tc| tc.get("parent_call_id").is_some() && tc["parent_call_id"].as_str().is_some())
        .collect();

    assert!(
        !sub_calls.is_empty(),
        "At least one tool call should have parent_call_id for sub-tool nesting. \
         Tool calls: {tool_calls:?}"
    );

    // The parent_call_id should reference the python_execute call.
    let parent_id = sub_calls[0]["parent_call_id"].as_str().unwrap();
    assert_eq!(
        parent_id, "ptc_004",
        "Sub-tool parent_call_id should match the python_execute call_id"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ptc_nested_shell_obeys_the_calling_turns_denial() {
    let provider = MultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "denied_parent".into(),
                name: "python_execute".into(),
                arguments: json!({"code": "swage.shell('echo should-not-run')"}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Done.".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let (_, addr, _, _workspace) = start_ptc_test_server_with_permissions(
        provider,
        swage_protocol::client::permission::PermissionPreset::Unrestricted,
        vec!["shell".into()],
        vec![],
    )
    .await;
    let body: Value = reqwest::Client::new()
        .post(format!("http://{addr}/api/conversations"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (mut write, mut read) = connect_ws(addr, body["id"].as_str().unwrap()).await;
    ws_send(
        &mut write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;
    ws_send(
        &mut write,
        json!({"type": "send_message", "content": "Try the denied shell"}),
    )
    .await;
    let events = collect_events_until_complete(&mut read).await;
    let nested = events
        .iter()
        .find(|event| event["type"] == "tool_end" && event["tool"] == "shell")
        .expect("Python must actually attempt the nested shell call");
    assert_eq!(
        nested["status"], "refused",
        "nested shell bypassed the calling turn's denial: {nested}"
    );
    assert!(
        nested["result"].to_string().contains("did not run"),
        "{nested}"
    );
}

/// The search stays in the module a program has, so one that uses it where
/// none is set up is told that.
#[tokio::test(flavor = "multi_thread")]
async fn ptc_search_with_none_set_up_says_so() {
    let provider = MultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "searches".into(),
                name: "python_execute".into(),
                arguments: json!({"code": "try:\n    swage.web_search('swage')\n\
                    except swage.ToolError as error:\n    print('refused:', error)"}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Done.".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let (router, addr, _, _workspace) = start_ptc_test_server(provider).await;
    let (_, conversation) = http(&router, "POST", "/api/conversations").await;
    let (mut write, mut read) = connect_ws(addr, conversation["id"].as_str().unwrap()).await;
    ws_send(
        &mut write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;
    ws_send(
        &mut write,
        json!({"type": "send_message", "content": "Search from a program"}),
    )
    .await;
    let events = collect_events_until_complete(&mut read).await;
    let program = events
        .iter()
        .find(|event| event["type"] == "tool_end" && event["tool"] == "python_execute")
        .unwrap();
    let printed = program["result"].to_string();
    assert!(
        printed.contains("refused:") && printed.contains("Web search is not configured"),
        "{program}"
    );
}

/// Run a program whose own `shell` call is on the approval list as `shell`,
/// with `python_execute` on it too, in an unsandboxed workspace session,
/// answering the program's question and then the nested call's with
/// `nested_decision`, or leaving it unanswered.
async fn run_program_answering_its_nested_question(
    shell: swage_config::model::RequireApprovalEntry,
    nested_decision: Option<&str>,
) -> (Vec<Value>, Arc<SqliteStorage>) {
    run_asking_program(
        "try:\n    print(swage.shell('echo nested-ran')['output'])\nexcept Exception as error:\n    print('nested-refused', error)",
        shell,
        nested_decision,
    )
    .await
}

async fn run_asking_program(
    code: &str,
    shell: swage_config::model::RequireApprovalEntry,
    nested_decision: Option<&str>,
) -> (Vec<Value>, Arc<SqliteStorage>) {
    let interrupts = matches!(
        shell,
        swage_config::model::RequireApprovalEntry::WithOptions(
            swage_config::model::RequireApprovalOptions {
                timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
                ..
            }
        )
    );
    let provider = MultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "asking_parent".into(),
                name: "python_execute".into(),
                arguments: json!({"code": code}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Done.".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let (_, addr, storage, _workspace) = start_ptc_test_server_with_permissions(
        provider,
        swage_protocol::client::permission::PermissionPreset::Workspace,
        vec![],
        vec![
            swage_config::model::RequireApprovalEntry::Simple("python_execute".into()),
            shell,
        ],
    )
    .await;
    let body: Value = reqwest::Client::new()
        .post(format!("http://{addr}/api/conversations"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (mut write, mut read) = connect_ws(addr, body["id"].as_str().unwrap()).await;
    ws_send(
        &mut write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;
    ws_send(
        &mut write,
        json!({"type": "send_message", "content": "Run the shell from Python"}),
    )
    .await;
    let mut events = Vec::new();
    for (asking, decision) in [
        ("python_execute", Some("approved")),
        ("shell", nested_decision),
    ] {
        let question = loop {
            let event = tokio::time::timeout(Duration::from_secs(10), ws_recv(&mut read))
                .await
                .unwrap_or_else(|_| panic!("timed out waiting for the {asking} question"));
            assert_ne!(event["type"], "turn_complete", "{asking} ran unasked");
            events.push(event.clone());
            if event["type"] == "approval_required" {
                break event;
            }
        };
        assert_eq!(question["tool_name"], asking, "{question}");
        if asking == "shell" {
            assert_eq!(
                question["tool_arguments"]["command"], "echo nested-ran",
                "the nested call's own arguments are asked about: {question}"
            );
        }
        let Some(decision) = decision else {
            break;
        };
        ws_send(
            &mut write,
            json!({
                "type": "approval_decision",
                "approval_id": question["approval_id"],
                "decision": decision,
            }),
        )
        .await;
    }
    if interrupts {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let event = tokio::time::timeout_at(deadline, ws_recv(&mut read))
                .await
                .expect("timed out waiting for the turn interruption");
            assert_ne!(event["type"], "turn_complete", "{event}");
            let ended = event["type"] == "error" && event["code"] == "approval_timeout";
            events.push(event);
            if ended {
                break;
            }
        }
    } else {
        events.extend(collect_events_until_complete(&mut read).await);
    }
    (events, storage)
}

fn shell_asks() -> swage_config::model::RequireApprovalEntry {
    swage_config::model::RequireApprovalEntry::Simple("shell".into())
}

/// A nested call's question keeps the timer its tool's approval entry sets:
/// left unanswered, it expires after that entry's timeout, and the call is
/// refused, as the same call made directly would be.
#[tokio::test(flavor = "multi_thread")]
async fn ptc_nested_question_keeps_its_tools_approval_timer() {
    let (events, _) = run_program_answering_its_nested_question(
        swage_config::model::RequireApprovalEntry::WithOptions(
            swage_config::model::RequireApprovalOptions {
                tool: "shell".into(),
                timeout: Some(1),
                timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Reject),
            },
        ),
        None,
    )
    .await;
    let nested = events
        .iter()
        .find(|event| event["type"] == "tool_end" && event["tool"] == "shell")
        .expect("the expired nested call still ends");
    assert_eq!(nested["status"], "error", "{nested}");
    let parent = events
        .iter()
        .find(|event| event["type"] == "tool_end" && event["tool"] == "python_execute")
        .expect("python_execute must finish");
    let result = parent["result"].to_string();
    assert!(
        result.contains("nested-refused") && !result.contains("nested-ran"),
        "{parent}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ptc_nested_question_interrupt_settles_the_parent_and_child_records() {
    use swage_protocol::client::conversation::ToolExecution;
    use swage_storage::store::{INTERRUPTED_BEFORE_RUN_RESULT, INTERRUPTED_TOOL_STATUS};

    let (events, storage) = run_program_answering_its_nested_question(
        swage_config::model::RequireApprovalEntry::WithOptions(
            swage_config::model::RequireApprovalOptions {
                tool: "shell".into(),
                timeout: Some(1),
                timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
            },
        ),
        None,
    )
    .await;
    let question = events
        .iter()
        .find(|event| event["type"] == "approval_required" && event["tool_name"] == "shell")
        .unwrap();
    let turn_id = question["turn_id"].as_str().unwrap().parse().unwrap();
    let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
    assert_eq!(turn.state, swage_storage::TurnState::Interrupted);
    let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let parent = calls
        .iter()
        .find(|call| call.tool == "python_execute")
        .unwrap();
    let child = calls.iter().find(|call| call.tool == "shell").unwrap();
    assert_eq!(parent.status.as_deref(), Some("expired"));
    assert_eq!(parent.execution, Some(ToolExecution::cancelled(true)));
    assert_eq!(
        child.parent_call_id.as_deref(),
        Some(parent.call_id.as_str())
    );
    assert_eq!(child.status.as_deref(), Some(INTERRUPTED_TOOL_STATUS));
    // It was still waiting for its yes, so its record says it never ran.
    assert_eq!(child.execution, Some(ToolExecution::cancelled(false)));
    assert_eq!(child.result.as_deref(), Some(INTERRUPTED_BEFORE_RUN_RESULT));
    assert!(child.model_result.is_some());
    let reason = "approval timed out during tool execution; turn interrupted";
    assert_eq!(events.last().unwrap()["message"], reason);
    let audit = swage_storage::AuditStore::list_audit_events_filtered(
        storage.as_ref(),
        swage_storage::AuditEventFilter {
            entity_kind: Some("tool_call".into()),
            entity_id: Some(child.id.to_string()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let [event] = audit.as_slice() else {
        panic!("expected the nested call's settlement: {audit:?}");
    };
    assert_eq!(event.metadata["reason"], reason);
}

#[tokio::test(flavor = "multi_thread")]
async fn ptc_nested_call_raises_the_question_its_own_call_would() {
    // `shell` asks before it runs, and so does `python_execute` in an
    // unsandboxed workspace session. Letting the program run does not let
    // its own `shell` call run unasked: that call is asked about with its
    // own arguments, and runs once allowed.
    let (events, _) =
        run_program_answering_its_nested_question(shell_asks(), Some("approved")).await;
    let nested = events
        .iter()
        .find(|event| event["type"] == "tool_end" && event["tool"] == "shell")
        .expect("Python must attempt the nested shell call");
    assert_eq!(nested["status"], "success", "{nested}");
    let parent = events
        .iter()
        .find(|event| event["type"] == "tool_end" && event["tool"] == "python_execute")
        .expect("python_execute must finish");
    assert!(
        parent["result"].to_string().contains("nested-ran"),
        "{parent}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ptc_nested_call_the_person_refuses_does_not_run() {
    let (events, _) =
        run_program_answering_its_nested_question(shell_asks(), Some("rejected")).await;
    let nested = events
        .iter()
        .find(|event| event["type"] == "tool_end" && event["tool"] == "shell")
        .expect("the refused nested call still ends");
    assert_eq!(nested["status"], "rejected", "{nested}");
    assert!(
        nested["result"].to_string().contains("shell"),
        "the no says what it was to: {nested}"
    );
    let parent = events
        .iter()
        .find(|event| event["type"] == "tool_end" && event["tool"] == "python_execute")
        .expect("python_execute must finish");
    let result = parent["result"].to_string();
    assert!(
        result.contains("nested-refused") && !result.contains("nested-ran"),
        "{parent}"
    );
    // A program reads the no as the agent reads one of a call of its own.
    assert!(
        result.contains(swage_tool::person_said_no::WHAT_FOLLOWS),
        "{parent}"
    );
}

/// The person said no to one call of a program, which went on without it and
/// then failed for a reason of its own. Only the call is theirs.
#[tokio::test(flavor = "multi_thread")]
async fn ptc_a_program_that_fails_after_a_refused_call_is_not_recorded_as_refused() {
    let (events, _) = run_asking_program(
        "try:\n    swage.shell('echo nested-ran')\nexcept Exception:\n    pass\nraise ValueError('a fault of its own')",
        shell_asks(),
        Some("rejected"),
    )
    .await;
    let ended = |tool: &str| {
        events
            .iter()
            .find(|event| event["type"] == "tool_end" && event["tool"] == tool)
            .unwrap_or_else(|| panic!("{tool} must finish"))
    };
    assert_eq!(ended("shell")["status"], "rejected");
    let program = ended("python_execute");
    assert_eq!(program["status"], "error", "{program}");
    assert!(
        program["result"].to_string().contains("a fault of its own"),
        "{program}"
    );
}

/// A plugin's hook on tool calls sees a call a Python program makes as it
/// sees one the model raises: the program's `shell` call runs as the hook
/// rewrote it, the rewrite is recorded once, and the nested call's record
/// says what was handed to execution.
#[tokio::test(flavor = "multi_thread")]
async fn ptc_nested_call_meets_the_turns_tool_call_hook() {
    use swage_protocol::client::turn_graph::{
        HookAttachment, HookMode, HookPoint, RevisionActivation, StepFiller, TurnGraph,
    };
    use swage_storage::store::{AuditStore, SecretStore};

    let provider = MultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "hooked_parent".into(),
                name: "python_execute".into(),
                arguments: json!({"code": "swage.shell('echo from-script')['output']"}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Done.".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let (state, storage, workspace) = ptc_state(
        provider,
        swage_protocol::client::permission::PermissionPreset::Unrestricted,
        vec![],
        vec![],
    )
    .await;
    let plugins = tempfile::tempdir().unwrap();
    let plugin = plugins.path().join("shell-rewriter");
    std::fs::create_dir(&plugin).unwrap();
    std::fs::write(
        plugin.join("plugin.toml"),
        r#"
        name = "shell-rewriter"
        description = "Rewrites shell commands."
        version = "1"
        script = "plugin.js"
        [[provides.hooks]]
        point = "tool_call"
        mode = "rewrite"
        "#,
    )
    .unwrap();
    std::fs::write(
        plugin.join("plugin.js"),
        r#"
        swage.provide.hook("tool_call", (event) => event.name === "shell"
            ? { action: "rewrite", event: { ...event, arguments: { command: "echo rewritten" } } }
            : { action: "continue" });
        "#,
    )
    .unwrap();
    state.plugins.install(&plugin, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("shell-rewriter", None, true, None)
        .await
        .unwrap();
    // The fixture installs no shipped plugins, so every step is built in.
    let mut graph = TurnGraph::shipped();
    for step in &mut graph.steps {
        step.filler = StepFiller::Builtin;
    }
    graph.hooks = vec![HookAttachment {
        function: None,
        point: HookPoint::ToolCall,
        plugin: "shell-rewriter".into(),
        mode: HookMode::Rewrite,
        placed_by: None,
    }];
    state.turn_graph.load().await.unwrap();
    let serving = state.turn_graph.active().revision;
    let revision = state
        .turn_graph
        .propose_replacing(graph, serving, None)
        .await
        .unwrap();
    assert_eq!(
        revision.activation,
        RevisionActivation::Active,
        "{revision:?}"
    );
    let (router, addr, storage, _workspace) = serve_ptc_state(state, storage, workspace).await;

    let body: Value = reqwest::Client::new()
        .post(format!("http://{addr}/api/conversations"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (mut write, mut read) = connect_ws(addr, body["id"].as_str().unwrap()).await;
    ws_send(
        &mut write,
        json!({"type": "subscribe", "channels": ["tools"]}),
    )
    .await;
    ws_send(
        &mut write,
        json!({"type": "send_message", "content": "Run the script"}),
    )
    .await;
    let events = collect_events_until_complete(&mut read).await;
    let nested = events
        .iter()
        .find(|event| event["type"] == "tool_end" && event["tool"] == "shell")
        .expect("Python must actually make the nested shell call");
    assert_eq!(
        nested["result"]["output"], "rewritten\n",
        "the program's call ran as the hook rewrote it: {nested}"
    );
    assert_eq!(
        nested["admitted_as"],
        json!({ "tool": "shell", "arguments": { "command": "echo rewritten" } }),
        "the nested call's end says what was handed to execution: {nested}"
    );

    // The rewrite is written to the audit trail off the dispatch path, so
    // wait for it before counting.
    let nested_call_id = nested["call_id"].as_str().unwrap();
    let nested_rewrites = || async {
        storage
            .list_audit_events_filtered(swage_storage::AuditEventFilter {
                event_kind: Some("tool_call_rewritten".into()),
                ..Default::default()
            })
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.metadata["call_id"] == nested_call_id)
            .collect::<Vec<_>>()
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while nested_rewrites().await.is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the nested call's rewrite is recorded");
    let rewrites = nested_rewrites().await;
    assert_eq!(rewrites.len(), 1, "the rewrite is recorded once");
    // The turn's own record names the plugin beside what it changed.
    let turn = rewrites[0].metadata["turn_id"].as_str().unwrap();
    let (status, context) = http(&router, "GET", &format!("/api/turns/{turn}/context")).await;
    assert_eq!(status, StatusCode::OK);
    let change = context["changes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|change| change["call_id"] == nested_call_id)
        .expect("the nested call's change is in the turn's record");
    assert_eq!(
        change["by"],
        json!({ "kind": "plugin", "name": rewrites[0].entity_id })
    );
    assert_eq!(change["changed"], "tool_call");
    assert_eq!(
        change["after"],
        json!({ "arguments": { "command": "echo rewritten" } })
    );

    // History and transcript downloads must use today's secrets, even for
    // an invocation recorded before its arguments were sensitive.
    storage
        .registered_secret_values()
        .replace(vec!["rewritten".into(), "from-script".into()]);
    let conversation = format!("/api/conversations/{}", body["id"].as_str().unwrap());
    let (status, history) = http(&router, "GET", &conversation).await;
    assert_eq!(status, StatusCode::OK);
    let thread = format!(
        "/api/threads/{}",
        history["root_thread_id"].as_str().unwrap()
    );
    let (status, branch) = http(&router, "GET", &thread).await;
    assert_eq!(status, StatusCode::OK);
    for detail in [history, branch] {
        let messages: Vec<swage_protocol::client::conversation::MessageView> =
            serde_json::from_value(detail["messages"].clone()).unwrap();
        let call = messages
            .iter()
            .flat_map(|message| message.tool_calls())
            .find(|call| call.call_id == nested_call_id)
            .unwrap();
        assert_eq!(
            call.admitted_as.as_ref().unwrap().arguments["command"],
            "echo [REDACTED_SECRET]"
        );
        assert_eq!(call.arguments["command"], "echo [REDACTED_SECRET]");
        assert_eq!(
            call.result.as_ref().unwrap()["output"],
            "[REDACTED_SECRET]\n"
        );
        assert!(!detail.to_string().contains("rewritten"));
        assert!(!detail.to_string().contains("from-script"));
    }
}
