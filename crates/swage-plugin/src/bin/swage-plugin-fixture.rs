//! A plugin process for the kernel's tests, and the reference for writing
//! one: it connects to the socket named in `SWAGE_PLUGIN_SOCKET`, announces
//! its tools, answers each `invoke`, and makes host calls through the
//! gateway. Its tools: `echo` returns its params; `count` returns how many
//! times it has been called in this process (state a session keeps);
//! `call` runs the session tool named by `params.tool` through the host;
//! `log` writes `params.message` to the host's log; `reach` asks the egress
//! proxy it was given for `params.host` at `params.port` and returns the
//! proxy's answer; `reach_and_hang` asks the same, holds the connection
//! and never answers; `hang` never answers;
//! `exit` ends the process mid-call; `disconnect` drops the connection and
//! keeps running. With `--stop-file <path>` it writes
//! the reason it was stopped for to that path before exiting.

use std::collections::HashMap;

use serde_json::{Value, json};
use swage_protocol::plugin::{
    PLUGIN_SOCKET_ENV, PluginHostReply, PluginProcessMessage, PluginProcessRequest,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Mutex, mpsc, oneshot};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let stop_file = {
        let mut args = std::env::args().skip(1);
        let mut stop_file = None;
        while let Some(arg) = args.next() {
            if arg == "--stop-file" {
                stop_file = args.next();
            }
        }
        stop_file
    };
    let socket = std::env::var(PLUGIN_SOCKET_ENV).expect("SWAGE_PLUGIN_SOCKET names the socket");
    let stream = UnixStream::connect(&socket)
        .await
        .expect("the gateway's socket accepts");
    let (read_half, mut write_half) = stream.into_split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<PluginProcessMessage>();
    tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            let mut line = serde_json::to_string(&message).expect("a message serialises");
            line.push('\n');
            if write_half.write_all(line.as_bytes()).await.is_err() {
                return;
            }
            let _ = write_half.flush().await;
        }
    });
    out_tx
        .send(PluginProcessMessage::Ready {
            tools: [
                "echo",
                "count",
                "call",
                "log",
                "progress",
                "progress_burst",
                "reach",
                "reach_and_hang",
                "hang",
                "exit",
                "disconnect",
                "position",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        })
        .expect("the writer is up");

    let state = std::sync::Arc::new(Mutex::new(FixtureState::default()));
    let mut lines = BufReader::new(read_half).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let request: PluginProcessRequest = match serde_json::from_str(&line) {
            Ok(request) => request,
            Err(error) => {
                eprintln!("fixture: unreadable request: {error}");
                continue;
            }
        };
        match request {
            PluginProcessRequest::Invoke { tool, .. } if tool == "disconnect" => {
                // Closing both halves of the socket, the process stays up
                // with nothing to talk to.
                drop(lines);
                drop(out_tx);
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
                }
            }
            PluginProcessRequest::Invoke {
                id,
                tool,
                params,
                context,
            } => {
                let out_tx = out_tx.clone();
                let state = std::sync::Arc::clone(&state);
                tokio::spawn(async move {
                    let message = if tool == "position" {
                        Some(PluginProcessMessage::Result {
                            id,
                            value: serde_json::to_value(context).expect("context serialises"),
                        })
                    } else {
                        serve(&id, &tool, params, &out_tx, &state).await
                    };
                    if let Some(message) = message {
                        let _ = out_tx.send(message);
                    }
                });
            }
            PluginProcessRequest::Reply { id, reply } => {
                if let Some(waiting) = state.lock().await.calls.remove(&id) {
                    let _ = waiting.send(reply);
                }
            }
            PluginProcessRequest::Stop { reason } => {
                if let Some(path) = &stop_file {
                    std::fs::write(path, format!("{reason:?}")).expect("the stop file is writable");
                }
                return;
            }
        }
    }
}

#[derive(Default)]
struct FixtureState {
    count: u64,
    calls: HashMap<String, oneshot::Sender<PluginHostReply>>,
}

/// A host call: send it, await the gateway's reply.
async fn host_call(
    invocation: &str,
    name: &str,
    payload: Value,
    out_tx: &mpsc::UnboundedSender<PluginProcessMessage>,
    state: &Mutex<FixtureState>,
) -> PluginHostReply {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = format!(
        "{invocation}:{name}:{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let (reply_tx, reply_rx) = oneshot::channel();
    state.lock().await.calls.insert(id.clone(), reply_tx);
    let _ = out_tx.send(PluginProcessMessage::Call {
        id,
        invocation: invocation.to_owned(),
        name: name.to_owned(),
        payload,
    });
    reply_rx.await.unwrap_or(PluginHostReply {
        ok: false,
        value: None,
        error: None,
    })
}

async fn serve(
    id: &str,
    tool: &str,
    params: Value,
    out_tx: &mpsc::UnboundedSender<PluginProcessMessage>,
    state: &Mutex<FixtureState>,
) -> Option<PluginProcessMessage> {
    let result = |value: Value| PluginProcessMessage::Result {
        id: id.to_owned(),
        value,
    };
    match tool {
        "echo" => Some(result(params)),
        "count" => {
            let mut state = state.lock().await;
            state.count += 1;
            Some(result(
                json!({ "count": state.count, "pid": std::process::id() }),
            ))
        }
        "call" => {
            let name = params["tool"].as_str().unwrap_or_default().to_owned();
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let reply = host_call(
                id,
                "callTool",
                json!({ "name": name, "arguments": arguments }),
                out_tx,
                state,
            )
            .await;
            Some(if reply.ok {
                result(json!({ "ran": reply.value }))
            } else {
                let error =
                    reply
                        .error
                        .unwrap_or_else(|| swage_protocol::plugin::PluginHostCallError {
                            name: "HostUnavailableError".into(),
                            message: "no reply".into(),
                        });
                result(json!({ "refused": format!("{}: {}", error.name, error.message) }))
            })
        }
        "log" => {
            let message = params["message"].as_str().unwrap_or_default().to_owned();
            let reply = host_call(id, "log", json!(message), out_tx, state).await;
            Some(result(json!({ "logged": reply.ok })))
        }
        "progress" => {
            let message = params["message"].as_str().unwrap_or_default().to_owned();
            let reply = host_call(id, "progress", json!(message), out_tx, state).await;
            Some(result(json!({ "told": reply.ok })))
        }
        // Reports 1 to `count` without waiting for an answer in between.
        "progress_burst" => {
            let mut answers = Vec::new();
            for n in 1..=params["count"].as_u64().unwrap_or_default() {
                let call = format!("{id}:progress_burst:{n}");
                let (reply_tx, reply_rx) = oneshot::channel();
                state.lock().await.calls.insert(call.clone(), reply_tx);
                let _ = out_tx.send(PluginProcessMessage::Call {
                    id: call,
                    invocation: id.to_owned(),
                    name: "progress".to_owned(),
                    payload: json!(n.to_string()),
                });
                answers.push(reply_rx);
            }
            for answer in answers {
                let _ = answer.await;
            }
            Some(result(json!(null)))
        }
        "reach" | "reach_and_hang" => {
            let socket = std::env::var(swage_sandbox::egress::EGRESS_SOCKET_ENV)
                .expect("SWAGE_EGRESS_SOCKET names the proxy");
            let mut proxy = UnixStream::connect(socket)
                .await
                .expect("the proxy accepts");
            let host = params["host"].as_str().unwrap_or_default();
            let ask = format!("CONNECT {host}:{} HTTP/1.1\r\n\r\n", params["port"]);
            proxy
                .write_all(ask.as_bytes())
                .await
                .expect("the proxy reads");
            let mut answer = String::new();
            let mut proxy = BufReader::new(proxy);
            proxy
                .read_line(&mut answer)
                .await
                .expect("the proxy answers");
            if tool == "reach_and_hang" {
                std::future::pending::<()>().await;
            }
            Some(result(json!(answer)))
        }
        "hang" => None,
        "exit" => std::process::exit(3),
        other => Some(PluginProcessMessage::Failure {
            id: id.to_owned(),
            name: "UnknownToolError".into(),
            message: format!("the fixture serves no tool named '{other}'"),
        }),
    }
}
