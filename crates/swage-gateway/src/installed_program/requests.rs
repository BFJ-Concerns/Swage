//! What a maker's program asks of the turn while its model works: calls of
//! the session's tools, and leave to do something itself.
//!
//! Everything here is translation. A call runs, and an action is judged, by
//! the turn ([`HostedTurn`]), on the same grants, preset, remembered answers
//! and questions as any other turn's. This module says which of the
//! session's tools an action amounts to and what it needs that the session
//! may lack, declines what amounts to none, and records the answer before it
//! is given.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use serde_json::{Value, json};
use swage_agent::{ActionReview, AgentError, HostedToolResult, HostedTurn, ProposedAction};
use swage_core::ToolCall;
use swage_protocol::client::question::LocationAccess;
use swage_sandbox::SandboxConfig;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::reach;
use super::record_audit;
use crate::state::AppState;
use crate::turn::{GrantedReach, ProgramAction, resolved};

/// One request, and where its answer goes. A request left unanswered is one
/// whose turn is ending.
pub(super) enum Asked {
    /// A call of one of the session's tools.
    Call {
        call: ToolCall,
        answer: oneshot::Sender<HostedToolResult>,
    },
    /// Leave for something the program would carry out itself.
    Action {
        action: OwnAction,
        answer: oneshot::Sender<bool>,
    },
}

/// Something a program would carry out itself.
pub(super) struct OwnAction {
    pub(super) kind: ActionKind,
    /// The program's name for it.
    pub(super) id: String,
    /// The request as the program made it, for the record.
    pub(super) request: Value,
}

pub(super) enum ActionKind {
    Command {
        /// What the person is shown of it.
        shown: Value,
        /// Whether the program's own sandbox holds the command to the
        /// session's roots.
        confined: bool,
    },
    Read {
        paths: Vec<PathBuf>,
    },
    /// Writing files that may or may not exist.
    Write {
        paths: Vec<PathBuf>,
        shown: Value,
    },
    /// Changing files that exist.
    Edit {
        paths: Vec<PathBuf>,
        shown: Value,
    },
    /// Reading or changing files the program keeps for itself.
    OwnBusiness,
    /// Anything no tool of the session stands for.
    Other,
}

/// What the turn has taken up of a program's requests.
#[derive(Default)]
pub(super) struct TakenUp {
    /// Whether it took up any: a call, or an action the program may have
    /// gone ahead with.
    pub(super) any: AtomicBool,
    /// How many were calls of the session's tools.
    pub(super) calls: AtomicU32,
}

/// Serve the turn's requests one at a time in the order they were made,
/// until `closing`. One being served by then is seen to its end; any left
/// after it was asked by a program that has gone. An error ends the turn.
pub(super) async fn serve(
    state: &AppState,
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    round: usize,
    taken_up: &TakenUp,
    closing: &CancellationToken,
    asked: &mut mpsc::UnboundedReceiver<Asked>,
) -> Result<(), AgentError> {
    loop {
        let next = tokio::select! {
            biased;
            () = closing.cancelled() => None,
            next = asked.recv() => next,
        };
        let Some(next) = next else {
            return Ok(());
        };
        taken_up.any.store(true, Ordering::Relaxed);
        match next {
            Asked::Call { call, answer } => {
                taken_up.calls.fetch_add(1, Ordering::Relaxed);
                // The program may have given up on the call meanwhile.
                let _ = answer.send(turn.call_tool(&call, round).await?);
            }
            Asked::Action { action, answer } => {
                let _ = answer.send(judge(state, turn, reach, action).await?);
            }
        }
    }
}

/// Whether the program may go ahead with `action`.
async fn judge(
    state: &AppState,
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    action: OwnAction,
) -> Result<bool, AgentError> {
    let OwnAction { kind, id, request } = action;
    let (reviewed, review) = if matches!(kind, ActionKind::OwnBusiness) {
        let reason = "it is a file the program keeps for itself";
        (None, ActionReview::Allowed(reason.to_owned()))
    } else {
        judge_as_the_session_s(turn, reach, &id, &kind).await?
    };
    let (allowed, reason) = match &review {
        ActionReview::Allowed(reason) => (true, reason),
        ActionReview::Declined(reason) => (false, reason),
    };
    // An action allowed without a durable record would make this path less
    // strict than a call the session runs itself.
    let recorded = record_audit(
        &state.storage,
        turn.execution(),
        "installed_program_action",
        reason,
        json!({
            "request": request,
            "reviewed_as": reviewed,
            "allowed": allowed,
            "reason": reason,
        }),
    )
    .await
    .inspect_err(|error| {
        tracing::warn!(%error, "failed to record the answer to a maker's program");
    })
    .is_ok();
    Ok(allowed && recorded)
}

/// What a file action does to its files.
type Opens = fn(&SandboxConfig, &Path) -> bool;

/// Judge `kind` as the call of the session's tool it amounts to, which comes
/// with the review as the record has it. The program says which files it
/// would touch, and that names them: one the session does not have is had as
/// the session's own tools would have it. A command its sandbox does not
/// hold to what the session may reach waits for the yes that running outside
/// Swage's limits does.
async fn judge_as_the_session_s(
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    id: &str,
    kind: &ActionKind,
) -> Result<(Option<Value>, ActionReview), AgentError> {
    let declined = |reason: &str| ActionReview::Declined(reason.to_owned());
    // The program works on this machine alone.
    let Some(reach) = reach else {
        let reason = "the session's commands and files are on another machine";
        return Ok((None, declined(reason)));
    };
    let roots = &turn.config().allowed_paths;
    let (tool, arguments, files) = match kind {
        ActionKind::Command { shown, .. } => ("shell", shown.clone(), None),
        ActionKind::Read { paths } => (
            "file_read",
            json!({ "path": paths.first() }),
            Some((paths, LocationAccess::Read, reach::may_read as Opens)),
        ),
        ActionKind::Write { paths, shown } => (
            "file_write",
            shown.clone(),
            Some((paths, LocationAccess::Write, reach::may_write as Opens)),
        ),
        ActionKind::Edit { paths, shown } => (
            "file_edit",
            shown.clone(),
            Some((paths, LocationAccess::Write, reach::may_write as Opens)),
        ),
        ActionKind::OwnBusiness | ActionKind::Other => {
            return Ok((None, declined("it is nothing a tool of the session does")));
        }
    };
    let reviewed = Some(json!({ "tool": tool, "arguments": arguments }));
    let Some(action) = ProgramAction::new(turn, reach, tool, id, arguments.clone()) else {
        return Ok((reviewed, declined("the session has no tool that does this")));
    };
    if let Err(error) = action.have_the_tool().await? {
        return Ok((reviewed, ActionReview::Declined(error.to_string())));
    }
    let mut touched = Vec::new();
    if let Some((paths, access, opens)) = files {
        let resolved: Option<Vec<_>> = paths
            .iter()
            .map(|path| resolved(path, &turn.config().working_directory))
            .collect();
        let Some(files) = resolved.filter(|files| !files.is_empty()) else {
            return Ok((reviewed, declined("the files it would touch are not known")));
        };
        if let Err(error) = action.have_files(&files, access, opens).await? {
            return Ok((reviewed, ActionReview::Declined(error.to_string())));
        }
        touched = files;
    }
    // The program's sandbox opens every root whole, however little of one the
    // session may write in by now.
    let stays_held = async || {
        matches!(kind, ActionKind::Command { confined: true, .. })
            && (action.reach_now().await).is_ok_and(|now| reach::holds_whole(&now, roots))
    };
    let held = stays_held().await;
    let review = turn
        .review(ProposedAction {
            id: id.to_owned(),
            tool: tool.to_owned(),
            arguments,
            confined: true,
            note: None,
        })
        .await?;
    if matches!(review, ActionReview::Declined(_)) {
        return Ok((reviewed, review));
    }
    // The program goes ahead on this answer alone, and what the session may
    // touch can have narrowed while the person thought.
    let narrowed = match files {
        Some((_, access, opens)) => !action.still_open(&touched, access, opens).await,
        None => held && !stays_held().await,
    };
    if narrowed {
        let reason = "what the session may reach narrowed while it was reviewed";
        return Ok((reviewed, declined(reason)));
    }
    if files.is_none()
        && !held
        && let Err(error) = action.run_unconfined().await?
    {
        return Ok((reviewed, ActionReview::Declined(error.to_string())));
    }
    Ok((reviewed, review))
}

/// Record what the session lacked where the program's own sandbox stopped a
/// command, which `item` is. The program has no way for its model to be told.
pub(super) async fn note_what_stopped(
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    item: &Value,
) {
    if item["name"] != "run_command" || item["input"]["BypassSandbox"] == true {
        return;
    }
    let id = item["id"].as_str().unwrap_or_default();
    let action =
        reach.and_then(|reach| ProgramAction::new(turn, reach, "shell", id, item["input"].clone()));
    if let Some(action) = action {
        let roots = &turn.config().allowed_paths;
        let open = |folder: &Path| roots.iter().any(|root| folder.starts_with(root));
        action.stopped(&said_in(&item["output"]), open).await;
    }
}

/// The text anywhere in `output`, whose shape is the program's own.
fn said_in(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().map(said_in).collect::<Vec<_>>().join("\n"),
        Value::Object(fields) => fields.values().map(said_in).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}
