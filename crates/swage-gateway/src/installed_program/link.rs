//! The session's tools, served to a maker's program for the length of one
//! run of it.
//!
//! A program takes tools from outside itself over the Model Context Protocol,
//! so the turn serves its own on a loopback port the system picks, behind a
//! bearer token made for the run and known to that program alone. What the
//! program asked for and never took goes with the link, so none of it can
//! reach a later run. It decides nothing: a call goes to the turn
//! and its answer comes back.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use serde_json::{Value, json};
use swage_core::ToolCall;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::program::{Failure, Task};
use super::requests::{Asked, Caller, Finished};

/// What the program knows the tools' server by. Its model may see the name
/// beside each tool's.
pub(super) const SERVER_NAME: &str = "session";

/// The protocol version offered to a program that names none.
const PROTOCOL_VERSION: &str = "2025-06-18";

/// The most a call may carry. The tools bound their own arguments.
const REQUEST_LIMIT: usize = 64 * 1024 * 1024;

/// Where a program reaches the session's tools while it runs.
pub(super) struct ToolLink {
    pub(super) url: String,
    /// The value of the `Authorization` header the program sends.
    pub(super) authorization: String,
    calls: Arc<Calls>,
    server: JoinHandle<()>,
}

impl Drop for ToolLink {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// The turn's end of the link: where calls go, and results waiting for the
/// call they answer.
struct Calls {
    asks: mpsc::UnboundedSender<Asked>,
    ready: Mutex<Vec<ReadyResult>>,
}

struct ReadyResult {
    tool: String,
    arguments: Value,
    result: Finished,
}

#[derive(Clone)]
struct Served {
    authorization: Arc<str>,
    tools: Arc<Vec<Value>>,
    calls: Arc<Calls>,
}

impl ToolLink {
    /// Serve `tools`, given as the turn's dispatcher defines them, sending
    /// each call to `asks`.
    pub(super) async fn open(
        tools: Vec<Value>,
        asks: mpsc::UnboundedSender<Asked>,
    ) -> std::io::Result<Self> {
        let tools = Arc::new(
            tools
                .into_iter()
                .map(|tool| {
                    json!({
                        "name": tool["name"],
                        "description": tool["description"],
                        "inputSchema": tool["parameters"],
                    })
                })
                .collect::<Vec<_>>(),
        );
        let authorization = format!(
            "Bearer {:032x}{:032x}",
            rand::random::<u128>(),
            rand::random::<u128>()
        );
        let calls = Arc::new(Calls {
            asks,
            ready: Mutex::default(),
        });
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let router = Router::new()
            .route("/mcp", post(serve))
            .layer(DefaultBodyLimit::max(REQUEST_LIMIT))
            .with_state(Served {
                authorization: authorization.as_str().into(),
                tools,
                calls: Arc::clone(&calls),
            });
        let server = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                tracing::warn!(%error, "the session's tools stopped being served to a program");
            }
        });
        Ok(Self {
            url,
            authorization,
            calls,
            server,
        })
    }

    /// Serve the tools of `task` for one run of its program.
    pub(super) async fn for_task(task: &Task<'_>) -> Result<Self, Failure> {
        Self::open(task.tools.to_vec(), task.asks.clone())
            .await
            .map_err(|error| {
                Failure::NotReady(format!(
                    "the session's tools could not be served to it: {error}"
                ))
            })
    }

    /// Run a call before the program makes it, and keep the result for when
    /// it does. A program that limits how long a call may take, and not how
    /// long it waits for leave to make one, is given leave once the result
    /// is there: a tool may work, or wait on the person, for as long as it
    /// needs. Whether the turn answered.
    pub(super) async fn run_ahead(&self, call: ToolCall) -> bool {
        let (tool, arguments) = (call.name.clone(), call.arguments.clone());
        let Some(result) = self.calls.ask(call).await else {
            return false;
        };
        self.calls.ready.lock().await.push(ReadyResult {
            tool,
            arguments,
            result,
        });
        true
    }
}

impl Calls {
    async fn ask(&self, call: ToolCall) -> Option<Finished> {
        let (answer, answered) = oneshot::channel();
        self.asks
            .send(Asked::Call {
                call,
                by: Caller::Turn,
                answer,
            })
            .ok()?;
        answered.await.ok()
    }

    async fn take_ready(&self, call: &ToolCall) -> Option<Finished> {
        let mut ready = self.ready.lock().await;
        // A program may write the arguments another way in the call than
        // where it asked leave. The result is still that call's: running it
        // again would do it twice.
        let of_tool = |kept: &ReadyResult| kept.tool == call.name;
        let at = ready
            .iter()
            .position(|kept| of_tool(kept) && kept.arguments == call.arguments)
            .or_else(|| ready.iter().position(of_tool))?;
        Some(ready.remove(at).result)
    }
}

fn authorised(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .is_some_and(|given| given.as_bytes() == expected.as_bytes())
}

/// Answer one message of the Model Context Protocol's HTTP transport. Every
/// answer is a single JSON body: the server starts nothing of its own, so it
/// offers no stream to listen on.
async fn serve(State(served): State<Served>, headers: HeaderMap, body: Bytes) -> Response {
    if !authorised(&headers, &served.authorization) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return failure(&Value::Null, -32700, "the message is not JSON");
    };
    let Some(id) = message.get("id").filter(|id| !id.is_null()) else {
        // A notification, which is owed no answer.
        return StatusCode::ACCEPTED.into_response();
    };
    let params = &message["params"];
    let result = match message["method"].as_str().unwrap_or_default() {
        "initialize" => json!({
            "protocolVersion": params["protocolVersion"].as_str().unwrap_or(PROTOCOL_VERSION),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
        }),
        "ping" => json!({}),
        "tools/list" => json!({ "tools": *served.tools }),
        "tools/call" => {
            let Some(name) = params["name"].as_str() else {
                return failure(id, -32602, "the call names no tool");
            };
            let call = ToolCall {
                // Claude Code sends its model's own id for the call.
                call_id: params["_meta"]["claudecode/toolUseId"]
                    .as_str()
                    .map_or_else(|| Uuid::new_v4().to_string(), str::to_owned),
                name: name.to_owned(),
                arguments: params
                    .get("arguments")
                    .filter(|arguments| !arguments.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            };
            let result = match served.calls.take_ready(&call).await {
                Some(result) => Some(result),
                None => served.calls.ask(call).await,
            };
            // A turn that is ending answers no more calls.
            let Some(result) = result.map(Finished::hand_over) else {
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            };
            let mut content = vec![json!({ "type": "text", "text": result.content })];
            content.extend(result.images.into_iter().filter_map(|image| {
                Some(json!({
                    "type": "image", "data": image.data?, "mimeType": image.media_type,
                }))
            }));
            json!({ "content": content, "isError": result.is_error })
        }
        _ => return failure(id, -32601, "the server has no such method"),
    };
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn failure(id: &Value, code: i32, message: &str) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }))
        .into_response()
}
