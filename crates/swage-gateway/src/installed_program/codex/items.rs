//! What Codex and the agents it starts do themselves, as calls of the
//! session's tools they amount to.
//!
//! Most of it Codex announces as items. A command its sandbox stopped as it
//! started, and a patch it could not apply, it does not: those are known by
//! the call its model made and the answer it was given ([`super::work`]).

use serde_json::{Value, json};
use swage_agent::{OwnCall, OwnCallEnd};
use swage_protocol::client::conversation::{
    ToolCompletion, ToolExecution, ToolExecutionStage, ToolOutcome,
};

use super::super::requests::{COMMAND_TOOL, EDIT_TOOL, WRITE_TOOL};
use super::requests::writes_a_file;
use super::work::{Piece, Told};
use crate::installed_program::program::Heard;

/// What to tell the turn, which works on the thread `ours`, of `told`, where
/// it is anything yet.
pub(super) fn heard(told: &Told, ours: &str) -> Option<Heard> {
    match told {
        Told::Began(piece) if is_told_whole(&piece.item) => call_of(piece, ours).map(Heard::Began),
        Told::Began(_) => None,
        Told::Over(piece) => Some(over(piece, ours)),
    }
}

/// `piece` as something Codex does itself, where it is that. Codex names what
/// it does on each thread by itself, so what an agent does on another than
/// `ours` goes by its thread's id too.
fn call_of(piece: &Piece, ours: &str) -> Option<OwnCall> {
    let mut call = own_call(&piece.item)?;
    call.id = action_id(call.id, &piece.thread_id, ours);
    Some(call)
}

/// An approval and the item reporting its outcome must name the same
/// action, even if another Codex thread reuses the item id.
pub(super) fn action_id(id: String, thread: &Value, ours: &str) -> String {
    match thread.as_str() {
        Some(thread) if thread != ours => format!("{thread}/{id}"),
        _ => id,
    }
}

/// `piece` of Codex's work, which is over.
fn over(piece: &Piece, ours: &str) -> Heard {
    match call_of(piece, ours) {
        Some(call) => Heard::Did {
            call,
            end: ended(&piece.item),
            item: piece.recorded(),
        },
        None => noted(piece),
    }
}

fn noted(piece: &Piece) -> Heard {
    Heard::Noted {
        kind: piece.summary().to_owned(),
        item: piece.recorded(),
    }
}

/// `piece` of Codex's work, which had not ended when the turn did and was
/// told to stop with it, and which Codex has told no end of. `stopped` is
/// whether Codex says that nothing of its thread goes on. Only then is it
/// shown as stopped. What its model had only called for was never begun.
pub(super) fn cut_off(piece: &Piece, ours: &str, stopped: bool) -> Heard {
    if piece.is_bare_call() {
        return noted(piece);
    }
    let mut told = over(piece, ours);
    if let Heard::Did { end, .. } = &mut told {
        if stopped {
            end.execution = ToolExecution::cancelled(true);
        } else {
            end.execution = NOT_KNOWN;
            if let Value::Object(result) = &mut end.result {
                result.insert("note".to_owned(), MAY_GO_ON.into());
            }
        }
    }
    told
}

/// `ended` as Codex told of it while its turn was being stopped. Codex tells
/// of a command that failed by itself and of one it ended in the same words,
/// so what failed is taken for stopped where Codex says that it stopped its
/// thread. Anything else was done or declined before it could be, or failed
/// where nothing says that it was stopped.
pub(super) fn ended_as_stopped(mut ended: Heard, stopped: bool) -> Heard {
    if stopped
        && let Heard::Did { end, .. } = &mut ended
        && end.execution.outcome == ToolOutcome::Failed
    {
        end.execution = ToolExecution::cancelled(true);
    }
    ended
}

/// How something ended that Codex did not say it had stopped.
const NOT_KNOWN: ToolExecution = ToolExecution {
    outcome: ToolOutcome::Cancelled,
    stage: ToolExecutionStage::Unknown,
    completion: ToolCompletion::Unknown,
};

const MAY_GO_ON: &str =
    "Codex did not confirm that this was stopped with its turn, so it may still be running.";

/// `item` of Codex's work as something it does itself, where it is that. A
/// call of the session's own tool is in the turn's record already, and what
/// the model says or thinks is no action.
fn own_call(item: &Value) -> Option<OwnCall> {
    if item.get("call_id").is_some() {
        return bare_call(item);
    }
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

/// A call Codex's model made that no item showed, where it is a command or a
/// patch: Codex's other tools do nothing on the machine.
fn bare_call(item: &Value) -> Option<OwnCall> {
    // A function's arguments come as the text of a JSON object.
    let arguments: Value = item["arguments"]
        .as_str()
        .and_then(|arguments| serde_json::from_str(arguments).ok())
        .unwrap_or_default();
    let id = item["call_id"].as_str()?.to_owned();
    let command = |command: &Value, cwd: &Value| OwnCall {
        id: id.clone(),
        tool: COMMAND_TOOL.to_owned(),
        arguments: json!({ "command": command, "cwd": cwd }),
        summary: match command {
            Value::Array(words) => {
                let words: Vec<_> = words.iter().filter_map(Value::as_str).collect();
                Some(words.join(" "))
            }
            command => command.as_str().map(str::to_owned),
        },
    };
    if item["type"] == "local_shell_call" {
        let action = &item["action"];
        return Some(command(&action["command"], &action["working_directory"]));
    }
    match item["name"].as_str()? {
        "exec_command" => Some(command(&arguments["cmd"], &arguments["workdir"])),
        "shell" | "shell_command" => Some(command(&arguments["command"], &arguments["workdir"])),
        "apply_patch" => {
            let patch = item["input"].as_str().or(arguments["input"].as_str())?;
            let after = |line: &str, begins: &[&str]| {
                begins
                    .iter()
                    .find_map(|begins| line.strip_prefix(begins))
                    .map(str::to_owned)
            };
            let writes = ["*** Add File: ", "*** Delete File: ", "*** Move to: "];
            let paths: Vec<_> = patch
                .lines()
                .filter_map(|line| after(line, &writes).or(after(line, &["*** Update File: "])))
                .collect();
            let writes = patch.lines().any(|line| after(line, &writes).is_some());
            Some(OwnCall {
                id,
                tool: if writes { WRITE_TOOL } else { EDIT_TOOL }.to_owned(),
                arguments: json!({ "patch": patch }),
                summary: (!paths.is_empty()).then(|| paths.join(", ")),
            })
        }
        _ => None,
    }
}

/// Whether `item`, just begun, already says what it does. Codex begins some
/// before it knows, and a patch while its model still adds to it, and those
/// are told once they are done.
fn is_told_whole(item: &Value) -> bool {
    match item["type"].as_str() {
        Some("webSearch") => item["query"]
            .as_str()
            .is_some_and(|query| !query.is_empty()),
        Some("fileChange" | "imageGeneration") => false,
        _ => true,
    }
}

/// How `item`, which has ended, went.
fn ended(item: &Value) -> OwnCallEnd {
    // One that Codex carried out, it announced.
    if item.get("call_id").is_some() {
        return OwnCallEnd {
            result: json!({ "output": item["output"] }),
            execution: ToolExecution::failed(),
            duration_ms: None,
        };
    }
    let result = match item["type"].as_str().unwrap_or_default() {
        "commandExecution" => json!({
            // One left running has only what its model was told of it.
            "output": item.get("aggregatedOutput").filter(|output| !output.is_null())
                .or_else(|| item.get("output")),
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
