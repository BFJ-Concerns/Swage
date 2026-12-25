//! What a maker's program asks of the turn while its model works: calls of
//! the session's tools, and leave to do something itself.
//!
//! Everything here is translation. A call runs, and an action is judged, by
//! the turn ([`HostedTurn`]), on the same grants, preset, remembered answers
//! and questions as any other turn's. This module says which of the
//! session's tools an action amounts to, declines what amounts to none, and
//! records the answer before it is given.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use serde_json::{Value, json};
use swage_agent::{ActionReview, AgentError, HostedToolResult, HostedTurn, ProposedAction};
use swage_core::ToolCall;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::reach;
use super::record_audit;
use crate::state::AppState;
use crate::turn::GrantedReach;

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
    let OwnAction { kind, request } = action;
    let (reviewed, review) = match proposed(turn, reach, &kind).await {
        _ if matches!(kind, ActionKind::OwnBusiness) => (
            None,
            ActionReview::Allowed("it is a file the program keeps for itself".to_owned()),
        ),
        Ok(action) => {
            let reviewed = json!({"tool": action.tool, "arguments": action.arguments});
            let confined = action.confined;
            let mut review = turn.review(action).await?;
            // The program goes ahead on this answer alone, and what the
            // session may touch can have narrowed while the person thought.
            if matches!(review, ActionReview::Allowed(_)) {
                let withdrawn = match proposed(turn, reach, &kind).await {
                    Ok(now) => (confined && !now.confined)
                        .then_some("what the session may reach narrowed while it was reviewed"),
                    Err(reason) => Some(reason),
                };
                if let Some(reason) = withdrawn {
                    review = ActionReview::Declined(reason.to_owned());
                }
            }
            (Some(reviewed), review)
        }
        Err(reason) => (None, ActionReview::Declined(reason.to_owned())),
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

/// `kind` as a call of the session's tool it amounts to, or why it is
/// declined unasked.
async fn proposed(
    turn: &HostedTurn,
    granted: Option<&dyn GrantedReach>,
    kind: &ActionKind,
) -> Result<ProposedAction, &'static str> {
    // The program works on this machine alone.
    let session = granted.ok_or("the session's commands and files are on another machine")?;
    let granted = session.reach().await.map_err(|error| {
        tracing::warn!(%error, "cannot settle what a session may reach");
        "what the session may reach could not be settled"
    })?;
    let roots = &turn.config().allowed_paths;
    let within = |paths: &[PathBuf]| {
        if paths.is_empty() {
            return Err("the files it would touch are not known");
        }
        paths
            .iter()
            .map(|path| path_within(path, roots).ok_or("it reaches outside the workspace"))
            .collect::<Result<Vec<_>, _>>()
    };
    let (tool, arguments, confined, note) = match kind {
        ActionKind::Command { shown, confined } => {
            // The program's sandbox opens every root whole, however little
            // of one the session may write in by now.
            let confined = *confined && reach::holds_whole(&granted, roots);
            (
                "shell",
                shown.clone(),
                confined,
                (!confined).then(|| {
                    "The model's own program runs this command itself, outside the session's sandbox."
                        .to_owned()
                }),
            )
        }
        ActionKind::Read { paths } => {
            if !within(paths)?
                .iter()
                .all(|path| reach::may_read(&granted, path))
            {
                return Err("it reads a place hidden from the session");
            }
            ("file_read", json!({ "path": paths[0] }), true, None)
        }
        ActionKind::Write { paths, shown } => {
            require_writable(session, &granted, within(paths)?).await?;
            ("file_write", shown.clone(), true, None)
        }
        ActionKind::Edit { paths, shown } => {
            require_writable(session, &granted, within(paths)?).await?;
            ("file_edit", shown.clone(), true, None)
        }
        ActionKind::OwnBusiness | ActionKind::Other => {
            return Err("it is nothing a tool of the session does");
        }
    };
    Ok(ProposedAction {
        tool: tool.to_owned(),
        arguments,
        confined,
        note,
    })
}

/// Refuse a change to any of `paths` that the session may not write, or may
/// not once the person has said yes to the change.
async fn require_writable(
    session: &dyn GrantedReach,
    granted: &swage_sandbox::SandboxConfig,
    paths: Vec<PathBuf>,
) -> Result<(), &'static str> {
    for path in paths {
        if !reach::may_write(granted, &path) && !session.a_yes_opens(&path).await {
            return Err("it changes a place the session may only read");
        }
    }
    Ok(())
}

/// `path` with its links resolved, where it lies in one of `roots`.
fn path_within(path: &Path, roots: &[PathBuf]) -> Option<PathBuf> {
    roots
        .iter()
        .find_map(|root| crate::tool::workspace::validate_path(root, path).ok())
}
