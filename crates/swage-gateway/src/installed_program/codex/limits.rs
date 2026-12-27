//! Where Codex's own commands meet the session's limits, and what its model
//! is told there.
//!
//! Codex says what it does as items, and asks leave in requests that do not
//! say everything. A thread started with raw events also says what its model
//! called and was answered. From those this module tells whether a command
//! Codex asks about would leave its sandbox, and finds the commands its
//! sandbox stopped. What a limit withheld is put to its model as the session's
//! own shell puts it, in a message Codex places after the command's output.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Value, json};
use swage_agent::HostedTurn;
use swage_codex::{AppServerClient, ServerEvent};
use swage_protocol::client::resource::ResourceRefusal;
use swage_tool::admission::Admission;
use swage_tool::run_access::REFUSED;
use tokio_util::sync::CancellationToken;

use super::super::requests::COMMAND_TOOL;
use super::confinement::Confinement;
use crate::turn::{GrantedReach, ProgramAction};

/// Codex's tools that run a command, as its model calls them.
const COMMAND_CALLS: [&str; 2] = ["exec_command", "shell_command"];
/// The parameter in which a call of one names a folder it needs.
pub(super) const NAMES_FOLDERS_IN: &str = "additional_permissions";
/// The tool in which its model names a folder it needs for the rest of the
/// turn.
pub(super) const NAMES_FOR_THE_TURN_IN: &str = "request_permissions";

/// What its model reads before the refusal's data. Codex's tools take a
/// folder's path and not its name here, and its own sandbox may be shut to a
/// folder the session has, so this is not what the session's own tools say of
/// the same data (`swage_tool::run_access::about_refused`). It is one line:
/// the data starts on the next.
const LACKED: &str = "Swage, which holds this conversation to limits, stopped or refused what you just did. Nothing is wrong with the machine, even where a command's output blames it, as \"Read-only file system\" does. The JSON below gives what was missing in `lacks`, and in `open` what you already have: if something there would do, use that. To get a folder in `lacks`, give its path, without the `folder:` before it, in `additional_permissions` when you run the command again, or in `request_permissions` to have it for the rest of this turn. One whose `standing` is `has` or `can_take` is then yours with nobody asked; for `must_ask` the person is asked first. Where there is a `because`, or `standing` is `cannot_have`, asking the same again gets the same answer. `declined` is the person's no, so do not reach the thing another way. `not_found` means nothing is at that path: for a new folder, name the nearest one above it that exists. `unconfined` marked `not_offered` means you asked for too much at once: name each folder by its own absolute path, and ask for the network only with the one command that needs it. Otherwise do what does not need it, and say in your reply what you left undone and what it needed. What was missing:";
/// The same, of a place that Codex's sandbox hides until its next turn
/// whatever the session is given meanwhile. Its data says `cannot_have`,
/// which is so of Codex's own commands and not of the session's tools.
const LACKED_BY_OWN_COMMANDS: &str = "Swage keeps this place private, and your own commands cannot be given it during this turn, whatever you name and whoever agrees: that is what `cannot_have` means in the JSON below. The `shell` tool can be given it. If the work needs it, make the call with `shell`, with the `name` from `lacks` in its `needs`. Unless you have the place already, the person is asked first and the call waits for the answer. What was missing:";

/// A thread, and the id of a call on it, which the item and the request about
/// the call have too.
type Key = (String, String);

fn key(params: &Value, id_path: &str) -> Option<Key> {
    Some((
        params["threadId"].as_str()?.to_owned(),
        params.pointer(id_path)?.as_str()?.to_owned(),
    ))
}

/// A command of Codex's that ended inside its sandbox, with what it said.
pub(super) struct Ended {
    thread_id: String,
    call_id: String,
    output: String,
}

#[derive(Default)]
struct Calls {
    /// The commands its model called, and whether each stays in the sandbox.
    confined: HashMap<Key, bool>,
    ended: HashSet<Key>,
}

/// What Codex's own actions may do in the turn, and what it has tried.
pub(super) struct Limits {
    pub(super) confinement: Arc<Confinement>,
    calls: Mutex<Calls>,
}

impl Limits {
    pub(super) fn new(confinement: Arc<Confinement>) -> Self {
        Self {
            confinement,
            calls: Mutex::default(),
        }
    }

    fn calls(&self) -> MutexGuard<'_, Calls> {
        self.calls.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Note what `event` says of a command. Gives back one that has ended.
    pub(super) fn note(&self, event: &ServerEvent) -> Option<Ended> {
        let params = &event.params;
        let item = &params["item"];
        let (key, output) = match (event.method.as_str(), item["type"].as_str()?) {
            ("rawResponseItem/completed", "function_call") => {
                if COMMAND_CALLS.contains(&item["name"].as_str()?) {
                    let key = key(params, "/item/call_id")?;
                    self.calls().confined.insert(key, stays_confined(item));
                }
                return None;
            }
            ("rawResponseItem/completed", "function_call_output") => {
                let key = key(params, "/item/call_id")?;
                if !self.calls().confined.contains_key(&key) {
                    return None;
                }
                (key, text_of(&item["output"]))
            }
            ("item/completed", "commandExecution") => (
                key(params, "/item/id")?,
                item["aggregatedOutput"].as_str()?.to_owned(),
            ),
            _ => return None,
        };
        let mut calls = self.calls();
        if calls.confined.get(&key) == Some(&false) || !calls.ended.insert(key.clone()) {
            return None;
        }
        let (thread_id, call_id) = key;
        Some(Ended {
            thread_id,
            call_id,
            output,
        })
    }

    /// Whether the command `params` asks leave for would run outside Codex's
    /// sandbox. The request says so only of one that names what it lacks. Of
    /// any other the model's call says it, and one whose call is not known
    /// is taken to leave.
    pub(super) fn leaves_the_sandbox(&self, params: &Value) -> bool {
        if params["additionalPermissions"].is_object() {
            return false;
        }
        let confined =
            key(params, "/itemId").and_then(|key| self.calls().confined.get(&key).copied());
        params["kind"] == "writeStdin" || confined != Some(true)
    }
}

/// Whether the command `call` runs is kept in the sandbox when it is allowed.
fn stays_confined(call: &Value) -> bool {
    call["arguments"]
        .as_str()
        .and_then(|arguments| serde_json::from_str::<Value>(arguments).ok())
        .is_some_and(|arguments| {
            matches!(
                arguments["sandbox_permissions"].as_str(),
                None | Some("use_default" | "with_additional_permissions")
            )
        })
}

/// What a call's answer says, which is text or a list of parts.
fn text_of(output: &Value) -> String {
    match output {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Record what a limit withheld from a command that has ended, and tell
/// Codex's model.
pub(super) async fn explain(
    client: &AppServerClient,
    turn: &HostedTurn,
    reach: Option<&dyn GrantedReach>,
    limits: &Limits,
    ended: &Ended,
) {
    let action = reach.and_then(|reach| {
        // It asks nothing, so nobody waits for an answer.
        let gone = CancellationToken::new();
        ProgramAction::new(
            turn,
            reach,
            COMMAND_TOOL,
            &ended.call_id,
            Value::Null,
            &gone,
            &Admission::default(),
        )
    });
    let Some(action) = action else {
        return;
    };
    let open = |folder: &Path| limits.confinement.may_write(folder);
    if let Some(refusal) = action.stopped(&ended.output, open).await {
        tell(client, &ended.thread_id, refusal, Some(NAMES_FOLDERS_IN)).await;
    }
}

/// Tell the model on `thread_id` what it lacked, and where to name it for its
/// own commands to have it in this turn, if they could.
pub(super) async fn tell(
    client: &AppServerClient,
    thread_id: &str,
    mut refusal: ResourceRefusal,
    name_in: Option<&str>,
) {
    let says = if let Some(name_in) = name_in {
        refusal.name_in = Some(name_in.to_owned());
        LACKED
    } else {
        LACKED_BY_OWN_COMMANDS
    };
    let text = format!("{says}\n{}", json!({ REFUSED: refusal }));
    let message = json!({
        "threadId": thread_id,
        "items": [{
            "type": "message",
            "role": "developer",
            "content": [{ "type": "input_text", "text": text }],
        }],
    });
    // The refusal stands and is recorded whether or not its model hears why.
    if let Err(error) = client.request("thread/inject_items", message).await {
        tracing::warn!(%error, "Codex's model was not told what it lacked");
    }
}
