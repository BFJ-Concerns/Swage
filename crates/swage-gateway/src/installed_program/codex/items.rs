//! What Codex and the agents it starts do themselves, as calls of the
//! session's tools they amount to.

use serde_json::{Value, json};
use swage_agent::{OwnCall, OwnCallEnd};
use swage_protocol::client::conversation::ToolExecution;

use super::super::requests::{COMMAND_TOOL, EDIT_TOOL, WRITE_TOOL};
use super::requests::writes_a_file;

/// `item` of Codex's work as something it does itself, where it is that. A
/// call of the session's own tool is in the turn's record already, and what
/// the model says or thinks is no action.
pub(super) fn own_call(item: &Value) -> Option<OwnCall> {
    let text = |key: &str| item[key].as_str().map(str::to_owned);
    let (tool, arguments, summary) = match item["type"].as_str()? {
        "commandExecution" => (
            COMMAND_TOOL.to_owned(),
            json!({ "command": item["command"], "cwd": item["cwd"] }),
            text("command"),
        ),
        "fileChange" => {
            let changes = item["changes"].as_array().map_or(&[][..], Vec::as_slice);
            let paths: Vec<_> = changes
                .iter()
                .filter_map(|change| change["path"].as_str())
                .collect();
            let tool = if changes.iter().any(writes_a_file) {
                WRITE_TOOL
            } else {
                EDIT_TOOL
            };
            (
                tool.to_owned(),
                json!({ "changes": changes }),
                (!paths.is_empty()).then(|| paths.join(", ")),
            )
        }
        "webSearch" => (
            "web_search".to_owned(),
            json!({ "query": item["query"] }),
            text("query"),
        ),
        "mcpToolCall" => (
            text("tool")?,
            item["arguments"].clone(),
            text("server").map(|server| format!("from {server}")),
        ),
        "collabAgentToolCall" => (
            text("tool")?,
            json!({ "prompt": item["prompt"], "model": item["model"] }),
            text("prompt"),
        ),
        "imageView" => (
            "view_image".to_owned(),
            json!({ "path": item["path"] }),
            text("path"),
        ),
        "imageGeneration" => (
            "generate_image".to_owned(),
            json!({ "prompt": item["revisedPrompt"] }),
            text("revisedPrompt"),
        ),
        _ => return None,
    };
    Some(OwnCall {
        id: text("id")?,
        tool,
        arguments,
        summary,
    })
}

/// Whether `item`, just begun, already says what it does. Codex begins some
/// before it knows, and those are told once they are done.
pub(super) fn is_told_whole(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("fileChange") => item["changes"]
            .as_array()
            .is_some_and(|all| !all.is_empty()),
        Some("webSearch") => item["query"]
            .as_str()
            .is_some_and(|query| !query.is_empty()),
        Some("imageGeneration") => false,
        _ => true,
    }
}

/// How `item`, which has ended, went.
pub(super) fn ended(item: &Value) -> OwnCallEnd {
    let result = match item["type"].as_str().unwrap_or_default() {
        "commandExecution" => json!({
            "output": item["aggregatedOutput"],
            "exit_code": item["exitCode"],
        }),
        "mcpToolCall" if !item["error"].is_null() => item["error"].clone(),
        "mcpToolCall" => item["result"].clone(),
        "webSearch" => json!({ "results": item["results"] }),
        "collabAgentToolCall" => json!({ "agents": item["agentsStates"] }),
        "imageGeneration" => json!({
            "path": item["savedPath"],
            "failure": item["failure"],
        }),
        _ => json!({ "status": item["status"] }),
    };
    OwnCallEnd {
        result,
        execution: match item["status"].as_str() {
            Some("failed") => ToolExecution::failed(),
            Some("declined") => ToolExecution::refused(),
            Some("inProgress") => ToolExecution::cancelled(true),
            _ => ToolExecution::succeeded(),
        },
        duration_ms: item["durationMs"].as_u64(),
    }
}
