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
use swage_sandbox::SandboxConfig;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::reach;
use super::record_audit;
use crate::state::AppState;
use crate::turn::GrantedReach;

/// A command a program runs itself is judged, and told, as this tool's call.
pub(super) const COMMAND_TOOL: &str = "shell";
/// A file it reads itself.
pub(super) const READ_TOOL: &str = "file_read";
/// Files that exist, which it changes itself.
pub(super) const EDIT_TOOL: &str = "file_edit";
/// Files it creates, deletes or moves itself.
pub(super) const WRITE_TOOL: &str = "file_write";

/// One request, and where its answer goes. A request left unanswered is one
/// whose turn is ending. A program that no longer waits drops the other end.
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
    /// What it does, whole or not at all: one entry for each of the
    /// session's tools it amounts to a call of.
    pub(super) parts: Vec<ActionKind>,
    /// The request as the program made it, for the record.
    pub(super) request: Value,
}

pub(super) enum ActionKind {
    Command {
        /// What the person is shown of it.
        shown: Value,
        /// Where it runs, where that is not the session's own folder.
        directory: Option<PathBuf>,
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
    /// Anything the session never gives a program leave for, and why.
    Never(&'static str),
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
/// until `closing`. One being served by then is seen to its end where the
/// program still waits on it, and stopped where it does not; any left after
/// it was asked by a program that has gone. An error ends the turn.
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
            Asked::Call { call, mut answer } => {
                taken_up.calls.fetch_add(1, Ordering::Relaxed);
                let result = turn.call_tool(&call, round, answer.closed()).await?;
                let _ = answer.send(result);
            }
            Asked::Action { action, mut answer } => {
                let allowed = judge(state, turn, reach, action, answer.closed()).await?;
                let _ = answer.send(allowed);
            }
        }
    }
}

/// Whether the program may go ahead with `action`, which it stops waiting to
/// hear once `withdrawn` resolves.
async fn judge(
    state: &AppState,
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    action: OwnAction,
    withdrawn: impl Future<Output = ()>,
) -> Result<bool, AgentError> {
    let OwnAction { parts, request } = action;
    let own_business = !parts.is_empty()
        && parts
            .iter()
            .all(|part| matches!(part, ActionKind::OwnBusiness));
    let (reviewed, review) = if own_business {
        (
            None,
            ActionReview::Allowed("it is a file the program keeps for itself".to_owned()),
        )
    } else {
        match proposed(turn, reach, &parts).await {
            Ok(actions) => {
                let reviewed: Value = actions
                    .iter()
                    .map(|action| json!({"tool": action.tool, "arguments": action.arguments}))
                    .collect();
                let confined: Vec<_> = actions.iter().map(|action| action.confined).collect();
                let mut review = turn.review(actions, withdrawn).await?;
                // The program goes ahead on this answer alone, and what the
                // session may touch can have narrowed while the person
                // thought.
                if matches!(review, ActionReview::Allowed(_)) {
                    let narrowed = match proposed(turn, reach, &parts).await {
                        Ok(now) => confined
                            .iter()
                            .zip(&now)
                            .any(|(before, now)| *before && !now.confined)
                            .then_some("what the session may reach narrowed while it was reviewed"),
                        Err(reason) => Some(reason),
                    };
                    if let Some(reason) = narrowed {
                        review = ActionReview::Declined(reason.to_owned());
                    }
                }
                (Some(reviewed), review)
            }
            Err(reason) => (None, ActionReview::Declined(reason.to_owned())),
        }
    };
    let (allowed, reason) = match &review {
        ActionReview::Allowed(reason) => (true, reason),
        ActionReview::Declined(reason) => (false, reason),
    };
    let metadata = json!({
        "request": request,
        "reviewed_as": reviewed,
        "allowed": allowed,
        "reason": reason,
    });
    // A Stop that came while the request was judged is owed to the person
    // before any answer is to the program, which would act on a leave at
    // once.
    let recorded = tokio::select! {
        biased;
        () = turn.stopped() => return Err(AgentError::Cancelled),
        recorded = record_audit(
            &state.storage,
            turn.execution(),
            "installed_program_action",
            reason,
            metadata,
        ) => recorded,
    };
    if turn.is_stopped() {
        return Err(AgentError::Cancelled);
    }
    // An action allowed without a durable record would make this path less
    // strict than a call the session runs itself.
    let recorded = recorded
        .inspect_err(|error| {
            tracing::warn!(%error, "failed to record the answer to a maker's program");
        })
        .is_ok();
    Ok(allowed && recorded)
}

/// `parts` as calls of the session's tools they amount to, or why the action
/// is declined unasked.
async fn proposed(
    turn: &HostedTurn,
    granted: Option<&dyn GrantedReach>,
    parts: &[ActionKind],
) -> Result<Vec<ProposedAction>, &'static str> {
    // Whatever is refused wherever it would happen says so.
    if let Some(reason) = parts.iter().find_map(|part| match part {
        ActionKind::Never(reason) => Some(*reason),
        _ => None,
    }) {
        return Err(reason);
    }
    // The program works on this machine alone.
    let granted = granted.ok_or("the session's commands and files are on another machine")?;
    let granted = granted.reach().await.map_err(|error| {
        tracing::warn!(%error, "cannot settle what a session may reach");
        "what the session may reach could not be settled"
    })?;
    let mut actions = parts
        .iter()
        .map(|part| propose(turn, &granted, part))
        .collect::<Result<Vec<_>, _>>()?;
    if actions.len() > 1 {
        for (at, action) in actions.iter_mut().enumerate() {
            let also: Vec<_> = parts
                .iter()
                .enumerate()
                .filter(|(other, _)| *other != at)
                .filter_map(|(_, part)| does(part))
                .collect();
            let whole = format!(
                "This is one part of a change the program makes whole or not at all. The change also {}.",
                also.join(" and ")
            );
            action.note = Some(match action.note.take() {
                Some(note) => format!("{note}\n\n{whole}"),
                None => whole,
            });
        }
    }
    Ok(actions)
}

/// What `part` does, said after "The change also".
fn does(part: &ActionKind) -> Option<&'static str> {
    match part {
        ActionKind::Command { .. } => Some("runs a command"),
        ActionKind::Read { .. } => Some("reads files"),
        ActionKind::Write { .. } => Some("creates, deletes or moves files"),
        ActionKind::Edit { .. } => Some("edits files"),
        ActionKind::OwnBusiness | ActionKind::Never(_) => None,
    }
}

fn propose(
    turn: &HostedTurn,
    granted: &SandboxConfig,
    part: &ActionKind,
) -> Result<ProposedAction, &'static str> {
    let roots = &turn.config().allowed_paths;
    let within = |paths: &[PathBuf]| {
        if paths.is_empty() {
            return Err("the files it would touch are not known");
        }
        paths
            .iter()
            .map(|path| path_within(path, roots, granted).ok_or("it reaches outside the workspace"))
            .collect::<Result<Vec<_>, _>>()
    };
    let writable = |paths: &[PathBuf]| {
        within(paths)?
            .iter()
            .all(|path| reach::may_write(granted, path))
            .then_some(())
            .ok_or("it changes a place the session may only read")
    };
    let (tool, arguments, confined, note) = match part {
        ActionKind::Command {
            shown,
            directory,
            confined,
        } => {
            if let Some(directory) = directory
                && path_within(directory, roots, granted).is_none()
            {
                return Err("the command would run outside the workspace");
            }
            // The program's sandbox opens every root whole, however little
            // of one the session may write in by now.
            let confined = *confined && reach::holds_whole(granted, roots);
            (
                COMMAND_TOOL,
                shown.clone(),
                confined,
                (!confined).then(|| {
                    "The model's own program runs this command itself, and may run it outside the session's sandbox."
                        .to_owned()
                }),
            )
        }
        ActionKind::Read { paths } => {
            if !within(paths)?
                .iter()
                .all(|path| reach::may_read(granted, path))
            {
                return Err("it reads a place hidden from the session");
            }
            (READ_TOOL, json!({ "path": paths[0] }), true, None)
        }
        ActionKind::Write { paths, shown } => {
            writable(paths)?;
            (WRITE_TOOL, shown.clone(), true, None)
        }
        ActionKind::Edit { paths, shown } => {
            writable(paths)?;
            (EDIT_TOOL, shown.clone(), true, None)
        }
        ActionKind::Never(reason) => return Err(reason),
        ActionKind::OwnBusiness => return Err("it is nothing a tool of the session does"),
    };
    Ok(ProposedAction {
        tool: tool.to_owned(),
        arguments,
        confined,
        note,
    })
}

/// `path` with its links resolved, where it lies in one of the session's
/// `roots` or in a place the session has been `granted` since, which it may
/// use from then on.
fn path_within(path: &Path, roots: &[PathBuf], granted: &SandboxConfig) -> Option<PathBuf> {
    roots
        .iter()
        .chain(&granted.write_paths)
        .chain(&granted.read_only_paths)
        .find_map(|root| crate::tool::workspace::validate_path(root, path).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn granted(also: &[&Path]) -> SandboxConfig {
        SandboxConfig {
            write_paths: also.iter().map(|path| path.to_path_buf()).collect(),
            ..SandboxConfig::builder()
                .working_directory("/work")
                .build()
                .unwrap()
        }
    }

    #[test]
    fn a_path_is_the_session_s_in_its_workspace_and_where_it_was_granted_more() {
        let roots = [PathBuf::from("/work")];
        let more = Path::new("/more");
        assert!(path_within(Path::new("/work/file"), &roots, &granted(&[])).is_some());
        assert!(path_within(Path::new("/more/file"), &roots, &granted(&[])).is_none());
        assert!(path_within(Path::new("/more/file"), &roots, &granted(&[more])).is_some());
        assert!(path_within(Path::new("/elsewhere/file"), &roots, &granted(&[more])).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_path_beneath_a_link_that_leaves_the_workspace_is_not_the_session_s() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("escape")).unwrap();
        let path = workspace.path().join("escape/new-file.txt");
        let roots = [workspace.path().to_path_buf()];
        assert!(path_within(&path, &roots, &granted(&[])).is_none());
    }
}
