//! Google's Antigravity CLI, driven over the Agent Client Protocol it speaks
//! to editors.
//!
//! The program's own tools cannot be told to stand down, so beside the
//! session's tools its model also has the program's for commands and files.
//! The program is started under settings that have it ask leave for each of
//! them, and every request comes to the turn. The settings are kept in a
//! folder of their own beside the person's, which are left as they are.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use serde_json::{Value, json};
use swage_agent::{OwnCall, OwnCallEnd};
use swage_core::{Effort, ToolCall};
use swage_protocol::client::conversation::ToolExecution;
use swage_protocol::client::settings::{DiscoveredModel, EffortCapability, ListedCapabilities};
use tokio::sync::oneshot;

use super::link::{SERVER_NAME, ToolLink};
use super::process::{Launch, Launcher, Running};
use super::program::{CallUsage, Failure, Heard, Program, Task, Worker, count, start};
use super::requests::{
    ActionKind, Asked, COMMAND_TOOL, EDIT_TOOL, OwnAction, OwnSandbox, READ_TOOL, WRITE_TOOL,
};
use super::{account, inputs};

/// The program's folder of settings for turns run here, beside its others.
const SETTINGS_FOLDER: &str = "swage";

/// The answer the program gives where nobody is signed in.
const AUTHENTICATION_REQUIRED: i64 = -32000;

/// Where the program keeps what is its own, in the person's home.
const PROGRAM_HOME: &str = ".gemini/antigravity-cli";

/// Have the program ask leave for everything it can be told to ask about,
/// and keep its commands in its sandbox where they do not ask to leave it.
fn settings() -> Value {
    json!({
        "enableTerminalSandbox": true,
        "permissions": {
            "allow": [],
            "deny": [],
            "ask": [
                "command(*)",
                "unsandboxed(*)",
                "read_file(*)",
                "write_file(*)",
                "read_url(*)",
                "execute_url(*)",
                "download_url(*)",
                "mcp(*)",
            ],
        },
    })
}

/// Write the settings where they are not already as they should be. The
/// file is put in place whole, since another turn may be starting on it.
fn put_settings(home: &Path) -> std::io::Result<()> {
    let folder = home.join(SETTINGS_FOLDER);
    let path = folder.join("settings.json");
    let wanted = settings();
    let current = std::fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
    if current.as_ref() == Some(&wanted) {
        return Ok(());
    }
    std::fs::create_dir_all(&folder)?;
    let file = tempfile::NamedTempFile::new_in(&folder)?;
    serde_json::to_writer_pretty(&file, &wanted)?;
    file.persist(&path)?;
    Ok(())
}

/// Antigravity at a turn's work.
pub(super) struct Antigravity;

#[async_trait]
impl Worker for Antigravity {
    async fn run(&self, task: &Task<'_>) -> Result<(), Failure> {
        account::ensure_allowed(Program::Antigravity, task, false).await?;
        let link = ToolLink::for_task(task).await?;
        run(task, &link).await
    }
}

async fn run(task: &Task<'_>, link: &ToolLink) -> Result<(), Failure> {
    let home = task
        .launcher
        .variable("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| Failure::NotReady("the gateway has no home folder set".to_owned()))?
        .join(PROGRAM_HOME);
    put_settings(&home).map_err(|error| {
        Failure::NotReady(format!(
            "its settings for this turn could not be written: {error}"
        ))
    })?;
    let mut args: Vec<_> = ["acp", "--sandbox", "--cli_dir_name", SETTINGS_FOLDER]
        .map(Into::into)
        .into();
    for root in task.roots.iter().filter(|root| *root != task.directory) {
        args.extend(["--add-dir".into(), root.into()]);
    }
    let running = start(
        task.launcher,
        Launch {
            command: task.command.to_owned(),
            args,
            environment: Vec::new(),
            directory: Some(task.directory.to_owned()),
        },
    )?;
    let mut work = Work {
        task,
        link,
        running,
        home,
        conversation: String::new(),
        answering: false,
        steer: false,
        pictures: false,
        counted: CallUsage::default(),
        preceding: 0,
        requests: 0,
        answers: FuturesUnordered::new(),
    };
    let done = work.through().await;
    work.running.finish().await;
    done
}

/// An answer to one of the program's requests, once there is one. None
/// where the turn is ending.
type Answer<'a> = BoxFuture<'a, Option<Reply>>;

/// What the program is answered.
struct Reply {
    message: Value,
    /// What the answer lets the program do itself.
    lets: Option<OwnCall>,
}

impl From<Value> for Reply {
    fn from(message: Value) -> Self {
        Self {
            message,
            lets: None,
        }
    }
}

struct Work<'a> {
    task: &'a Task<'a>,
    link: &'a ToolLink,
    running: Running,
    home: PathBuf,
    conversation: String,
    /// Whether the prompt is being worked on: what the program says before
    /// it is about other things.
    answering: bool,
    steer: bool,
    pictures: bool,
    /// What the program has counted for the prompt so far.
    counted: CallUsage,
    /// How many results came before the last response it has counted.
    preceding: usize,
    requests: u64,
    answers: FuturesUnordered<Answer<'a>>,
}

/// A complete prompt has gone down the pipe. Even Stop and a lost
/// connection cannot safely put it back in the queue. Only an explicit
/// refusal before the hand-off leaves it there.
struct Submitted<'a> {
    task: &'a Task<'a>,
    offer: Option<swage_agent::request_input::InputOffer>,
}

impl Drop for Submitted<'_> {
    fn drop(&mut self) {
        if let Some(offer) = self.offer.take() {
            self.task.hear(Heard::InputSubmitted(offer));
        }
    }
}

impl Work<'_> {
    async fn through(&mut self) -> Result<(), Failure> {
        let task = self.task;
        let hello = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false,
                    },
                }),
            )
            .await?;
        // Before 1.5.0 a concurrent session/prompt could end the session.
        self.steer = inputs::supports(
            &hello["agentInfo"]["version"],
            semver::Version::new(1, 5, 0),
        );
        self.pictures = hello["agentCapabilities"]["promptCapabilities"]["image"] == true;
        let mut opening = json!({
            "cwd": task.directory,
            "mcpServers": [{
                "type": "http",
                "name": SERVER_NAME,
                "url": self.link.url,
                "headers": [{ "name": "Authorization", "value": self.link.authorization }],
            }],
            "_meta": { "antigravity": { "systemPrompt": { "append": task.instructions } } },
        });
        let opened = match task.conversation {
            Some(conversation) => {
                opening["sessionId"] = conversation.into();
                self.request("session/resume", opening).await?;
                conversation.to_owned()
            }
            None => self.request("session/new", opening).await?["sessionId"]
                .as_str()
                .ok_or_else(|| Failure::Failed("it named no conversation".to_owned()))?
                .to_owned(),
        };
        self.conversation = opened;
        task.hear(Heard::Conversation(self.conversation.clone()));
        let options = self.choose("model", task.model).await?;
        self.note_model(&options);
        if let Some(effort) = task.effort {
            self.choose("thought_level", effort.as_str()).await?;
        }
        self.answering = true;
        let ended = self
            .request("session/prompt", self.prompt(&task.opening())?)
            .await?;
        self.count_calls(&ended["usage"]);
        match ended["stopReason"].as_str() {
            Some("end_turn") => Ok(()),
            reason => Err(Failure::Failed(format!(
                "it stopped short of a reply ('{}')",
                reason.unwrap_or("no reason given")
            ))),
        }
    }

    fn prompt(&self, parts: &[swage_core::ContentPart]) -> Result<Value, Failure> {
        if !self.pictures
            && parts
                .iter()
                .any(|part| matches!(part, swage_core::ContentPart::ImageUrl { .. }))
        {
            return Err(Failure::Failed(
                "this version does not accept pictures".into(),
            ));
        }
        let blocks = inputs::blocks(
            parts,
            |mime, data| json!({"type":"image","mimeType":mime,"data":data}),
        )?;
        Ok(json!({"sessionId":self.conversation,"prompt":blocks}))
    }

    async fn choose(&mut self, option: &str, value: &str) -> Result<Value, Failure> {
        self.request(
            "session/set_config_option",
            json!({ "sessionId": self.conversation, "configId": option, "value": value }),
        )
        .await
    }

    async fn send(&mut self, method: &str, params: Value) -> Result<u64, Failure> {
        self.requests += 1;
        let id = self.requests;
        self.running
            .send(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await
            .map_err(|_| Failure::closed(&self.running))?;
        Ok(id)
    }

    /// An accepted correction closes the previous prompt, even while
    /// chunks of its answer are still coming. Keep one outstanding
    /// successor and follow the exchange to the last prompt's answer.
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, Failure> {
        let mut id = self.send(method, params).await?;
        let task = self.task;
        let mut offers = std::pin::pin!(task.offers());
        let mut submitted = Submitted { task, offer: None };
        let mut held: Option<inputs::Candidate> = None;
        loop {
            let message = tokio::select! {
                biased;
                Some(answer) = self.answers.next() => {
                    if let Some(Reply { message, lets }) = answer {
                        // The program says what came of a call and not that
                        // it began, so one cut off is known from here.
                        if let Some(call) = lets {
                            self.task.hear(Heard::Began(call));
                        }
                        self.running
                            .send(&message)
                            .await
                            .map_err(|_| Failure::closed(&self.running))?;
                    }
                    continue;
                }
                message = self.running.next() => message
                    .map_err(|error| Failure::broken(&error))?
                    .ok_or_else(|| Failure::closed(&self.running))?,
                // Keep listening even while ACP refuses prompts during
                // a permission question. Only write after the answer.
                Some(candidate) = offers.next(), if self.answering && self.steer
                    && held.is_none() && !task.turn.is_closing() => {
                    held = Some(candidate);
                    continue;
                }
                () = std::future::ready(()), if held.is_some() && submitted.offer.is_none()
                    && self.answers.is_empty() && !task.turn.is_closing() => {
                    let Some(candidate) = held.take() else { continue };
                    let Ok(params) = self.prompt(&candidate.parts) else {
                        tracing::warn!("Antigravity could not take a picture, leaving the message queued");
                        continue;
                    };
                    if task.turn.is_closing() { continue; }
                    self.send("session/prompt", params).await?;
                    submitted.offer = Some(candidate.offer);
                    continue;
                }
            };
            match (message["method"].as_str(), message.get("id")) {
                (Some("session/request_permission"), Some(_)) => self.asked_leave(&message),
                (Some(_), Some(asked)) => {
                    let refusal = json!({
                        "jsonrpc": "2.0",
                        "id": asked,
                        "error": { "code": -32601, "message": "not supported" },
                    });
                    self.answers
                        .push(Box::pin(async move { Some(refusal.into()) }));
                }
                (Some("session/update"), None) if self.answering => {
                    self.heard(&message["params"]["update"]);
                }
                (None, Some(answered))
                    if submitted.offer.is_some() && *answered == self.requests =>
                {
                    if message.get("error").is_some() {
                        // A question crossed our write. The original
                        // prompt is still running and owns its answer.
                        submitted.offer = None;
                        continue;
                    }
                    // The successor itself has finished.
                    return Ok(message["result"].clone());
                }
                (None, Some(answered)) if *answered == id => {
                    if let Some(offer) = submitted.offer.take() {
                        task.hear(Heard::InputSubmitted(offer));
                        self.count_calls(&message["result"]["usage"]);
                        self.counted = CallUsage::default();
                        id = self.requests;
                        continue;
                    }
                    return match message.get("error") {
                        None => Ok(message["result"].clone()),
                        Some(error) if error["code"] == AUTHENTICATION_REQUIRED => {
                            Err(Failure::SignedOut)
                        }
                        Some(error) => Err(Failure::Failed(
                            error["message"]
                                .as_str()
                                .unwrap_or("it gave no reason")
                                .to_owned(),
                        )),
                    };
                }
                _ => {}
            }
        }
    }

    fn heard(&mut self, update: &Value) {
        let said = || update["content"]["text"].as_str().unwrap_or_default();
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => {
                self.task.results.spoken();
                self.task.hear(Heard::Text {
                    message: update["messageId"].as_str().unwrap_or_default().to_owned(),
                    text: said().to_owned(),
                });
            }
            "agent_thought_chunk" => self.task.hear(Heard::Reasoning(said().to_owned())),
            "usage_update" => self.count_calls(&update["_meta"]["antigravity"]["turnUsage"]),
            "config_option_update" => self.note_model(update),
            // A call of the session's own tool is in the turn's record
            // already.
            "tool_call_update"
                if matches!(update["status"].as_str(), Some("completed" | "failed"))
                    && !is_session_call(update) =>
            {
                self.did(update);
            }
            _ => {}
        }
    }

    /// Tell the turn of something the program did itself.
    fn did(&self, update: &Value) {
        self.task.hear(Heard::Did {
            call: own_call(update),
            end: OwnCallEnd {
                result: update["rawOutput"].clone(),
                execution: if update["status"] == "completed" {
                    ToolExecution::succeeded()
                } else {
                    ToolExecution::failed()
                },
                duration_ms: None,
            },
            item: json!({
                "id": update["toolCallId"],
                "name": update["name"],
                "input": update["rawInput"],
                "output": update["rawOutput"],
                "status": update["status"],
            }),
        });
    }

    fn note_model(&self, options: &Value) {
        let options = options["configOptions"].as_array().into_iter().flatten();
        for option in options.filter(|option| option["id"] == "model") {
            if let Some(model) = option["currentValue"].as_str() {
                self.task.hear(Heard::Model {
                    model: model.to_owned(),
                    provider: None,
                });
            }
        }
    }

    /// The program counts the prompt's calls together, so each count is one
    /// more call than the last where it has grown.
    fn count_calls(&mut self, counted: &Value) {
        let Some(fresh) = count(counted, "inputTokens") else {
            return;
        };
        let cache_read = count(counted, "cachedReadTokens");
        let cache_write = count(counted, "cachedWriteTokens");
        let now = CallUsage {
            input: [cache_read, cache_write]
                .into_iter()
                .flatten()
                .fold(fresh, u32::saturating_add),
            output: count(counted, "outputTokens").unwrap_or_default(),
            cache_read,
            cache_write,
            // The program counts its cache's writes as one.
            cache_write_long: None,
        };
        let before = std::mem::replace(&mut self.counted, now);
        if now == before {
            return;
        }
        self.preceding = self.task.results.handed_over();
        let since = |now: Option<u32>, before: Option<u32>| {
            now.map(|now| now.saturating_sub(before.unwrap_or_default()))
        };
        self.task.hear(Heard::ModelCall {
            usage: Some(CallUsage {
                input: now.input.saturating_sub(before.input),
                output: now.output.saturating_sub(before.output),
                cache_read: since(now.cache_read, before.cache_read),
                cache_write: since(now.cache_write, before.cache_write),
                cache_write_long: None,
            }),
            finished: true,
        });
    }

    /// Answer a request for leave once the turn has.
    fn asked_leave(&mut self, message: &Value) {
        let id = message["id"].clone();
        let params = &message["params"];
        let option = |kind: &str| {
            let options = params["options"].as_array()?;
            let option = options.iter().find(|option| option["kind"] == kind)?;
            option.get("optionId").filter(|id| !id.is_null()).cloned()
        };
        let (allow, reject) = (option("allow_once"), option("reject_once"));
        let may_allow = allow.is_some();
        let answer = move |allowed: bool| {
            let outcome = match if allowed { allow } else { reject } {
                Some(option) => json!({ "outcome": "selected", "optionId": option }),
                None => json!({ "outcome": "cancelled" }),
            };
            json!({ "jsonrpc": "2.0", "id": id, "result": { "outcome": outcome } })
        };
        let call = &params["toolCall"];
        // Antigravity asks before both its own and session tools. Even a
        // refusal shows the model went on. A later completion would not.
        // It counts a response before asking for the calls in it, and can run
        // one to its end before it asks for the next.
        if call["toolCallId"].as_str().is_some_and(|id| !id.is_empty()) {
            self.task.results.read_through(self.preceding);
            self.task.hear(Heard::Called);
        }
        // A call is not run where the program could not then be let make it.
        if is_session_call(call) && may_allow {
            // The program allows a call three minutes and leave for one as
            // long as it takes, so the call is done before leave is given.
            let input = &call["rawInput"];
            let tool = ToolCall {
                call_id: call["toolCallId"].as_str().unwrap_or_default().to_owned(),
                name: input["ToolName"].as_str().unwrap_or_default().to_owned(),
                arguments: match &input["Arguments"] {
                    Value::Null => json!({}),
                    arguments => arguments.clone(),
                },
            };
            let link = self.link;
            self.answers.push(Box::pin(async move {
                link.run_ahead(tool).await.then(|| answer(true).into())
            }));
            return;
        }
        let (sender, decided) = oneshot::channel();
        let asked = self.task.asks.send(Asked::Action {
            action: OwnAction {
                parts: vec![self.action(call)],
                id: call["toolCallId"].as_str().unwrap_or_default().to_owned(),
                request: call.clone(),
            },
            answer: sender,
        });
        if asked.is_ok() {
            let call = own_call(call);
            self.answers.push(Box::pin(async move {
                let allowed = decided.await.ok()?.allowed;
                Some(Reply {
                    message: answer(allowed),
                    lets: (allowed && may_allow).then_some(call),
                })
            }));
        }
    }

    /// Whether `call` touches only files the program keeps for itself: the
    /// description of a tool of the session, which its model reads before
    /// calling one, and its notes on this conversation.
    fn is_own_business(&self, call: &Value) -> bool {
        let tools = self.home.join("mcp").join(SERVER_NAME);
        let notes = self.home.join("brain").join(&self.conversation);
        let paths = touched(call);
        let within = |folder: &Path| {
            !paths.is_empty()
                && paths.iter().all(|path| {
                    path.is_absolute()
                        && crate::tool::workspace::validate_path(folder, path).is_ok()
                })
        };
        match call["kind"].as_str() {
            Some("read") => within(&tools) || within(&notes),
            Some("edit") => within(&notes),
            _ => false,
        }
    }

    /// `call` as something the turn can judge.
    fn action(&self, call: &Value) -> ActionKind {
        if self.is_own_business(call) {
            return ActionKind::OwnBusiness;
        }
        let input = &call["rawInput"];
        match (call["name"].as_str(), call["kind"].as_str()) {
            (Some("run_command"), _) => ActionKind::Command {
                shown: json!({ "command": input["CommandLine"] }),
                sandbox: if input["BypassSandbox"] == true {
                    OwnSandbox::Open
                } else {
                    OwnSandbox::Roots
                },
                named: None,
            },
            (Some("read_file"), _) => ActionKind::Read {
                paths: touched(call),
            },
            (Some("write_file"), _) => ActionKind::Write {
                paths: touched(call),
                shown: json!({ "path": file_of(call), "content": input["Content"] }),
            },
            (_, Some("edit")) => ActionKind::Edit {
                paths: touched(call),
                shown: json!({ "changes": call["content"] }),
            },
            _ => ActionKind::Never("it is nothing a tool of the session does"),
        }
    }
}

/// `call`, which the program makes itself, as the call of the session's tool
/// it amounts to.
fn own_call(call: &Value) -> OwnCall {
    let input = &call["rawInput"];
    let path = &file_of(call);
    let (tool, arguments, summary) = match call["name"].as_str().unwrap_or("action") {
        "run_command" => (
            COMMAND_TOOL,
            json!({ "command": input["CommandLine"] }),
            &input["CommandLine"],
        ),
        "read_file" => (READ_TOOL, json!({ "path": path }), path),
        "write_file" => (
            WRITE_TOOL,
            json!({ "path": path, "content": input["Content"] }),
            path,
        ),
        _ if call["kind"] == "edit" => (EDIT_TOOL, input.clone(), path),
        other => (other, input.clone(), path),
    };
    OwnCall {
        id: call["toolCallId"].as_str().unwrap_or_default().to_owned(),
        tool: tool.to_owned(),
        arguments,
        summary: summary.as_str().map(str::to_owned),
    }
}

/// Whether `call` is one of a tool the turn serves.
fn is_session_call(call: &Value) -> bool {
    call["name"] == "call_mcp_tool" && call["rawInput"]["ServerName"] == SERVER_NAME
}

/// The files `call` says it touches.
fn touched(call: &Value) -> Vec<PathBuf> {
    call["locations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|location| location["path"].as_str())
        .chain(call["rawInput"]["Path"].as_str())
        .map(PathBuf::from)
        .collect()
}

/// The one file `call` reads or writes, which the program names in the call or
/// beside it.
fn file_of(call: &Value) -> Value {
    touched(call).pop().map_or(Value::Null, |path| json!(path))
}

/// The models the program offers the person signed in to it, each with the
/// levels it is listed at.
pub(super) async fn models(
    launcher: &dyn Launcher,
    command: &str,
) -> Result<Vec<DiscoveredModel>, Failure> {
    let running = start(
        launcher,
        Launch {
            command: command.to_owned(),
            args: vec!["models".into()],
            environment: Vec::new(),
            directory: None,
        },
    )?;
    let listing = running
        .output()
        .await
        .map_err(|error| Failure::broken(&error))?;
    let models = listed_models(&listing.text);
    if models.is_empty() || !listing.succeeded {
        return Err(Failure::Failed(if listing.errors.is_empty() {
            "it gave no whole list of its models".to_owned()
        } else {
            listing.errors
        }));
    }
    Ok(models)
}

/// Read a listing of one model at one level to a line, as
/// `<model>-<level>`, a tab, and `<name> (<Level>)`, or without a level for
/// a model that takes none.
fn listed_models(listing: &str) -> Vec<DiscoveredModel> {
    let mut models: Vec<(String, String, Vec<Effort>)> = Vec::new();
    for (id, name) in listing.lines().filter_map(|line| line.split_once('\t')) {
        let at_level = name
            .trim()
            .strip_suffix(')')
            .and_then(|name| name.rsplit_once(" ("))
            .and_then(|(name, level)| {
                let level = level.to_ascii_lowercase();
                let id = id.strip_suffix(&level)?.strip_suffix('-')?;
                let effort = serde_json::from_value::<Effort>(Value::String(level)).ok()?;
                Some((id, name, effort))
            });
        let (id, name, level) = match at_level {
            Some((id, name, level)) => (id, name, Some(level)),
            None => (id, name.trim(), None),
        };
        let at = models
            .iter()
            .position(|(listed, _, _)| listed == id)
            .unwrap_or_else(|| {
                models.push((id.to_owned(), name.to_owned(), Vec::new()));
                models.len() - 1
            });
        models[at].2.extend(level);
    }
    models
        .into_iter()
        .map(|(id, name, levels)| DiscoveredModel {
            id,
            listed: ListedCapabilities {
                name: Some(name),
                effort: Some(if levels.is_empty() {
                    EffortCapability::None
                } else {
                    EffortCapability::Levels {
                        levels,
                        can_disable: false,
                    }
                }),
                ..ListedCapabilities::default()
            },
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listing_of_models_by_level_gives_each_model_once_with_its_levels() {
        let listed = listed_models(
            "Available models\n\
             gemini-a-low\tGemini A (Low)\n\
             gemini-a-high\tGemini A (High)\n\
             other-b\tOther B (Thinking)\n",
        );
        let levels = |levels: &[Effort]| EffortCapability::Levels {
            levels: levels.to_vec(),
            can_disable: false,
        };
        let read: Vec<_> = listed
            .into_iter()
            .map(|model| {
                (
                    model.id,
                    model.listed.name.unwrap(),
                    model.listed.effort.unwrap(),
                )
            })
            .collect();
        assert_eq!(
            read,
            [
                (
                    "gemini-a".to_owned(),
                    "Gemini A".to_owned(),
                    levels(&[Effort::Low, Effort::High])
                ),
                (
                    "other-b".to_owned(),
                    "Other B (Thinking)".to_owned(),
                    EffortCapability::None
                ),
            ]
        );
    }
}
