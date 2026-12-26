//! What Codex asks of the turn, as the shared path takes it: calls of the
//! session's tools, and leave to run a command or change files itself.
//!
//! Everything here is translation, of each request into what the turn serves
//! ([`super::super::requests`]) and of the answer into what Codex is sent.

use std::path::PathBuf;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use swage_codex::{AppServerClient, ContentItem, RequestId, ServerRequest, ToolCallResponse};
use swage_core::ToolCall;
use tokio::sync::oneshot;

use super::super::program::Task;
use super::super::requests::{ActionKind, Asked, OwnAction};

/// Put `request` to the turn, which is about `item` of Codex's work where
/// that is known. Gives what sends Codex the answer once there is one;
/// dropped before that, it takes back what was asked. A turn that is ending
/// answers nothing, and Codex is owed nothing: a stand-in answer could start
/// another model call.
pub(super) fn ask(
    task: &Task<'_>,
    client: &AppServerClient,
    request: ServerRequest,
    item: Option<&Value>,
) -> BoxFuture<'static, ()> {
    let client = client.clone();
    if request.method == "item/tool/call" {
        let (answer, answered) = oneshot::channel();
        let _ = task.asks.send(Asked::Call {
            call: tool_call(&request.params),
            answer,
        });
        return Box::pin(async move {
            if let Ok(result) = answered.await {
                let response = ToolCallResponse {
                    success: !result.is_error,
                    content_items: vec![ContentItem::text(result.content)],
                };
                respond(&client, request.id, json!(response));
            }
        });
    }
    let parts = match request.method.as_str() {
        "item/commandExecution/requestApproval" => vec![command(&request.params)],
        "item/fileChange/requestApproval" => file_change(&request.params, item),
        "item/permissions/requestApproval" => {
            vec![ActionKind::Never(
                "sandbox widening is never granted mid-turn",
            )]
        }
        _ => vec![ActionKind::Never("it is a request of a kind not known")],
    };
    let (answer, answered) = oneshot::channel();
    let _ = task.asks.send(Asked::Action {
        action: OwnAction {
            parts,
            request: json!({ "kind": request.method, "params": request.params }),
        },
        answer,
    });
    Box::pin(async move {
        let Ok(allowed) = answered.await else {
            return;
        };
        match request.method.as_str() {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                let decision = if allowed { "accept" } else { "decline" };
                respond(&client, request.id, json!({ "decision": decision }));
            }
            "item/permissions/requestApproval" => respond(
                &client,
                request.id,
                json!({"permissions": {"fileSystem": null, "network": null}, "scope": "turn"}),
            ),
            _ => {
                let _ = client.respond_error(
                    request.id,
                    -32601,
                    "request kind is outside the granted envelope",
                );
            }
        }
    })
}

/// A transport that has closed ends the turn where its events are read.
fn respond(client: &AppServerClient, id: RequestId, response: Value) {
    if let Err(error) = client.respond(id, response) {
        tracing::debug!(%error, "Codex could not be answered");
    }
}

fn tool_call(params: &Value) -> ToolCall {
    let text = |key: &str| params[key].as_str().unwrap_or_default().to_owned();
    ToolCall {
        call_id: text("callId"),
        name: text("tool"),
        arguments: params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({})),
    }
}

/// A command Codex asks to run.
///
/// Codex runs a command it has been given leave for outside its sandbox
/// where the command asks for that, and under some approval policies
/// wherever it was asked about, so every such command counts as one nothing
/// confines.
fn command(params: &Value) -> ActionKind {
    let given = |key: &str| params.get(key).filter(|value| !value.is_null());
    if given("networkApprovalContext").is_some() {
        return ActionKind::Never("network access is never granted mid-turn");
    }
    let mut shown = serde_json::Map::new();
    for (shown_as, key) in [
        ("command", "command"),
        ("cwd", "cwd"),
        ("permissions", "additionalPermissions"),
        ("justification", "reason"),
    ] {
        if let Some(value) = given(key) {
            shown.insert(shown_as.to_owned(), value.clone());
        }
    }
    if params["kind"] == "writeStdin" {
        shown.insert("input_to_running_command".to_owned(), true.into());
    }
    ActionKind::Command {
        shown: shown.into(),
        directory: given("cwd").and_then(Value::as_str).map(PathBuf::from),
        confined: false,
    }
}

/// A patch Codex asks to apply, by what it does to the files. Codex applies
/// all of a patch or none, and wherever it reaches once it has leave, its own
/// sandbox notwithstanding.
fn file_change(params: &Value, item: Option<&Value>) -> Vec<ActionKind> {
    let unknown = || {
        // Declined for the files it does not name.
        vec![ActionKind::Edit {
            paths: Vec::new(),
            shown: Value::Null,
        }]
    };
    let Some(changes) = item.and_then(|item| item["changes"].as_array()) else {
        return unknown();
    };
    if !changes.iter().all(|change| change["path"].is_string()) {
        return unknown();
    }
    let shown = |changes: &[&Value]| {
        let mut arguments = json!({ "changes": changes });
        if let Some(reason) = params.get("reason").filter(|reason| !reason.is_null()) {
            arguments["justification"] = reason.clone();
        }
        arguments
    };
    let paths = |changes: &[&Value]| -> Vec<PathBuf> {
        changes
            .iter()
            .flat_map(|change| [change.get("path"), moved_to(change)])
            // The folder Codex asks to be let write in from then on.
            .chain([params.get("grantRoot")])
            .flatten()
            .filter_map(Value::as_str)
            .map(PathBuf::from)
            .collect()
    };
    let edits: Vec<_> = changes
        .iter()
        .filter(|change| edits_a_file(change))
        .collect();
    let writes: Vec<_> = changes
        .iter()
        .filter(|change| writes_a_file(change))
        .collect();
    let mut parts = Vec::new();
    if !edits.is_empty() {
        parts.push(ActionKind::Edit {
            paths: paths(&edits),
            shown: shown(&edits),
        });
    }
    if !writes.is_empty() {
        parts.push(ActionKind::Write {
            paths: paths(&writes),
            shown: shown(&writes),
        });
    }
    if parts.is_empty() {
        return unknown();
    }
    parts
}

/// The path a change moves its file to.
fn moved_to(change: &Value) -> Option<&Value> {
    change
        .pointer("/kind/move_path")
        .filter(|path| !path.is_null())
}

fn updates_a_file(change: &Value) -> bool {
    change.pointer("/kind/type").and_then(Value::as_str) == Some("update")
}

/// Whether a change alters the text of a file that exists. One that moves the
/// file has a line saying so after its diff, and alters the text too unless
/// that line is all there is.
fn edits_a_file(change: &Value) -> bool {
    let diff = change["diff"].as_str().unwrap_or("not given");
    let only_moves = moved_to(change).is_some()
        && diff
            .rsplit_once("Moved to: ")
            .map_or(diff, |(altered, _)| altered)
            .trim()
            .is_empty();
    updates_a_file(change) && !only_moves
}

/// Whether a change creates, deletes or moves a file, or is of a kind not
/// known here.
pub(super) fn writes_a_file(change: &Value) -> bool {
    !updates_a_file(change) || moved_to(change).is_some()
}
