//! What Codex asks of the turn while its model works: calls of the session's
//! tools, and leave to run a command or change files itself.
//!
//! Everything here is translation. A call runs, and a command or change is
//! judged, by the turn itself ([`HostedTurn`]), on the same grants, preset,
//! remembered answers and questions as any other turn's. This module says
//! which of the session's tools a request amounts to and which resources it
//! names, and records and sends the answer.
//!
//! Codex's model names a folder it lacks for one command
//! (`additionalPermissions` on the command's request) or for the rest of the
//! turn (`item/permissions/requestApproval`). Either way the run has it as
//! one a call names in `needs`, and Codex adds that
//! folder and nothing else to its sandbox. What its sandbox started with
//! stays as it was: a place hidden from it stays hidden until its next turn.
//! The answer for the turn can say what in the folder stays shut. The one for
//! a command cannot, so a folder of which Codex would have to be told that is
//! given for the turn alone.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use swage_agent::{ActionReview, AgentError, HostedTurn, ProposedAction};
use swage_codex::{AppServerClient, ContentItem, RequestId, ServerRequest, ToolCallResponse};
use swage_core::{ToolCall, ToolError};
use swage_protocol::client::question::LocationAccess;
use swage_protocol::client::resource::{Resource, ResourceRefusal};
use tokio::sync::mpsc;

use super::confinement::{Access, may_write};
use super::limits::{self, Limits};
use super::record_audit;
use crate::state::AppState;
use crate::turn::{GrantedReach, ProgramAction, Reviewed, resolved, unconfined};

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
    judging: Judging<'_>,
    mut asked: mpsc::UnboundedReceiver<Asked>,
) -> Result<(), AgentError> {
    while let Some(Asked {
        request,
        round,
        item,
    }) = asked.recv().await
    {
        if request.method == "item/tool/call" {
            let response = call_tool(judging.turn, &request.params, round).await?;
            answer(client, request.id, response);
        } else {
            answer_approval(state, client, judging, request, item.as_ref()).await?;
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

/// Where a request is judged: the turn, what it may use, and what Codex was
/// started with.
#[derive(Clone, Copy)]
pub(super) struct Judging<'a> {
    pub(super) turn: &'a HostedTurn,
    pub(super) reach: Option<&'a dyn GrantedReach>,
    pub(super) limits: &'a Limits<'a>,
}

/// Why Codex is given no leave, or not all that it asked for.
struct Refused {
    /// In words for the record.
    reason: String,
    /// What the session lacked, for Codex's model.
    lacked: Option<ResourceRefusal>,
    /// Where its model could name it for Codex's own commands to have it in
    /// this turn, if anywhere.
    name_in: Option<&'static str>,
}

impl From<&str> for Refused {
    fn from(reason: &str) -> Self {
        Self {
            reason: reason.to_owned(),
            lacked: None,
            name_in: Some(limits::NAMES_FOLDERS_IN),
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
            name_in: Some(limits::NAMES_FOLDERS_IN),
        }
    }
}

/// How long Codex is to have the folders it names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lasts {
    /// For the one command, on the terms its model wrote.
    ForTheCommand,
    /// For the rest of the turn, on the terms it is answered with.
    ForTheTurn,
}

/// How a request was judged.
struct Judged {
    /// The calls of the session's tools it was judged as.
    reviewed: Option<Value>,
    /// Why it goes ahead, or why not.
    outcome: Result<String, Refused>,
    /// What a request for more in the rest of the turn is given.
    given: Value,
    /// What of such a request it is not given though the rest is.
    withheld: Option<Refused>,
}

impl Judged {
    fn new(reviewed: Option<Value>, outcome: Result<String, Refused>) -> Self {
        Self {
            reviewed,
            outcome,
            given: json!({}),
            withheld: None,
        }
    }
}

async fn answer_approval(
    state: &AppState,
    client: &AppServerClient,
    judging: Judging<'_>,
    request: ServerRequest,
    item: Option<&Value>,
) -> Result<(), AgentError> {
    let turn = judging.turn;
    let judged = match request.method.as_str() {
        "item/commandExecution/requestApproval" => judging.command(&request.params).await?,
        "item/fileChange/requestApproval" => judging.change(&request.params, item).await?,
        "item/permissions/requestApproval" => judging.more(&request.params).await?,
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
    let Judged {
        reviewed,
        outcome,
        given,
        withheld,
    } = judged;
    let (decision, reason) = match &outcome {
        Ok(reason) => ("accept", reason),
        Err(refused) => ("decline", &refused.reason),
    };
    // A Stop that came while the request was judged is owed to the person
    // before any answer is to Codex, which would act on a leave at once.
    let recorded = tokio::select! {
        biased;
        () = turn.stopped() => return Err(AgentError::Cancelled),
        recorded = record_answer(state, turn, &request, reviewed, decision, reason) => recorded,
    };
    // An approval without a durable audit record would make this path less
    // strict than a call the session runs itself, so a failed write narrows
    // the answer to a refusal.
    let allowed = outcome.is_ok() && recorded;
    let response = if request.method == "item/permissions/requestApproval" {
        let given = if allowed { given } else { json!({}) };
        json!({ "permissions": given, "scope": "turn" })
    } else {
        json!({ "decision": if allowed { "accept" } else { "decline" } })
    };
    // Before the answer, on which Codex goes back to its model.
    if let Some(Refused {
        lacked: Some(lacked),
        name_in,
        ..
    }) = outcome.err().or(withheld)
        && let Some(thread_id) = request.params["threadId"].as_str()
    {
        limits::tell(client, thread_id, lacked, name_in).await;
    }
    if turn.is_stopped() {
        return Err(AgentError::Cancelled);
    }
    answer(client, request.id, response);
    Ok(())
}

impl<'a> Judging<'a> {
    /// What Codex asks, as a call of the session's `tool`.
    fn action(
        self,
        tool: &str,
        params: &Value,
        arguments: Value,
    ) -> Result<ProgramAction<'a>, Refused> {
        let reach = self
            .reach
            .ok_or("the session's commands and files are on another machine")?;
        ProgramAction::new(self.turn, reach, tool, &item_of(params), arguments)
            .ok_or_else(|| "the session has no tool that does this".into())
    }

    /// A command Codex asks to run, as a call of the session's shell. One
    /// that names folders has them as that shell would, and stays in Codex's
    /// sandbox. One that would leave it waits for the yes that running
    /// outside Swage's limits does, whatever is allowed of the shell.
    async fn command(self, params: &Value) -> Result<Judged, AgentError> {
        let arguments = shown_of(params);
        let reviewed = json!([{ "tool": COMMAND_TOOL, "arguments": arguments }]);
        let refuse = |refused| Ok(Judged::new(Some(reviewed.clone()), Err(refused)));
        let action = match self.action(COMMAND_TOOL, params, arguments.clone()) {
            Ok(action) => action,
            Err(refused) => return refuse(refused),
        };
        let named = Named::in_permissions(&params["additionalPermissions"]);
        if let Err(refused) = self.have(&action, &named, Lasts::ForTheCommand).await? {
            return refuse(refused);
        }
        let review = self
            .turn
            .review(ProposedAction {
                id: item_of(params),
                tool: COMMAND_TOOL.to_owned(),
                arguments,
                confined: true,
                note: None,
            })
            .await?;
        let reason = match review {
            ActionReview::Allowed(reason) => reason,
            ActionReview::Declined(reason) => return refuse(reason.as_str().into()),
        };
        // Codex cannot open the network to a command and keep the gateway's
        // own address shut to it, so that too is running outside the limits.
        let to_the_network = named.network || !params["networkApprovalContext"].is_null();
        if (to_the_network || self.limits.leaves_the_sandbox(params))
            && let Err(error) = action.run_unconfined().await?
        {
            return refuse(error.into());
        }
        if let Err(refused) = self.give(&action, &named, Lasts::ForTheCommand).await? {
            return refuse(refused);
        }
        Ok(Judged::new(Some(reviewed), Ok(reason)))
    }

    /// What Codex asks to have for the rest of its turn.
    async fn more(self, params: &Value) -> Result<Judged, AgentError> {
        let refuse = |refused| Ok(Judged::new(None, Err(refused)));
        let action = match self.action(COMMAND_TOOL, params, shown_of(params)) {
            Ok(action) => action,
            Err(refused) => return refuse(refused),
        };
        let mut given = params["permissions"].clone();
        let named = Named::in_permissions(&given);
        let mut withheld = None;
        if named.network && !action.has(&unconfined()).await {
            // Every command after this one would run outside the limits, and
            // no one yes is for that.
            given["network"] = Value::Null;
            let network: Refused = action.not_offered(&unconfined()).await.into();
            if named.folders.is_empty() && !named.unreadable {
                return refuse(network);
            }
            withheld = Some(network);
        }
        let outcome = match self.have(&action, &named, Lasts::ForTheTurn).await? {
            Ok(()) => self.give(&action, &named, Lasts::ForTheTurn).await?,
            Err(refused) => Err(refused),
        };
        let outcome = outcome.map(|shut| named.answer_with(shut, &mut given));
        Ok(Judged {
            given,
            withheld,
            ..Judged::new(
                None,
                outcome.map(|()| "the session has what was named".to_owned()),
            )
        })
    }

    /// Have the folders Codex names for commands in its sandbox.
    async fn have(
        self,
        action: &ProgramAction<'_>,
        named: &Named,
        lasts: Lasts,
    ) -> Result<Result<(), Refused>, AgentError> {
        // A pattern, or a place Codex has a word for, is no one thing.
        if named.unreadable {
            return Ok(Err(action.not_offered(&unconfined()).await.into()));
        }
        let confinement = self.limits.confinement;
        let mut wanted = Vec::new();
        for (path, access) in &named.folders {
            let resolved = resolved(path, &self.turn.config().working_directory);
            let Some((resolved, resource)) = resolved.and_then(|path| {
                let resource = Resource::folder(path.to_str()?, *access);
                Some((path, resource))
            }) else {
                return Ok(Err("a folder it names cannot be found".into()));
            };
            if confinement.hides(&resolved) {
                return Ok(Err(Refused {
                    name_in: None,
                    ..action.not_offered(&resource).await.into()
                }));
            }
            // Its sandbox shows a command whatever it does not hide.
            if *access == LocationAccess::Write && !confinement.may_write(&resolved) {
                // Nobody is asked for what a yes would not give.
                if lasts == Lasts::ForTheCommand && self.opens_in_part(action, &resolved).await {
                    return Ok(Err(only_for_the_turn(action, &resource).await));
                }
                wanted.push((resolved, resource));
            }
        }
        let reviewed = match lasts {
            Lasts::ForTheCommand => Reviewed::Next,
            Lasts::ForTheTurn => Reviewed::No,
        };
        Ok(action
            .have(&wanted, reviewed, may_write)
            .await?
            .map_err(Refused::from))
    }

    /// Whether something in `folder` stays shut once the session has the
    /// folder, which Codex has not been told.
    async fn opens_in_part(self, action: &ProgramAction<'_>, folder: &Path) -> bool {
        match action.reach_now().await {
            Ok(now) if may_write(&now, folder) => {
                !self.limits.confinement.untold_in(folder, &now).is_empty()
            }
            _ => action.opens_only_part_of(folder).await,
        }
    }

    /// Give Codex the folders it named, once nothing more is asked about
    /// them. It keeps what it is given, so the turn ends should one that the
    /// session has be closed again (`Confinement::opens_more_than`). Gives
    /// back what in them stays shut and Codex has yet to be told of.
    async fn give(
        self,
        action: &ProgramAction<'_>,
        named: &Named,
        lasts: Lasts,
    ) -> Result<Result<Vec<Value>, Refused>, AgentError> {
        let confinement = self.limits.confinement;
        let folders: Vec<PathBuf> = named
            .folders
            .iter()
            .filter(|(_, access)| *access == LocationAccess::Write)
            .filter_map(|(path, _)| resolved(path, &self.turn.config().working_directory))
            .filter(|folder| !confinement.may_write(folder))
            .collect();
        if folders.is_empty() {
            return Ok(Ok(Vec::new()));
        }
        // The person may have taken their time over a question.
        if !action
            .still_open(&folders, LocationAccess::Write, may_write)
            .await
        {
            return Ok(Err("a folder it names was closed again".into()));
        }
        // They are noted and then looked at once more: a change before the
        // note is found here, and one after it by whoever watches for changes.
        let now = match action.reach_now().await {
            Ok(now) => now,
            Err(error) => return Ok(Err(error.into())),
        };
        let mut shut = Vec::new();
        for folder in &folders {
            let untold = confinement.untold_in(folder, &now);
            if lasts == Lasts::ForTheCommand && !untold.is_empty() {
                let Some(folder) = folder.to_str() else {
                    return Ok(Err("a folder it names cannot be named".into()));
                };
                let resource = Resource::folder(folder, LocationAccess::Write);
                return Ok(Err(only_for_the_turn(action, &resource).await));
            }
            for (place, access) in untold {
                match place.to_str() {
                    Some(place) => shut.push(entry(place, access)),
                    None => return Ok(Err("what stays shut in a folder cannot be named".into())),
                }
            }
        }
        confinement.give(&folders, &now);
        let open = action
            .still_open(&folders, LocationAccess::Write, may_write)
            .await;
        match action.reach_now().await {
            Ok(now) if open && !confinement.gave_more_than_opens(&now) => Ok(Ok(shut)),
            Ok(_) => Err(AgentError::AccessWithdrawn),
            Err(error) => Ok(Err(error.into())),
        }
    }

    /// A patch Codex asks to apply. It applies one it is given leave for
    /// wherever the patch reaches, its own sandbox notwithstanding, so
    /// everything the patch touches has to be the session's to write. A
    /// patch says where its files are, which names their folders.
    async fn change(self, params: &Value, item: Option<&Value>) -> Result<Judged, AgentError> {
        let touched = match touched(params, item, &self.turn.config().working_directory) {
            Ok(touched) => touched,
            Err(reason) => return Ok(Judged::new(None, Err(reason.into()))),
        };
        let parts = file_change(params, touched.changes);
        let reviewed: Value = parts
            .iter()
            .map(|part| json!({"tool": part.tool, "arguments": part.arguments}))
            .collect();
        let refuse = |refused| Ok(Judged::new(Some(reviewed.clone()), Err(refused)));
        let mut actions = Vec::new();
        for part in &parts {
            match self.action(&part.tool, params, part.arguments.clone()) {
                Ok(action) => actions.push(action),
                Err(refused) => return refuse(refused),
            }
        }
        // Each part is another tool's, which the run may lack by itself. The
        // folders are the whole patch's, so one part has them for all.
        let Some((action, others)) = actions.split_first() else {
            return refuse("it amounts to no tool's call".into());
        };
        for other in others {
            if let Err(error) = other.have_the_tool().await? {
                return refuse(error.into());
            }
        }
        if let Err(error) = action
            .have_files(&touched.paths, LocationAccess::Write, may_write)
            .await?
        {
            return refuse(error.into());
        }
        let reason = match self.turn.review_all(parts).await? {
            ActionReview::Allowed(reason) => reason,
            ActionReview::Declined(reason) => return refuse(reason.as_str().into()),
        };
        // The person may have taken their time, and what the session may
        // write may have changed meanwhile.
        if !action
            .still_open(&touched.paths, LocationAccess::Write, may_write)
            .await
        {
            return refuse("the change reaches a place the session may only read".into());
        }
        Ok(Judged::new(Some(reviewed), Ok(reason)))
    }
}

/// Refuse `resource` to one command, which its model can have for the turn.
async fn only_for_the_turn(action: &ProgramAction<'_>, resource: &Resource) -> Refused {
    Refused {
        name_in: Some(limits::NAMES_FOR_THE_TURN_IN),
        ..action.not_had(resource).await.into()
    }
}

/// How far the place at `path` is open, as Codex's permissions say it.
fn entry(path: &str, access: Access) -> Value {
    json!({ "path": { "type": "path", "path": path }, "access": access.name() })
}

/// The item of Codex's work that `params` asks about, by its id.
fn item_of(params: &Value) -> String {
    params["itemId"].as_str().unwrap_or_default().to_owned()
}

/// A command, or a request for more, as the person is shown it.
fn shown_of(params: &Value) -> Value {
    let mut arguments: serde_json::Map<_, _> = [
        ("command", "command"),
        ("cwd", "cwd"),
        ("permissions", "additionalPermissions"),
        ("permissions", "permissions"),
        ("justification", "reason"),
    ]
    .into_iter()
    .filter_map(|(shown_as, key)| Some((shown_as.to_owned(), params.get(key)?.clone())))
    .filter(|(_, value)| !value.is_null())
    .collect();
    if params["kind"] == "writeStdin" {
        arguments.insert("input_to_running_command".to_owned(), true.into());
    }
    arguments.into()
}

/// What Codex's words for permissions name.
#[derive(Default)]
struct Named {
    folders: Vec<(PathBuf, LocationAccess)>,
    network: bool,
    /// Whether it names something that is not one folder.
    unreadable: bool,
}

impl Named {
    fn in_permissions(permissions: &Value) -> Self {
        let mut named = Self {
            network: permissions["network"]["enabled"] == true,
            ..Self::default()
        };
        let files = &permissions["fileSystem"];
        let list = |key: &str| files[key].as_array().into_iter().flatten();
        let entries = list("entries").map(|entry| {
            let path = (entry["path"]["type"] == "path").then(|| &entry["path"]["path"]);
            (path, entry["access"].as_str())
        });
        for (path, access) in list("read")
            .map(|path| (Some(path), Some("read")))
            .chain(list("write").map(|path| (Some(path), Some("write"))))
            .chain(entries)
        {
            let access = match access {
                Some("read") => LocationAccess::Read,
                Some("write") => LocationAccess::Write,
                // What it would have closed to it, it has no need to ask for.
                Some("deny") => continue,
                _ => {
                    named.unreadable = true;
                    continue;
                }
            };
            match path.and_then(Value::as_str) {
                Some(path) => {
                    let folder = (PathBuf::from(path), access);
                    if !named.folders.contains(&folder) {
                        named.folders.push(folder);
                    }
                }
                None => named.unreadable = true,
            }
        }
        named
    }

    /// Have `given`, the permissions these were named in, say that the places
    /// `shut` stay so. Of a folder and a place inside it, Codex goes by what
    /// is said of the place.
    fn answer_with(&self, shut: Vec<Value>, given: &mut Value) {
        if shut.is_empty() {
            return;
        }
        let entries = &mut given["fileSystem"]["entries"];
        // It reads no list but this one where there is one.
        if !entries.is_array() {
            *entries = self
                .folders
                .iter()
                .filter_map(|(path, access)| {
                    let access = match access {
                        LocationAccess::Read => Access::Read,
                        LocationAccess::Write => Access::Write,
                    };
                    Some(entry(path.to_str()?, access))
                })
                .collect();
        }
        if let Some(entries) = entries.as_array_mut() {
            entries.extend(shut);
        }
    }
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
            id: item_of(params),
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

/// The changes of a patch, and every path they touch.
struct Touched<'a> {
    changes: &'a [Value],
    paths: Vec<PathBuf>,
}

/// What the patch `params` asks about touches: its files, the places it moves
/// them to, and the folder Codex asks to have with it.
fn touched<'a>(
    params: &Value,
    item: Option<&'a Value>,
    working_directory: &Path,
) -> Result<Touched<'a>, &'static str> {
    const NOT_KNOWN: &str = "the files the change would touch are not known";
    let changes = item
        .and_then(|item| item["changes"].as_array())
        .filter(|changes| {
            !changes.is_empty() && changes.iter().all(|change| change["path"].is_string())
        })
        .ok_or(NOT_KNOWN)?;
    let paths = changes
        .iter()
        .flat_map(|change| [change.get("path"), moved_to(change)])
        .chain([params.get("grantRoot").filter(|root| !root.is_null())])
        .flatten()
        .map(|path| resolved(Path::new(path.as_str()?), working_directory))
        .collect::<Option<_>>()
        .ok_or(NOT_KNOWN)?;
    Ok(Touched { changes, paths })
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
