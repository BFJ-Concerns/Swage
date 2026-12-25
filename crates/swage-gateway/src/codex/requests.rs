//! What Codex asks of the turn while its model works: calls of the session's
//! tools, and leave to run a command or change files itself.
//!
//! Everything here is translation. A call runs, and a command or change is
//! judged, by the turn itself ([`HostedTurn`]), on the same grants, preset,
//! remembered answers and questions as any other turn's. This module says
//! which of the session's tools a request amounts to, declines what Codex is
//! never given, and records and sends the answer.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use swage_agent::{ActionReview, AgentError, HostedTurn, ProposedAction};
use swage_codex::{AppServerClient, ContentItem, RequestId, ServerRequest, ToolCallResponse};
use swage_core::ToolCall;
use tokio::sync::mpsc;

use super::confinement::may_write;
use super::record_audit;
use crate::state::AppState;
use crate::turn::GrantedReach;

/// Codex's own command runs as this tool of the session would.
pub(super) const COMMAND_TOOL: &str = "shell";
/// Codex's own patch, where it only changes files that exist.
pub(super) const EDIT_TOOL: &str = "file_edit";
/// Codex's own patch, where it creates, deletes or moves a file.
pub(super) const WRITE_TOOL: &str = "file_write";

/// One request, with what was known of it when it arrived.
pub(super) struct Asked {
    pub(super) request: ServerRequest,
    /// The model round it was made in.
    pub(super) round: usize,
    /// The item of Codex's work the request is about.
    pub(super) item: Option<Value>,
}

/// Serve the turn's requests one at a time in the order they were made,
/// until `asked` closes. An error ends the turn, and Codex is owed no answer
/// to what is left: a stand-in answer could start another model call.
pub(super) async fn serve(
    state: &AppState,
    client: &AppServerClient,
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    mut asked: mpsc::UnboundedReceiver<Asked>,
) -> Result<(), AgentError> {
    while let Some(Asked {
        request,
        round,
        item,
    }) = asked.recv().await
    {
        if request.method == "item/tool/call" {
            let response = call_tool(turn, &request.params, round).await?;
            answer(client, request.id, response);
        } else {
            answer_approval(state, client, turn, reach, request, item.as_ref()).await?;
        }
    }
    Ok(())
}

/// A transport that has closed ends the turn where its events are read.
fn answer(client: &AppServerClient, id: RequestId, response: Value) {
    if let Err(error) = client.respond(id, response) {
        tracing::debug!(%error, "Codex could not be answered");
    }
}

async fn call_tool(turn: &HostedTurn, params: &Value, round: usize) -> Result<Value, AgentError> {
    let text = |key: &str| params[key].as_str().unwrap_or_default().to_owned();
    let call = ToolCall {
        call_id: text("callId"),
        name: text("tool"),
        arguments: params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({})),
    };
    let result = turn.call_tool(&call, round).await?;
    Ok(json!(ToolCallResponse {
        success: !result.is_error,
        content_items: vec![ContentItem::text(result.content)],
    }))
}

async fn answer_approval(
    state: &AppState,
    client: &AppServerClient,
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    request: ServerRequest,
    item: Option<&Value>,
) -> Result<(), AgentError> {
    let roots = &turn.config().allowed_paths;
    let proposed = match request.method.as_str() {
        "item/commandExecution/requestApproval" => {
            command(&request.params, roots).map(|command| vec![command])
        }
        "item/fileChange/requestApproval" => writable_changes(&request.params, item, roots, reach)
            .await
            .map(|changes| file_change(&request.params, changes)),
        "item/permissions/requestApproval" => Err("sandbox widening is never granted mid-turn"),
        _ => {
            let _ = record_answer(
                state,
                turn,
                &request,
                None,
                "json_rpc_error",
                "unknown request kind",
            )
            .await;
            let _ = client.respond_error(
                request.id,
                -32601,
                "request kind is outside the granted envelope",
            );
            return Ok(());
        }
    };
    let (reviewed, review) = match proposed {
        Ok(parts) => {
            let reviewed = parts
                .iter()
                .map(|part| json!({"tool": part.tool, "arguments": part.arguments}))
                .collect();
            let mut review = turn.review_all(parts).await?;
            // The person may have taken their time, and the folder's access
            // may have changed meanwhile.
            if request.method == "item/fileChange/requestApproval"
                && matches!(review, ActionReview::Allowed(_))
                && let Err(reason) = writable_changes(&request.params, item, roots, reach).await
            {
                review = ActionReview::Declined(reason.to_owned());
            }
            (Some(reviewed), review)
        }
        Err(reason) => (None, ActionReview::Declined(reason.to_owned())),
    };
    let (allowed, reason) = match &review {
        ActionReview::Allowed(reason) => (true, reason),
        ActionReview::Declined(reason) => (false, reason),
    };
    let decision = if allowed { "accept" } else { "decline" };
    // A Stop that came while the request was judged is owed to the person
    // before any answer is to Codex, which would act on a leave at once.
    let recorded = tokio::select! {
        biased;
        () = turn.stopped() => return Err(AgentError::Cancelled),
        recorded = record_answer(state, turn, &request, reviewed, decision, reason) => recorded,
    };
    if turn.is_stopped() {
        return Err(AgentError::Cancelled);
    }
    // An approval without a durable audit record would make this path less
    // strict than a call the session runs itself, so a failed write narrows
    // the answer to a refusal.
    let decision = if recorded { decision } else { "decline" };
    let response = if request.method == "item/permissions/requestApproval" {
        json!({"permissions":{"fileSystem":null,"network":null},"scope":"turn"})
    } else {
        json!({ "decision": decision })
    };
    answer(client, request.id, response);
    Ok(())
}

/// A command Codex asks to run, as a call of the session's shell.
///
/// Codex runs a command it has been given leave for outside its sandbox
/// where the command asks for that, and under some approval policies
/// wherever it was asked about, so every such command counts as one nothing
/// confines.
fn command(params: &Value, roots: &[PathBuf]) -> Result<ProposedAction, &'static str> {
    let given = |key: &str| params.get(key).filter(|value| !value.is_null());
    if given("cwd")
        .and_then(Value::as_str)
        .is_some_and(|cwd| path_within(Path::new(cwd), roots).is_none())
    {
        return Err("the command would run outside the workspace");
    }
    if given("networkApprovalContext").is_some() {
        return Err("network access is never granted mid-turn");
    }
    let mut arguments = serde_json::Map::new();
    for (shown_as, key) in [
        ("command", "command"),
        ("cwd", "cwd"),
        ("permissions", "additionalPermissions"),
        ("justification", "reason"),
    ] {
        if let Some(value) = given(key) {
            arguments.insert(shown_as.to_owned(), value.clone());
        }
    }
    let to_terminal = params["kind"] == "writeStdin";
    if to_terminal {
        arguments.insert("input_to_running_command".to_owned(), true.into());
    }
    Ok(ProposedAction {
        tool: COMMAND_TOOL.to_owned(),
        arguments: arguments.into(),
        confined: false,
        note: Some(
            "Codex runs the command itself. A command you allow may run outside its sandbox."
                .to_owned(),
        ),
    })
}

/// A patch Codex asks to apply, as the calls of the session's file tools it
/// amounts to. Codex applies all of a patch or none, so one that edits a file
/// and creates another is both tools' to allow.
fn file_change(params: &Value, changes: &[Value]) -> Vec<ProposedAction> {
    let shown = |changes: Vec<&Value>| {
        let mut arguments = json!({ "changes": changes });
        if let Some(reason) = params.get("reason").filter(|reason| !reason.is_null()) {
            arguments["justification"] = reason.clone();
        }
        arguments
    };
    let mut parts: Vec<_> = [
        (EDIT_TOOL, edits_a_file as fn(&Value) -> bool),
        (WRITE_TOOL, writes_a_file),
    ]
    .into_iter()
    .filter_map(|(tool, part)| {
        let changes: Vec<_> = changes.iter().filter(|change| part(change)).collect();
        (!changes.is_empty()).then(|| ProposedAction {
            tool: tool.to_owned(),
            arguments: shown(changes),
            confined: true,
            note: None,
        })
    })
    .collect();
    if let [edits, writes] = parts.as_mut_slice() {
        let note = |rest: &str| {
            Some(format!(
                "This is one part of a change Codex makes whole or not at all. The change also {rest}."
            ))
        };
        edits.note = note("creates, deletes or moves files");
        writes.note = note("edits files");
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
fn writes_a_file(change: &Value) -> bool {
    !updates_a_file(change) || moved_to(change).is_some()
}

/// The changes of the patch `params` asks about, where every path it touches
/// lies in the workspace and somewhere the session may write as the record
/// stands now, or may once the person has said yes to the change. Codex
/// applies a patch it is given leave for wherever it reaches, its own sandbox
/// notwithstanding.
async fn writable_changes<'a>(
    params: &Value,
    item: Option<&'a Value>,
    roots: &[PathBuf],
    reach: Option<&dyn GrantedReach>,
) -> Result<&'a [Value], &'static str> {
    let granted = reach.ok_or("the session's files are on another machine")?;
    let reach = granted.reach().await.map_err(|error| {
        tracing::warn!(%error, "cannot settle where a Codex patch may write");
        "where the session may write could not be settled"
    })?;
    let changes = item
        .and_then(|item| item["changes"].as_array())
        .filter(|changes| {
            !changes.is_empty() && changes.iter().all(|change| change["path"].is_string())
        })
        .ok_or("the files the change would touch are not known")?;
    let touched: Vec<_> = changes
        .iter()
        .flat_map(|change| [change.get("path"), moved_to(change)])
        .chain([params.get("grantRoot").filter(|root| !root.is_null())])
        .flatten()
        .map(|path| {
            path.as_str()
                .and_then(|path| path_within(Path::new(path), roots))
                .ok_or("the change reaches outside the workspace")
        })
        .collect::<Result<_, _>>()?;
    for path in touched {
        if !may_write(&reach, &path) && !granted.a_yes_opens(&path).await {
            return Err("the change reaches a place the session may only read");
        }
    }
    Ok(changes)
}

/// `path` with its links resolved, where it lies in one of `roots`.
pub(super) fn path_within(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    roots
        .iter()
        .find_map(|root| crate::tool::workspace::validate_path(root, path).ok())
}

/// Record what was asked and how it was answered, before it is answered.
/// Whether the record was written.
async fn record_answer(
    state: &AppState,
    turn: &HostedTurn,
    request: &ServerRequest,
    reviewed: Option<Value>,
    decision: &str,
    reason: &str,
) -> bool {
    let execution = turn.execution();
    record_audit(
        &state.storage,
        execution.session_id,
        execution.turn_id,
        "codex_approval",
        reason,
        json!({
            "request_kind": request.method,
            "request": request.params,
            "reviewed_as": reviewed,
            "decision": decision,
            "reason": reason,
        }),
    )
    .await
    .inspect_err(|error| tracing::warn!(%error, "failed to record the answer to a Codex request"))
    .is_ok()
}
