//! What Codex asks of the turn, as the shared path takes it: calls of the
//! session's tools, and leave to run a command or change files itself.
//!
//! Everything here is translation, of each request into what the turn serves
//! ([`super::super::requests`]) and of the answer into what Codex is sent.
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
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use swage_agent::AgentError;
use swage_codex::{AppServerClient, ContentItem, RequestId, ServerRequest, ToolCallResponse};
use swage_core::ToolCall;
use swage_protocol::client::question::LocationAccess;
use swage_protocol::client::resource::Resource;
use tokio::sync::oneshot;

use super::super::program::Task;
use super::super::reach::may_write;
use super::super::requests::{
    ActionKind, Answer, Asked, Nameable, Named, OwnAction, OwnSandbox, Refused,
};
use super::confinement::{Access, Confinement};
use super::limits::{self, Limits};
use crate::turn::{ProgramAction, Reviewed, resolved, unconfined};

/// Put `request` to the turn, which is about `item` of Codex's work where
/// that is known. Gives what sends Codex the answer once there is one;
/// dropped before that, it takes back what was asked. A turn that is ending
/// answers nothing, and Codex is owed nothing: a stand-in answer could start
/// another model call.
pub(super) fn ask(
    task: &Task<'_>,
    client: &AppServerClient,
    limits: &Limits,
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
    let params = &request.params;
    let mut more = None;
    let parts = match request.method.as_str() {
        "item/commandExecution/requestApproval" => vec![command(task, params, limits)],
        "item/fileChange/requestApproval" => file_change(params, item),
        "item/permissions/requestApproval" => {
            let named = Arc::new(NamedFolders::in_permissions(
                &params["permissions"],
                Lasts::ForTheTurn,
                task,
                limits,
            ));
            more = Some(Arc::clone(&named));
            vec![ActionKind::More {
                shown: shown_of(params),
                named,
            }]
        }
        _ => vec![ActionKind::Never("it is a request of a kind not known")],
    };
    let (answer, answered) = oneshot::channel();
    let _ = task.asks.send(Asked::Action {
        action: OwnAction {
            parts,
            id: params["itemId"].as_str().unwrap_or_default().to_owned(),
            request: json!({ "kind": request.method, "params": request.params }),
        },
        answer,
    });
    Box::pin(async move {
        let Ok(Answer { allowed, refused }) = answered.await else {
            return;
        };
        let withheld = more.as_ref().and_then(|named| named.told().withheld.take());
        // Before the answer, on which Codex goes back to its model.
        if let Some(Refused {
            lacked: Some(lacked),
            nameable,
            ..
        }) = refused.or(withheld)
            && let Some(thread_id) = request.params["threadId"].as_str()
        {
            let name_in = match nameable {
                Nameable::WithTheAction => Some(limits::NAMES_FOLDERS_IN),
                Nameable::ForTheTurn => Some(limits::NAMES_FOR_THE_TURN_IN),
                Nameable::Nowhere => None,
            };
            limits::tell(&client, thread_id, lacked, name_in).await;
        }
        match request.method.as_str() {
            "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
                let decision = if allowed { "accept" } else { "decline" };
                respond(&client, request.id, json!({ "decision": decision }));
            }
            "item/permissions/requestApproval" => {
                let given = more
                    .filter(|_| allowed)
                    .map_or_else(|| json!({}), |named| named.told().given.take());
                respond(
                    &client,
                    request.id,
                    json!({ "permissions": given, "scope": "turn" }),
                );
            }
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

/// A command Codex asks to run. One that names folders has them as the
/// session's own shell would, and stays in Codex's sandbox. One that would
/// leave it waits for the yes that running outside Swage's limits does,
/// whatever is allowed of the shell.
fn command(task: &Task<'_>, params: &Value, limits: &Limits) -> ActionKind {
    let named = NamedFolders::in_permissions(
        &params["additionalPermissions"],
        Lasts::ForTheCommand,
        task,
        limits,
    );
    // Codex cannot open the network to a command and keep the gateway's own
    // address shut to it, so that too is running outside the limits.
    let to_the_network = named.network || !params["networkApprovalContext"].is_null();
    ActionKind::Command {
        shown: shown_of(params),
        sandbox: if to_the_network || limits.leaves_the_sandbox(params) {
            OwnSandbox::Open
        } else {
            OwnSandbox::Reach
        },
        named: Some(Arc::new(named)),
    }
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

/// How far the place at `path` is open, as Codex's permissions say it.
fn entry(path: &str, access: Access) -> Value {
    json!({ "path": { "type": "path", "path": path }, "access": access.name() })
}

/// How long Codex is to have the folders it names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lasts {
    /// For the one command, on the terms its model wrote.
    ForTheCommand,
    /// For the rest of the turn, on the terms it is answered with.
    ForTheTurn,
}

/// What Codex's words for permissions name.
struct NamedFolders {
    folders: Vec<(PathBuf, LocationAccess)>,
    network: bool,
    /// Whether it names something that is not one folder.
    unreadable: bool,
    lasts: Lasts,
    confinement: Arc<Confinement>,
    /// Where a folder named by a relative path is looked for.
    directory: PathBuf,
    told: Mutex<ToldOfMore>,
}

/// What Codex is told of a request for more in the rest of its turn.
struct ToldOfMore {
    /// What it is given, in its own words.
    given: Value,
    /// What it is not given though the rest is.
    withheld: Option<Refused>,
}

impl NamedFolders {
    fn in_permissions(permissions: &Value, lasts: Lasts, task: &Task<'_>, limits: &Limits) -> Self {
        let mut named = Self {
            folders: Vec::new(),
            network: permissions["network"]["enabled"] == true,
            unreadable: false,
            lasts,
            confinement: Arc::clone(&limits.confinement),
            directory: task.directory.to_owned(),
            told: Mutex::new(ToldOfMore {
                given: permissions.clone(),
                withheld: None,
            }),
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

    fn told(&self) -> MutexGuard<'_, ToldOfMore> {
        self.told.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The network for the rest of the turn is not given with the folders:
    /// every command after this one would run outside the limits, and no one
    /// yes is for that. An error where nothing else was named.
    async fn withhold_the_network(&self, action: &ProgramAction<'_>) -> Result<(), Refused> {
        if self.lasts != Lasts::ForTheTurn || !self.network || action.has(&unconfined()).await {
            return Ok(());
        }
        let network = action.not_offered(&unconfined()).await.into();
        if self.folders.is_empty() && !self.unreadable {
            return Err(network);
        }
        let mut told = self.told();
        told.given["network"] = Value::Null;
        told.withheld = Some(network);
        Ok(())
    }

    /// Whether something in `folder` stays shut once the session has the
    /// folder, which Codex has not been told.
    async fn opens_in_part(&self, action: &ProgramAction<'_>, folder: &Path) -> bool {
        match action.reach_now().await {
            Ok(now) if may_write(&now, folder) => {
                !self.confinement.untold_in(folder, &now).is_empty()
            }
            _ => action.opens_only_part_of(folder).await,
        }
    }

    /// Have the answer say that the places `shut` stay so. Of a folder and a
    /// place inside it, Codex goes by what is said of the place.
    fn answer_with(&self, shut: Vec<Value>) {
        if shut.is_empty() {
            return;
        }
        let entries = &mut self.told().given["fileSystem"]["entries"];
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

#[async_trait]
impl Named for NamedFolders {
    async fn have(&self, action: &ProgramAction<'_>) -> Result<Result<(), Refused>, AgentError> {
        if let Err(network) = self.withhold_the_network(action).await {
            return Ok(Err(network));
        }
        // A pattern, or a place Codex has a word for, is no one thing.
        if self.unreadable {
            return Ok(Err(action.not_offered(&unconfined()).await.into()));
        }
        let confinement = &self.confinement;
        let mut wanted = Vec::new();
        for (path, access) in &self.folders {
            let resolved = resolved(path, &self.directory);
            let Some((resolved, resource)) = resolved.and_then(|path| {
                let resource = Resource::folder(path.to_str()?, *access);
                Some((path, resource))
            }) else {
                return Ok(Err("a folder it names cannot be found".into()));
            };
            if confinement.hides(&resolved) {
                return Ok(Err(Refused {
                    nameable: Nameable::Nowhere,
                    ..action.not_offered(&resource).await.into()
                }));
            }
            // Its sandbox shows a command whatever it does not hide.
            if *access == LocationAccess::Write && !confinement.may_write(&resolved) {
                // Nobody is asked for what a yes would not give.
                if self.lasts == Lasts::ForTheCommand && self.opens_in_part(action, &resolved).await
                {
                    return Ok(Err(only_for_the_turn(action, &resource).await));
                }
                wanted.push((resolved, resource));
            }
        }
        let reviewed = match self.lasts {
            Lasts::ForTheCommand => Reviewed::Next,
            Lasts::ForTheTurn => Reviewed::No,
        };
        Ok(action
            .have(&wanted, reviewed, may_write)
            .await?
            .map_err(Refused::from))
    }

    /// Codex keeps the folders it is given, so the turn ends should one that
    /// the session has be closed again ([`Confinement::opens_more_than`]).
    async fn give(&self, action: &ProgramAction<'_>) -> Result<Result<(), Refused>, AgentError> {
        let confinement = &self.confinement;
        let folders: Vec<PathBuf> = self
            .folders
            .iter()
            .filter(|(_, access)| *access == LocationAccess::Write)
            .filter_map(|(path, _)| resolved(path, &self.directory))
            .filter(|folder| !confinement.may_write(folder))
            .collect();
        if folders.is_empty() {
            return Ok(Ok(()));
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
            if self.lasts == Lasts::ForTheCommand && !untold.is_empty() {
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
            Ok(now) if open && !confinement.gave_more_than_opens(&now) => {
                self.answer_with(shut);
                Ok(Ok(()))
            }
            Ok(_) => Err(AgentError::AccessWithdrawn),
            Err(error) => Ok(Err(error.into())),
        }
    }
}

/// Refuse `resource` to one command, which its model can have for the turn.
async fn only_for_the_turn(action: &ProgramAction<'_>, resource: &Resource) -> Refused {
    Refused {
        nameable: Nameable::ForTheTurn,
        ..action.not_had(resource).await.into()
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
