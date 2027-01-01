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
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::{StreamExt, stream::FuturesOrdered};
use serde_json::{Value, json};
use swage_agent::request_input::RequestInputs;
use swage_agent::{ActionReview, AgentError, HostedToolResult, HostedTurn, ProposedAction};
use swage_core::{ToolCall, ToolError};
use swage_protocol::client::question::LocationAccess;
use swage_protocol::client::resource::{Resource, ResourceRefusal};
use swage_sandbox::SandboxConfig;
use swage_tool::admission::Admission;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::reach;
use super::record_audit;
use crate::state::AppState;
use crate::turn::{GrantedReach, ProgramAction, Reviewed, resolved, unconfined};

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
        by: Caller,
        answer: oneshot::Sender<Finished>,
    },
    /// Leave for something the program would carry out itself.
    Action {
        action: OwnAction,
        answer: oneshot::Sender<Answer>,
    },
}

/// Whose model made a call, and so which one is handed its result.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Caller {
    /// The turn's own, which answers for it.
    Turn,
    /// An agent the program started to help with the turn. What it is handed
    /// the turn's own model has not seen.
    Helper,
}

/// Whether an action goes ahead, once the answer is on the record.
pub(super) struct Answer {
    pub(super) allowed: bool,
    /// Why it was refused, where it was.
    pub(super) refused: Option<Refused>,
}

/// Why a program is given no leave, or not all that it asked for.
pub(super) struct Refused {
    /// In words for the record.
    pub(super) reason: String,
    /// What the session lacked, for the program's model.
    pub(super) lacked: Option<ResourceRefusal>,
    pub(super) nameable: Nameable,
}

/// Where a program's model could name what was lacked, for what the program
/// does itself to have it in this turn.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Nameable {
    WithTheAction,
    ForTheTurn,
    Nowhere,
}

impl From<&str> for Refused {
    fn from(reason: &str) -> Self {
        Self {
            reason: reason.to_owned(),
            lacked: None,
            nameable: Nameable::WithTheAction,
        }
    }
}

impl From<ToolError> for Refused {
    fn from(error: ToolError) -> Self {
        Self {
            reason: error.to_string(),
            lacked: match error {
                ToolError::ResourceRefused { refusal, .. } => Some(*refusal),
                _ => None,
            },
            nameable: Nameable::WithTheAction,
        }
    }
}

/// What a program names in its own protocol that it lacks for what it does
/// itself. The outer error of each ends the turn.
#[async_trait]
pub(super) trait Named: Send + Sync {
    /// The places it names that the program's own sandbox keeps shut, each
    /// with the name it is had by, or why it cannot have what it names.
    async fn places(&self, action: &ProgramAction<'_>)
    -> Result<Vec<(PathBuf, Resource)>, Refused>;

    /// Whether what names them goes on to a review.
    fn reviewed(&self) -> Reviewed;

    /// Let the program have it, once nothing more is asked about the action.
    async fn give(&self, action: &ProgramAction<'_>) -> Result<Result<(), Refused>, AgentError>;
}

/// Something a program would carry out itself.
pub(super) struct OwnAction {
    /// What it does, whole or not at all: one entry for each of the
    /// session's tools it amounts to a call of.
    pub(super) parts: Vec<ActionKind>,
    /// The program's name for it.
    pub(super) id: String,
    /// The request as the program made it, for the record.
    pub(super) request: Value,
}

pub(super) enum ActionKind {
    Command {
        /// What the person is shown of it.
        shown: Value,
        sandbox: OwnSandbox,
        /// What its model names for it, where the program has a way to.
        named: Option<Arc<dyn Named>>,
    },
    /// Having what its model names for the rest of the turn.
    More {
        /// What the person is shown of it.
        shown: Value,
        named: Arc<dyn Named>,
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

/// How far a program's own sandbox holds a command it runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum OwnSandbox {
    /// Not at all.
    Open,
    /// To the session's roots, each of which it opens whole.
    Roots,
    /// To what the session may reach, which it was told.
    Reach,
}

/// What the turn has taken up of a program's requests.
pub(super) struct TakenUp {
    /// Whether it took up any: a call, or an action the program may have
    /// gone ahead with.
    pub(super) any: AtomicBool,
    /// Whether the turn's own model called one of the session's tools. It
    /// has then answered what it was sent, whatever becomes of the call.
    pub(super) called: AtomicBool,
    /// How many of the session's tools ran for it.
    pub(super) calls: AtomicU32,
    pub(super) results: Results,
}

impl TakenUp {
    /// For a round of `turn`. `words_held` is whether steps have yet to
    /// settle what its model says.
    pub(super) fn of(turn: &HostedTurn, words_held: bool) -> Self {
        Self {
            any: AtomicBool::default(),
            called: AtomicBool::default(),
            calls: AtomicU32::default(),
            results: Results {
                handed: Arc::default(),
                sources: turn.request_inputs().into(),
                words_held,
            },
        }
    }
}

/// The results a program was handed in one round, for the attempt's record.
/// A program can be handed a result and stop before its model reads it, so
/// each says whether the turn's own model is known to have gone on from it.
#[derive(Clone)]
pub(super) struct Results {
    handed: Arc<Mutex<Vec<(Caller, Value)>>>,
    /// Told of what the turn's own model has been handed, so that none of it
    /// is sent to it again.
    sources: Arc<[Arc<dyn RequestInputs>]>,
    words_held: bool,
}

impl Results {
    fn all(&self) -> std::sync::MutexGuard<'_, Vec<(Caller, Value)>> {
        self.handed
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn handed_over(&self) -> usize {
        self.all().len()
    }

    /// The turn's own model has called a tool or finished, with the first
    /// `count` results before it. A streamed response can still be making
    /// calls as results come in, and those are not in its input.
    pub(super) fn read_through(&self, count: usize) {
        for (caller, result) in self.all().iter_mut().take(count) {
            if *caller == Caller::Turn {
                result["read"] = true.into();
            }
        }
    }

    pub(super) fn read(&self) {
        self.read_through(usize::MAX);
    }

    /// The same where it has said something. Words held back for steps are
    /// dropped if the round does not complete, and then show nothing.
    pub(super) fn spoken_after(&self, count: usize) {
        if !self.words_held {
            self.read_through(count);
        }
    }

    pub(super) fn spoken(&self) {
        self.spoken_after(usize::MAX);
    }

    pub(super) fn take(&self) -> Vec<Value> {
        let handed = std::mem::take(&mut *self.all());
        handed.into_iter().map(|(_, result)| result).collect()
    }
}

/// A call's result on its way to the program. It is on the record only once
/// the program has been handed it: one it no longer waits for reaches nobody.
pub(super) struct Finished {
    result: HostedToolResult,
    entry: Option<(Caller, Value, Results)>,
}

impl Finished {
    fn new(
        call_id: String,
        tool: String,
        by: Caller,
        result: HostedToolResult,
        results: &Results,
    ) -> Self {
        let entry = (!result.is_error).then(|| {
            let output = serde_json::from_str::<Value>(&result.content)
                .unwrap_or_else(|_| Value::String(result.content.clone()));
            let mut entry =
                json!({"call_id": call_id, "tool": tool, "output": output, "read": false});
            if by == Caller::Helper {
                entry["for_helper"] = true.into();
            }
            (by, entry, results.clone())
        });
        Self { result, entry }
    }

    /// Take the result to write it to the program now.
    pub(super) fn hand_over(self) -> HostedToolResult {
        if let Some((by, entry, results)) = self.entry {
            if by == Caller::Turn {
                let tool = entry["tool"].as_str().unwrap_or_default();
                for source in results.sources.iter() {
                    source.handed_result(tool, &entry["output"]);
                }
            }
            results.all().push((by, entry));
        }
        self.result
    }
}

/// Keep taking requests while calls run. HostedTurn orders calls by
/// effect. A request for leave to act is a barrier, including the parts
/// of its review outside HostedTurn. See every accepted call to its end.
pub(super) async fn serve(
    state: &AppState,
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    round: usize,
    taken_up: &TakenUp,
    closing: &CancellationToken,
    asked: &mut mpsc::UnboundedReceiver<Asked>,
) -> Result<(), AgentError> {
    struct FinishedCall {
        call_id: String,
        tool: String,
        by: Caller,
        answer: oneshot::Sender<Finished>,
        result: Result<HostedToolResult, AgentError>,
    }
    let mut running = FuturesOrdered::new();
    let mut waiting = None;
    let mut closed = false;
    let mut failure = None;
    loop {
        // Poll calls together and deliver their replies in request order.
        // On a fatal error, stop siblings immediately, including an earlier
        // call whose answer would otherwise hold the error back.
        let next = if running.is_empty() && waiting.is_some() {
            waiting.take()
        } else if closed && running.is_empty() {
            return failure.map_or(Ok(()), Err);
        } else {
            tokio::select! {
                biased;
                Some(FinishedCall { call_id, tool, by, answer, result }) = running.next(), if !running.is_empty() => {
                    match result {
                        Ok(result) => {
                            if result.executed {
                                taken_up.calls.fetch_add(1, Ordering::Relaxed);
                            }
                            if !turn.is_stopped() {
                                let _ = answer.send(Finished::new(
                                    call_id,
                                    tool,
                                    by,
                                    result,
                                    &taken_up.results,
                                ));
                            }
                        }
                        Err(error) => {
                            if failure.is_none() || matches!(failure, Some(AgentError::Cancelled)) {
                                failure = Some(error);
                            }
                            closed = true;
                            waiting = None;
                        }
                    }
                    continue;
                }
                () = closing.cancelled(), if !closed => None,
                () = turn.closing(), if !closed => None,
                next = asked.recv(), if !closed && waiting.is_none() => next,
            }
        };
        let Some(next) = next else {
            closed = true;
            waiting = None;
            continue;
        };
        taken_up.any.store(true, Ordering::Relaxed);
        match next {
            Asked::Call {
                call,
                by,
                mut answer,
            } => {
                if by == Caller::Turn {
                    taken_up.called.store(true, Ordering::Relaxed);
                }
                running.push_back(Box::pin(async move {
                    let result = turn.call_tool(&call, round, answer.closed()).await;
                    if result.is_err() {
                        turn.stop();
                    }
                    FinishedCall {
                        call_id: call.call_id,
                        tool: call.name,
                        by,
                        answer,
                        result,
                    }
                }));
            }
            action @ Asked::Action { .. } if !running.is_empty() => waiting = Some(action),
            Asked::Action { action, mut answer } => {
                let gone = CancellationToken::new();
                let mut judging = std::pin::pin!(judge(state, turn, reach, action, &gone));
                let judged = tokio::select! {
                    biased;
                    judged = &mut judging => judged,
                    () = answer.closed() => {
                        gone.cancel();
                        // Seen to its end, so its record says how it went.
                        judging.await
                    }
                };
                match judged {
                    Ok(judged) => {
                        let _ = answer.send(judged);
                    }
                    Err(error) => {
                        turn.stop();
                        return Err(error);
                    }
                }
            }
        }
    }
}

/// Whether the program may go ahead with `action`, which it stops waiting to
/// hear once `gone` is cancelled.
async fn judge(
    state: &AppState,
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    action: OwnAction,
    gone: &CancellationToken,
) -> Result<Answer, AgentError> {
    let OwnAction { parts, id, request } = action;
    let own_business = !parts.is_empty()
        && parts
            .iter()
            .all(|part| matches!(part, ActionKind::OwnBusiness));
    let Judged { reviewed, outcome } = if own_business {
        Judged {
            reviewed: None,
            outcome: Ok("it is a file the program keeps for itself".to_owned()),
        }
    } else {
        Box::pin(judge_as_the_session_s(turn, reach, &id, &parts, gone)).await?
    };
    let reason = match &outcome {
        Ok(reason) => reason,
        Err(refused) => &refused.reason,
    };
    let metadata = json!({
        "request": request,
        "reviewed_as": reviewed,
        "allowed": outcome.is_ok(),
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
    Ok(Answer {
        allowed: outcome.is_ok() && recorded,
        refused: outcome.err(),
    })
}

/// How an action was judged.
struct Judged {
    /// The calls of the session's tools it was judged as.
    reviewed: Option<Value>,
    /// Why it goes ahead, or why not.
    outcome: Result<String, Refused>,
}

impl Judged {
    fn refused(reviewed: Option<Value>, why: impl Into<Refused>) -> Self {
        Self {
            reviewed,
            outcome: Err(why.into()),
        }
    }
}

/// What a file action does to its files.
type Opens = fn(&SandboxConfig, &Path) -> bool;

/// Judge `parts` as the calls of the session's tools they amount to. The
/// program says which files it would touch, and that names them: one the
/// session does not have is had as the session's own tools would have it, and
/// so is what a command names. A command no sandbox holds to what the session
/// may reach waits for the yes that running outside Swage's limits does. A
/// question about the action itself says all of that, and its yes gives it.
async fn judge_as_the_session_s(
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    id: &str,
    parts: &[ActionKind],
    gone: &CancellationToken,
) -> Result<Judged, AgentError> {
    // Whatever is refused wherever it would happen says so.
    if let Some(reason) = parts.iter().find_map(|part| match part {
        ActionKind::Never(reason) => Some(*reason),
        _ => None,
    }) {
        return Ok(Judged::refused(None, reason));
    }
    // The program works on this machine alone.
    let Some(reach) = reach else {
        let reason = "the session's commands and files are on another machine";
        return Ok(Judged::refused(None, reason));
    };
    let admission = Admission::default();
    if let [ActionKind::More { shown, named }] = parts {
        let shown = shown.clone();
        let action = ProgramAction::new(turn, reach, COMMAND_TOOL, id, shown, gone, &admission);
        return Box::pin(have_more(action, named.as_ref())).await;
    }
    let Some(proposed) = parts
        .iter()
        .enumerate()
        .map(|(at, part)| propose(id, parts, at, part, &admission))
        .collect::<Option<Vec<_>>>()
    else {
        let reason = "it is nothing a tool of the session does";
        return Ok(Judged::refused(None, reason));
    };
    let reviewed: Value = proposed
        .iter()
        .map(|part| json!({"tool": part.tool, "arguments": part.arguments}))
        .collect();
    let refuse = |why: Refused| Ok(Judged::refused(Some(reviewed.clone()), why));
    // Each part is another tool's, which the run may lack by itself.
    let mut actions = Vec::with_capacity(parts.len());
    for part in &proposed {
        let arguments = part.arguments.clone();
        match ProgramAction::new(turn, reach, &part.tool, id, arguments, gone, &admission) {
            Some(action) => actions.push(action),
            None => return refuse("the session has no tool that does this".into()),
        }
    }
    let Some(touched) = touched(parts, &turn.config().working_directory) else {
        return refuse("the files it would touch are not known".into());
    };
    let mut needed: Vec<Needed<'_>> = Vec::new();
    for files in &touched {
        let action = &actions[files.part];
        match action.named(&files.paths, files.access).await {
            Ok(places) => {
                needed.push(Needed::new(action, places, Reviewed::Next, files.opens));
            }
            Err(error) => return refuse(error.into()),
        }
    }
    for (part, action) in parts.iter().zip(&actions) {
        if let ActionKind::Command {
            named: Some(named), ..
        } = part
        {
            match Needed::by(action, named.as_ref()).await {
                Ok(places) => needed.push(places),
                Err(refused) => return refuse(refused),
            }
        }
    }
    let mut held = Vec::with_capacity(parts.len());
    for (part, action) in parts.iter().zip(&actions) {
        held.push(is_held(turn, part, action).await);
    }
    for needed in &mut needed {
        if let Err(error) = needed.tell().await? {
            return refuse(error.into());
        }
    }
    for (action, held) in actions.iter().zip(&held) {
        if !held && let Err(error) = action.tell(&[unconfined()]).await? {
            return refuse(error.into());
        }
    }
    for action in &actions {
        if let Err(error) = action.have_the_tool().await? {
            return refuse(error.into());
        }
    }
    let reason = match turn.review(proposed, gone.cancelled()).await? {
        ActionReview::Allowed(reason) => reason,
        ActionReview::Declined(reason) => return refuse(reason.as_str().into()),
    };
    // What the review's yes did not open is asked about now, by itself.
    for needed in &needed {
        if let Err(error) = needed.have().await? {
            return refuse(error.into());
        }
    }
    // The program goes ahead on this answer alone, and what the session may
    // touch can have narrowed while the person thought.
    let narrowed = "what the session may reach narrowed while it was reviewed";
    for files in &touched {
        let still_open = actions[files.part]
            .still_open(&files.paths, files.access, files.opens)
            .await;
        if !still_open {
            return refuse(narrowed.into());
        }
    }
    for ((part, action), was_held) in parts.iter().zip(&actions).zip(held) {
        let ActionKind::Command { named, .. } = part else {
            continue;
        };
        if was_held {
            if !is_held(turn, part, action).await {
                return refuse(narrowed.into());
            }
        } else if let Err(error) = action.run_unconfined().await? {
            return refuse(error.into());
        }
        if let Some(named) = named
            && let Err(refused) = named.give(action).await?
        {
            return refuse(refused);
        }
    }
    Ok(Judged {
        reviewed: Some(reviewed),
        outcome: Ok(reason),
    })
}

/// Have what `named` says for the rest of the turn, which is no tool's call to
/// review: what the session lacks of it is asked about by itself.
async fn have_more(
    action: Option<ProgramAction<'_>>,
    named: &dyn Named,
) -> Result<Judged, AgentError> {
    let Some(action) = action else {
        let reason = "the session has no tool that does this";
        return Ok(Judged::refused(None, reason));
    };
    let refuse = |why: Refused| Ok(Judged::refused(None, why));
    let mut needed = match Needed::by(&action, named).await {
        Ok(needed) => needed,
        Err(refused) => return refuse(refused),
    };
    if let Err(error) = needed.tell().await? {
        return refuse(error.into());
    }
    if let Err(error) = needed.have().await? {
        return refuse(error.into());
    }
    let given = named.give(&action).await?;
    Ok(Judged {
        reviewed: None,
        outcome: given.map(|()| "the session has what was named".to_owned()),
    })
}

/// Whether a command is kept to what the session may reach as it stands now.
/// A sandbox of the program's that opens every root whole does that only
/// where the session may write everywhere in them.
async fn is_held(turn: &HostedTurn, part: &ActionKind, action: &ProgramAction<'_>) -> bool {
    match part {
        ActionKind::Command { sandbox, .. } => match sandbox {
            OwnSandbox::Open => false,
            OwnSandbox::Roots => (action.reach_now().await)
                .is_ok_and(|now| reach::holds_whole(&now, &turn.config().allowed_paths)),
            OwnSandbox::Reach => true,
        },
        _ => true,
    }
}

/// `part`, the `at`th of `parts`, as the call of the session's tool it amounts
/// to. None where it amounts to none.
fn propose(
    id: &str,
    parts: &[ActionKind],
    at: usize,
    part: &ActionKind,
    admission: &Admission,
) -> Option<ProposedAction> {
    let (tool, arguments) = match part {
        ActionKind::Command { shown, .. } => (COMMAND_TOOL, shown.clone()),
        ActionKind::Read { paths } => (READ_TOOL, json!({ "path": paths.first() })),
        ActionKind::Write { shown, .. } => (WRITE_TOOL, shown.clone()),
        ActionKind::Edit { shown, .. } => (EDIT_TOOL, shown.clone()),
        ActionKind::More { .. } | ActionKind::OwnBusiness | ActionKind::Never(_) => return None,
    };
    let also: Vec<_> = parts
        .iter()
        .enumerate()
        .filter(|(other, _)| *other != at)
        .filter_map(|(_, part)| does(part))
        .collect();
    Some(ProposedAction {
        id: id.to_owned(),
        tool: tool.to_owned(),
        arguments,
        confined: true,
        admission: admission.clone(),
        note: (!also.is_empty()).then(|| {
            format!(
                "This is one part of a change the program makes whole or not at all. The change also {}.",
                also.join(" and ")
            )
        }),
    })
}

/// What `part` does, said after "The change also".
fn does(part: &ActionKind) -> Option<&'static str> {
    match part {
        ActionKind::Command { .. } => Some("runs a command"),
        ActionKind::Read { .. } => Some("reads files"),
        ActionKind::Write { .. } => Some("creates, deletes or moves files"),
        ActionKind::Edit { .. } => Some("edits files"),
        ActionKind::More { .. } | ActionKind::OwnBusiness | ActionKind::Never(_) => None,
    }
}

/// Places an action needs, each with the name it is had by.
struct Needed<'a> {
    action: &'a ProgramAction<'a>,
    places: Vec<(PathBuf, Resource)>,
    reviewed: Reviewed,
    /// Whether a policy opens such a place.
    opens: Opens,
    /// Whether it lacked any of them before the person was asked anything.
    lacks: bool,
}

impl<'a> Needed<'a> {
    fn new(
        action: &'a ProgramAction<'a>,
        places: Vec<(PathBuf, Resource)>,
        reviewed: Reviewed,
        opens: Opens,
    ) -> Self {
        Self {
            action,
            places,
            reviewed,
            opens,
            lacks: false,
        }
    }

    async fn by(action: &'a ProgramAction<'a>, named: &dyn Named) -> Result<Self, Refused> {
        let places = named.places(action).await?;
        Ok(Self::new(
            action,
            places,
            named.reviewed(),
            reach::may_write,
        ))
    }

    /// Have the next question about the action say what of them it lacks.
    async fn tell(&mut self) -> Result<Result<(), ToolError>, AgentError> {
        let lacks = self.action.lacks(&self.places, self.reviewed, self.opens);
        match lacks.await {
            Ok(lacks) => {
                self.lacks = !lacks.is_empty();
                self.action.tell(&lacks).await
            }
            Err(error) => Ok(Err(error)),
        }
    }

    /// Have those it lacked. One closed since then is not asked for again:
    /// whoever goes ahead finds that it is no longer open.
    async fn have(&self) -> Result<Result<(), ToolError>, AgentError> {
        if !self.lacks {
            return self.action.have_the_tool().await;
        }
        self.action
            .have(&self.places, self.reviewed, self.opens)
            .await
    }
}

/// The files of an action that it reads, or that it changes.
struct Files {
    /// The first of its parts that does.
    part: usize,
    paths: Vec<PathBuf>,
    access: LocationAccess,
    opens: Opens,
}

/// The files `parts` touch, with their links resolved: those read together and
/// those changed together, so that the person is asked about the whole of
/// each at once. None where a part does not say which it touches.
fn touched(parts: &[ActionKind], working_directory: &Path) -> Option<Vec<Files>> {
    let mut touched: Vec<Files> = Vec::new();
    for (part, kind) in parts.iter().enumerate() {
        let (paths, access, opens) = match kind {
            ActionKind::Read { paths } => (paths, LocationAccess::Read, reach::may_read as Opens),
            ActionKind::Write { paths, .. } | ActionKind::Edit { paths, .. } => {
                (paths, LocationAccess::Write, reach::may_write as Opens)
            }
            _ => continue,
        };
        if paths.is_empty() {
            return None;
        }
        let paths = paths
            .iter()
            .map(|path| resolved(path, working_directory))
            .collect::<Option<Vec<_>>>()?;
        match touched.iter_mut().find(|files| files.access == access) {
            Some(files) => files.paths.extend(paths),
            None => touched.push(Files {
                part,
                paths,
                access,
                opens,
            }),
        }
    }
    Some(touched)
}

/// Record what the session lacked where the program's own sandbox stopped a
/// command, which `item` is. The program whose items look so has no way for its
/// model to be told.
pub(super) async fn note_what_stopped(
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    item: &Value,
) {
    if item["name"] != "run_command" || item["input"]["BypassSandbox"] == true {
        return;
    }
    let id = item["id"].as_str().unwrap_or_default();
    let action = reach.and_then(|reach| {
        let gone = CancellationToken::new();
        let input = item["input"].clone();
        let asks_nothing = Admission::default();
        ProgramAction::new(turn, reach, COMMAND_TOOL, id, input, &gone, &asks_nothing)
    });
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

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_path_beneath_a_link_that_leaves_the_workspace_is_judged_where_it_leads() {
        let workspace = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("escape")).unwrap();
        let parts = [ActionKind::Write {
            paths: vec!["escape/new-file.txt".into(), "beside".into()],
            shown: Value::Null,
        }];
        let touched = touched(&parts, workspace.path()).unwrap();
        let leads_to = |folder: &Path, file| folder.canonicalize().unwrap().join(file);
        assert_eq!(
            touched[0].paths,
            [
                leads_to(outside.path(), "new-file.txt"),
                leads_to(workspace.path(), "beside"),
            ]
        );
    }
}
