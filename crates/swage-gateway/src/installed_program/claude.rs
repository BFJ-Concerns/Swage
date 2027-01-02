//! Claude Code, run in its print mode with messages as lines of JSON.
//!
//! Everything the model does goes through the session's tools: the program's
//! own tools stand down, since each has a counterpart among them that
//! already answers to the session's grants, sandbox and record. The
//! program's settings files are left out for the same reason, and because
//! the session gives its instructions itself. Where the person says it is to
//! work on what they set it up with, which their own file can hold, the
//! program is given that much of the file ([`OwnSetup`]). The program signs
//! in, calls its model and runs its agent as it always does.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Map, Value, json};
use swage_agent::request_input::InputOffer;
use swage_core::ContentPart;
use swage_protocol::client::settings::{DiscoveredModel, EffortCapability, ListedCapabilities};
use tokio::io::AsyncWriteExt;
use uuid::Uuid;

use super::link::{SERVER_NAME, ToolLink};
use super::process::{Launch, Launcher, Running};
use super::program::{CallUsage, Failure, Heard, Program, Task, Worker, count, start};
use super::{account, inputs};

/// Where the person has moved the program's own folder to, which holds its
/// sign-in, its settings and its conversations.
const FOLDER_VARIABLE: &str = "CLAUDE_CONFIG_DIR";

/// What has the program find its folder where the person keeps it.
pub(super) fn folder_moved(launcher: &dyn Launcher) -> Vec<(&'static str, OsString)> {
    launcher
        .variable(FOLDER_VARIABLE)
        .map(|folder| (FOLDER_VARIABLE, folder))
        .into_iter()
        .collect()
}

/// The environment the program answers in.
fn environment(launcher: &dyn Launcher) -> Vec<(&'static str, OsString)> {
    let mut environment = told();
    environment.extend(folder_moved(launcher));
    environment
}

/// What the program is told in its environment, whoever it works for.
fn told() -> Vec<(&'static str, OsString)> {
    [
        // A tool may work, or wait on the person, for as long as it needs.
        ("MCP_TOOL_TIMEOUT", "100000000"),
        ("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT", "0"),
        // The session's tools bound their own results. What the program cut
        // short would go to a file its model has no tool to read.
        ("MAX_MCP_OUTPUT_TOKENS", "1000000"),
        // The model is shown every tool at once, as on any other turn.
        ("ENABLE_TOOL_SEARCH", "false"),
        // The session has its own instructions and memory.
        ("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1"),
        ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
        ("CLAUDE_CODE_DISABLE_GIT_INSTRUCTIONS", "1"),
    ]
    .map(|(name, value)| (name, value.into()))
    .into()
}

/// What the person set the program up to work on: the part of their own
/// settings file that says where its model is, what signs it in there and
/// what its models are called, in a file of its own for one run.
///
/// The program is not left to read the person's file itself, which can also
/// give it an output style, a language, an agent to be, plugins with tools
/// and instructions, and commands to run beside its work, and no switch
/// turns all of those off and leaves it the session's tools. Since what is
/// handed on is named here, a setting a later version brings stays out.
///
/// A project's settings are never read: whoever wrote the project is not the
/// person.
pub(super) struct OwnSetup {
    file: OsString,
    _folder: tempfile::TempDir,
}

/// The settings handed on, beside `env`.
const SETUP_SETTINGS: &[&str] = &[
    "apiKeyHelper",
    "awsAuthRefresh",
    "awsCredentialExport",
    "gcpAuthRefresh",
    "availableModels",
    "modelOverrides",
    "modelPicker",
];

/// The switches of the program's own that are part of how it reaches its
/// model and what that model takes, by how their names begin after
/// `CLAUDE_CODE_`. Any other could bring a plugin into the turn or put its
/// own choice before the session's.
const SETUP_SWITCHES: &[&str] = &[
    "ALWAYS_ENABLE_EFFORT",
    "API_KEY_HELPER_",
    "ATTRIBUTION_HEADER",
    "AWS_",
    "CERT_STORE",
    "CLIENT_",
    "DISABLE_",
    "ENABLE_GATEWAY_",
    "EXTRA_BODY",
    "GATEWAY_",
    "GOOGLE_",
    "GZIP_",
    "MAX_",
    "OAUTH_",
    "PROMPT_CACHE_",
    "PROXY_",
    "SKIP_ANTHROPIC_",
    "SKIP_BEDROCK_",
    "SKIP_FOUNDRY_",
    "SKIP_MANTLE_",
    "SKIP_VERTEX_",
    "USE_",
];

/// Whether a variable the person's settings give the program is handed on.
/// One that is no switch of the program's may be what a command that signs
/// it in reads.
fn of_the_setup(variable: &str) -> bool {
    match variable.strip_prefix("CLAUDE_CODE_") {
        Some(switch) => SETUP_SWITCHES.iter().any(|name| switch.starts_with(name)),
        None => !variable.starts_with("CLAUDE_"),
    }
}

/// The part of the person's `settings` the program works on. The program
/// lets what a settings file gives a variable stand before what it was
/// started with, so what a turn is always told is said here too.
fn setup_in(settings: &Value) -> Value {
    let given = settings["env"].as_object().into_iter().flatten();
    let mut variables: Map<_, _> = given
        .filter(|(name, _)| of_the_setup(name))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    variables.extend(
        told()
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value.to_string_lossy().into())),
    );
    let mut setup = json!({ "env": variables });
    for name in SETUP_SETTINGS {
        if let Some(value) = settings.get(*name) {
            setup[*name] = value.clone();
        }
    }
    setup
}

/// The settings that each name a command, which signs the program in.
const SIGN_IN_COMMANDS: &[&str] = &[
    "apiKeyHelper",
    "awsAuthRefresh",
    "awsCredentialExport",
    "gcpAuthRefresh",
];

/// What of the `setup` handed on could sign somebody in, as far as can be
/// told from it: by the name something has, or by its look. A key that a
/// command prints, or that is set in a script the program is started by, is
/// in no setting and cannot be known here.
fn secrets_in(setup: &Value) -> Vec<String> {
    let mut secrets = Vec::new();
    for (name, value) in setup["env"].as_object().into_iter().flatten() {
        let value = text_of(value);
        if name == "ANTHROPIC_CUSTOM_HEADERS" {
            for (name, value) in value.lines().filter_map(|line| line.split_once(':')) {
                find_secrets(name, value, &mut secrets);
            }
        } else {
            find_secrets(name, &value, &mut secrets);
        }
    }
    for name in SIGN_IN_COMMANDS {
        secrets.extend(keys_among(&text_of(&setup[*name])));
    }
    secrets.retain(|secret| is_told_from_words(secret));
    secrets
}

fn text_of(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

/// Add to `secrets` what of `value`, which goes by `name`, could sign
/// somebody in: all of it where the name says so, and otherwise the parts
/// that are named or look like a key.
fn find_secrets(name: &str, value: &str, secrets: &mut Vec<String>) {
    let value = value.trim();
    if let Ok(Value::Object(parts)) = serde_json::from_str(value) {
        for (name, value) in &parts {
            find_secrets(name, &text_of(value), secrets);
        }
    } else if let Ok(address) = url::Url::parse(value)
        && address.has_host()
    {
        // A key is given as the name alone where there is no password.
        let signed_in_as = address.password().unwrap_or(address.username());
        secrets.extend(as_written_and_meant(signed_in_as));
        for (name, value) in address.query_pairs() {
            find_secrets(&name, &value, secrets);
        }
        for part in address.path_segments().into_iter().flatten() {
            secrets.extend(keys_among(part));
        }
    } else {
        if let Some(password) = password_in(value) {
            secrets.extend(as_written_and_meant(password));
        }
        find_secrets_in_text(name, value, secrets);
    }
}

/// `part` of an address as it is written there, and as it is meant.
fn as_written_and_meant(part: &str) -> [String; 2] {
    let meant = percent_encoding::percent_decode_str(part).decode_utf8_lossy();
    [part.to_owned(), meant.into_owned()]
}

/// The password in `address`, where it is one that is not written in full: it
/// can lack its scheme, or have a character in its password that ends the
/// host.
fn password_in(address: &str) -> Option<&str> {
    let address = address
        .split_once("://")
        .map_or(address, |(_, address)| address);
    let (signed_in_as, host) = address.rsplit_once('@')?;
    let (_, password) = signed_in_as.split_once(':')?;
    (!host.is_empty() && !address.contains(char::is_whitespace)).then_some(password)
}

/// [`find_secrets`], in a `value` that is not made of named parts and is no
/// whole address.
fn find_secrets_in_text(name: &str, value: &str, secrets: &mut Vec<String>) {
    if names_a_secret(name) && !is_a_place(value) {
        secrets.push(value.to_owned());
        if name.to_ascii_uppercase().ends_with("COOKIE") {
            let cookies = value.split(';').filter_map(|cookie| cookie.split_once('='));
            // Any of them may be the one that signs in, and a short one that
            // does not say so is as likely a preference.
            secrets.extend(
                cookies
                    .map(|(name, value)| (name, value.trim()))
                    .filter(|(name, value)| names_a_secret(name) || value.len() >= SHORTEST_KEY)
                    .map(|(_, value)| value.to_owned()),
            );
        } else if let Some((_, value)) = value.split_once(' ') {
            // An `Authorization` names its scheme first.
            secrets.push(value.trim().to_owned());
        }
    } else if !name.to_ascii_uppercase().contains("MODEL") {
        let named = value
            .split([',', '\n'])
            .filter_map(|part| part.split_once('='))
            .filter(|(name, _)| names_a_secret(name));
        for (name, value) in named {
            find_secrets(name, value, secrets);
        }
        secrets.extend(keys_among(value));
    }
}

/// The parts of `text` that look like a key, whatever they are called.
fn keys_among(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "-_.+/~".contains(c)))
        // A path is no key, and an error that names one is of use.
        .filter(|word| !word.starts_with(['/', '.', '~']) && looks_like_a_key(word))
        .map(str::to_owned)
}

/// Whether `value`, which goes by the name of a secret, says instead where one
/// is kept. A key can begin as a path does, but has no such ending as the name
/// of a file.
fn is_a_place(value: &str) -> bool {
    let path = std::path::Path::new(value);
    let begins_as_one = ["/", "~/", "./", "../"]
        .iter()
        .any(|begins| value.starts_with(begins));
    begins_as_one
        && !value.contains(char::is_whitespace)
        && (path.extension().is_some() || path.exists())
}

/// Whether `word` holds a long run of letters and digits together, as keys do
/// and the names of models, regions and hosts do not, or is made of short
/// groups of them, as a UUID is.
fn looks_like_a_key(word: &str) -> bool {
    let has_a_digit = |run: &str| run.contains(|c: char| c.is_ascii_digit());
    let has_a_letter = |run: &str| run.contains(|c: char| c.is_ascii_alphabetic());
    let long_run = word
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|run| run.len() >= LONG_RUN && has_a_digit(run) && has_a_letter(run));
    let groups: Vec<_> = word.split(['-', '_']).collect();
    let of_groups = groups.len() >= 3
        && groups.iter().all(|group| {
            group.len() >= SHORTEST_GROUP && group.chars().all(|c| c.is_ascii_alphanumeric())
        })
        && groups.iter().map(|group| group.len()).sum::<usize>() >= LONG_RUN
        && has_a_letter(word)
        // A name that ends in a date has digits in one group alone.
        && groups.iter().filter(|group| has_a_digit(group)).count() * 2 >= groups.len();
    long_run || of_groups
}

/// The fewest characters of each group in a key that is made of them.
const SHORTEST_GROUP: usize = 4;

/// The fewest characters of a run that no ordinary word or name has.
const LONG_RUN: usize = 16;

/// The fewest characters of what is taken for a key by its length alone.
const SHORTEST_KEY: usize = 8;

/// The fewest of one that has more than letters in it.
const SHORTEST_MIXED_KEY: usize = 4;

/// Whether what could be a key can be hidden and leave other text readable:
/// a short stand-in such as `none`, a switch and a count turn up in any text.
fn is_told_from_words(secret: &str) -> bool {
    let mixed =
        secret.contains(char::is_alphabetic) && secret.contains(|c: char| !c.is_alphabetic());
    let length = secret.chars().count();
    length >= SHORTEST_KEY || (mixed && length >= SHORTEST_MIXED_KEY)
}

/// Whether what goes by `name` is a secret, by the words of the name. One that
/// ends in what else it is, such as how long a key lasts or the file it is in,
/// is not.
fn names_a_secret(name: &str) -> bool {
    let name = name.trim().to_ascii_uppercase();
    let is_of_a_secret = name
        .rsplit(['_', '-'])
        .next()
        .is_some_and(|last| matches!(last, "MS" | "FILE" | "PATH" | "DIR"));
    !is_of_a_secret
        && name != KEY_FILE_VARIABLE
        && name.split(['_', '-']).any(|part| {
            matches!(part, "PASS" | "AUTH" | "AUTHORIZATION")
                || SECRET_ENDINGS.iter().any(|ending| part.ends_with(ending))
        })
}

/// Names the file the program's client key is in, for all it says.
const KEY_FILE_VARIABLE: &str = "CLAUDE_CODE_CLIENT_KEY";

/// How a word that names a secret ends, `apiKey` and `authtoken` included.
const SECRET_ENDINGS: &[&str] = &[
    "KEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "COOKIE",
];

impl OwnSetup {
    /// What the program that `launcher` starts is set up to work on. The
    /// file may hold a key, so nobody else on the machine may read it.
    pub(super) async fn of(launcher: &dyn Launcher) -> Result<Self, Failure> {
        let folder = launcher
            .variable(FOLDER_VARIABLE)
            .map(PathBuf::from)
            .or_else(|| Some(PathBuf::from(launcher.variable("HOME")?).join(".claude")));
        let settings = match folder {
            Some(folder) => {
                let path = folder.join("settings.json");
                let unreadable = |error: &dyn std::fmt::Display| {
                    Failure::Failed(format!(
                        "its settings file {} could not be read: {error}",
                        path.display()
                    ))
                };
                match tokio::fs::read(&path).await {
                    Ok(settings) => {
                        serde_json::from_slice(&settings).map_err(|error| unreadable(&error))?
                    }
                    // Signed in some other way, such as with a key it asked
                    // for and kept itself.
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Value::Null,
                    Err(error) => return Err(unreadable(&error)),
                }
            }
            None => Value::Null,
        };
        let setup = setup_in(&settings);
        for secret in secrets_in(&setup) {
            launcher.conceal(&secret);
        }
        let folder = launcher.folder().map_err(|error| unwritten(&error))?;
        let file = private_file(folder.path(), "setup.json", &setup.to_string())
            .await
            .map_err(|error| unwritten(&error))?;
        Ok(Self {
            file,
            _folder: folder,
        })
    }

    /// What the program is set up to work on, where it may work on that.
    pub(super) async fn if_allowed(
        launcher: &dyn Launcher,
        on_own_setup: bool,
    ) -> Result<Option<Self>, Failure> {
        match on_own_setup {
            true => Self::of(launcher).await.map(Some),
            false => Ok(None),
        }
    }
}

/// Has the program read none of its settings files, and work on `setup`
/// where it is given one. Asked what it works on, it answers for the same.
pub(super) fn settings_read(setup: Option<&OwnSetup>) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["--setting-sources".into(), "".into()];
    if let Some(setup) = setup {
        args.extend(["--settings".into(), setup.file.clone()]);
    }
    args
}

fn unwritten(error: &std::io::Error) -> Failure {
    Failure::NotReady(format!(
        "what it needs to start could not be written: {error}"
    ))
}

/// The arguments every run in lines of JSON shares, beside
/// [`settings_read`].
const SPEAKS_JSON: &[&str] = &[
    "-p",
    "--verbose",
    "--output-format",
    "stream-json",
    "--strict-mcp-config",
];

fn speaks_json(setup: Option<&OwnSetup>) -> Vec<OsString> {
    let mut args: Vec<OsString> = SPEAKS_JSON.iter().map(Into::into).collect();
    args.extend(settings_read(setup));
    args
}

fn mcp_config(link: &ToolLink) -> Value {
    json!({ "mcpServers": { SERVER_NAME: {
        "type": "http",
        "url": link.url,
        "headers": { "Authorization": link.authorization },
    }}})
}

/// Keep `text` in a file of the program's own turn, which nobody else on the
/// machine may read: an argument would show in the process list, and is cut
/// off at the system's limit.
async fn private_file(
    directory: &std::path::Path,
    name: &str,
    text: &str,
) -> std::io::Result<OsString> {
    let path = directory.join(name);
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .await?;
    file.write_all(text.as_bytes()).await?;
    file.flush().await?;
    Ok(path.into())
}

/// Claude Code at a turn's work.
pub(super) struct ClaudeCode {
    /// Whether it may work on whatever it is set up with.
    pub(super) on_own_setup: bool,
}

#[async_trait]
impl Worker for ClaudeCode {
    async fn run(&self, task: &Task<'_>) -> Result<(), Failure> {
        let on_plan = account::ensure_allowed(Program::ClaudeCode, task, self.on_own_setup).await?;
        let link = ToolLink::for_task(task).await?;
        run(task, &link, self.on_own_setup, on_plan).await
    }
}

async fn run(
    task: &Task<'_>,
    link: &ToolLink,
    on_own_setup: bool,
    on_plan: bool,
) -> Result<(), Failure> {
    let unwritten = |error: std::io::Error| unwritten(&error);
    let setup = OwnSetup::if_allowed(task.launcher, on_own_setup).await?;
    let files = task.launcher.folder().map_err(unwritten)?;
    let config = mcp_config(link).to_string();
    let config = private_file(files.path(), "tools.json", &config)
        .await
        .map_err(unwritten)?;
    let instructions = private_file(files.path(), "instructions.md", task.instructions)
        .await
        .map_err(unwritten)?;

    let mut args = speaks_json(setup.as_ref());
    let mut arg = |name: &str, value: OsString| args.extend([name.into(), value]);
    arg("--model", task.model.into());
    if let Some(effort) = task.effort {
        arg("--effort", effort.as_str().into());
    }
    arg("--tools", "".into());
    arg("--mcp-config", config);
    // The turn asks the person about its own tools where they must be asked.
    arg("--allowed-tools", format!("mcp__{SERVER_NAME}").into());
    arg("--append-system-prompt-file", instructions);
    if let Some(conversation) = task.conversation {
        arg("--resume", conversation.into());
        // The instructions are the turn's, not the ones the conversation
        // began with.
        arg("--system-prompt-snapshot", "off".into());
    }
    args.extend(
        [
            "--include-partial-messages",
            "--disable-slash-commands",
            "--input-format",
            "stream-json",
            "--replay-user-messages",
        ]
        .map(Into::into),
    );

    let mut running = start(
        task.launcher,
        Launch {
            command: task.command.to_owned(),
            args,
            environment: environment(task.launcher),
            directory: Some(task.directory.to_owned()),
        },
    )?;
    let opening = Uuid::new_v4();
    running
        .send(&user_message(opening, &task.opening())?)
        .await
        .map_err(|_| Failure::closed(&running))?;
    listen(task, running, on_plan, opening).await
}

fn user_message(id: Uuid, parts: &[ContentPart]) -> Result<Value, Failure> {
    let content = match parts {
        [ContentPart::Text { text }] => json!(text),
        _ => Value::Array(inputs::blocks(parts, |mime, data| {
            json!({
                "type":"image", "source":{"type":"base64","media_type":mime,"data":data}
            })
        })?),
    };
    // Never expand a path or interpret the person's text as a command.
    Ok(
        json!({"type":"user","uuid":id,"message":{"role":"user","content":content},
        "client_composed":true,"parent_tool_use_id":null,"session_id":""}),
    )
}

async fn listen(
    task: &Task<'_>,
    mut running: Running,
    on_plan: bool,
    opening: Uuid,
) -> Result<(), Failure> {
    let mut said = Said {
        task,
        message: String::new(),
        block: 0,
        previous_results: 0,
        usage: Map::new(),
    };
    let mut offers = std::pin::pin!(task.offers());
    let mut waiting = HashMap::<Uuid, InputOffer>::new();
    let mut responses = HashSet::new();
    let mut verbatim = false;
    let mut ready = false;
    let mut between: Option<tokio::time::Instant> = None;
    loop {
        let message = tokio::select! {
            message = running.next() => message.map_err(|error| Failure::broken(&error))?,
            // A managed hook can silently drop a queued message. Bound
            // only the wait for a new turn to start, never a model call.
            () = tokio::time::sleep_until(between.unwrap_or_else(tokio::time::Instant::now)),
                if between.is_some() => return Ok(()),
            // The CLI reports at most 64 ids per request.
            Some(candidate) = offers.next(), if ready && between.is_none() && waiting.len() < 63 && !task.turn.is_closing() => {
                if task.turn.is_closing() { continue; }
                let id = candidate.offer.origin.message_id();
                running.send(&user_message(id, &candidate.parts)?).await.map_err(|_| Failure::closed(&running))?;
                task.hear(Heard::InputSent(id));
                waiting.insert(id, candidate.offer);
                continue;
            }
        };
        let Some(message) = message else {
            return if between.is_some() {
                Ok(())
            } else {
                Err(Failure::closed(&running))
            };
        };
        if !message["parent_tool_use_id"].is_null() {
            continue;
        }
        match message["type"].as_str().unwrap_or_default() {
            "system" if message["subtype"] == "init" => {
                // A new CLI turn began. A slow hook or model request
                // after this point must not time out the hand-off.
                between = None;
                verbatim = inputs::supports(
                    &message["claude_code_version"],
                    semver::Version::new(2, 1, 248),
                );
                let conversation = message["session_id"]
                    .as_str()
                    .ok_or_else(|| Failure::Failed("it named no conversation".to_owned()))?;
                task.hear(Heard::Conversation(conversation.to_owned()));
                // Without its tools the model could only talk about the
                // work.
                let linked = message["mcp_servers"].as_array().is_some_and(|servers| {
                    servers.iter().any(|server| {
                        server["name"] == SERVER_NAME && server["status"] == "connected"
                    })
                });
                if !linked {
                    return Err(Failure::Failed(
                        "it did not take the session's tools".to_owned(),
                    ));
                }
            }
            "system" if message["subtype"] == "status" && message["status"] == "requesting" => {
                // A replay can precede a blocked request. Only the ids
                // in the request followed by its response establish receipt.
                for id in message["user_message_uuids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|id| id.as_str()?.parse::<Uuid>().ok())
                {
                    if id == opening && verbatim {
                        ready = true;
                    }
                    if let Some(offer) = waiting.remove(&id) {
                        between = None;
                        task.hear(Heard::InputTaken(offer));
                    }
                }
            }
            "stream_event" => {
                let event = &message["event"];
                if event["type"] == "message_start"
                    && let Some(id) = event["message"]["id"].as_str().filter(|id| !id.is_empty())
                    && responses.insert(id.to_owned())
                {
                    task.hear(Heard::InputsAnswered {
                        request_id: id.to_owned(),
                        sequence: responses.len(),
                        whole: false,
                    });
                }
                said.piece(event);
            }
            "assistant" if message["error"].is_string() => {
                // Off the person's plan it is their gateway or key that was
                // refused, which signing in would not mend: the result that
                // follows says what was answered.
                if message["error"] == "authentication_failed" && on_plan {
                    return Err(Failure::SignedOut);
                }
            }
            "result" => {
                finished(&message)?;
                if waiting.is_empty() {
                    running.finish().await;
                    return Ok(());
                }
                // A write crossing the result starts another CLI turn.
                // Keep its answer here instead of sending the input again.
                between = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(5));
            }
            _ => {}
        }
    }
}

/// The message being streamed. Let go of before its end, it tells the turn
/// what its call had taken by then.
struct Said<'a> {
    task: &'a Task<'a>,
    message: String,
    block: u64,
    previous_results: usize,
    /// The call's tokens as counted so far, by Anthropic's names for them;
    /// empty once the turn has been told of them.
    usage: Map<String, Value>,
}

impl Drop for Said<'_> {
    fn drop(&mut self) {
        self.tell_usage(false);
    }
}

impl Said<'_> {
    fn piece(&mut self, event: &Value) {
        let task = self.task;
        match event["type"].as_str().unwrap_or_default() {
            "message_start" => {
                // The program makes a call that broke off again.
                self.tell_usage(false);
                self.message = text(&event["message"], "id");
                self.previous_results = task.results.handed_over();
                self.count(&event["message"]["usage"]);
                task.hear(Heard::Model {
                    model: text(&event["message"], "model"),
                    provider: None,
                });
            }
            "content_block_start" => {
                self.block = event["index"].as_u64().unwrap_or_default();
                if event["content_block"]["type"] == "tool_use" {
                    task.results.read_through(self.previous_results);
                    task.hear(Heard::Called);
                }
            }
            "content_block_delta" => {
                let delta = &event["delta"];
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        task.results.spoken_after(self.previous_results);
                        task.hear(Heard::Text {
                            message: format!("{}/{}", self.message, self.block),
                            text: text(delta, "text"),
                        });
                    }
                    "thinking_delta" => task.hear(Heard::Reasoning(text(delta, "thinking"))),
                    _ => {}
                }
            }
            // Sent once, as the message ends.
            "message_delta" => {
                self.count(&event["usage"]);
                self.tell_usage(true);
            }
            _ => {}
        }
    }

    /// Tell the turn what the call took, or had taken by the time it was cut
    /// short. One that finished was made even where the program counted none
    /// of it.
    fn tell_usage(&mut self, finished: bool) {
        let usage = std::mem::take(&mut self.usage);
        if finished || !usage.is_empty() {
            self.task.hear(Heard::ModelCall {
                usage: (!usage.is_empty()).then(|| call_usage(&usage.into())),
                finished,
            });
        }
    }

    /// Take in a count of the call's tokens. The prompt's come as the message
    /// starts and the reply's as it ends, and a later count of the same thing
    /// is of all of it so far.
    fn count(&mut self, usage: &Value) {
        let counted = usage.as_object().into_iter().flatten();
        self.usage.extend(
            counted
                .filter(|(_, count)| !count.is_null())
                .map(|(name, count)| (name.clone(), count.clone())),
        );
    }
}

fn text(from: &Value, key: &str) -> String {
    from[key].as_str().unwrap_or_default().to_owned()
}

/// Anthropic counts what its cache read and wrote apart from the rest of the
/// prompt.
fn call_usage(usage: &Value) -> CallUsage {
    let cache_read = count(usage, "cache_read_input_tokens");
    let cache_write = count(usage, "cache_creation_input_tokens");
    let fresh = count(usage, "input_tokens").unwrap_or_default();
    CallUsage {
        input: [cache_read, cache_write]
            .into_iter()
            .flatten()
            .fold(fresh, u32::saturating_add),
        output: count(usage, "output_tokens").unwrap_or_default(),
        cache_read,
        cache_write,
        cache_write_long: count(&usage["cache_creation"], "ephemeral_1h_input_tokens"),
    }
}

fn finished(result: &Value) -> Result<(), Failure> {
    if result["is_error"] != true && result["subtype"] == "success" {
        return Ok(());
    }
    let why = result["result"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            let errors = result["errors"].as_array()?;
            let errors: Vec<_> = errors.iter().filter_map(Value::as_str).collect();
            (!errors.is_empty()).then(|| errors.join("; "))
        })
        .unwrap_or_else(|| format!("it ended with '{}'", text(result, "subtype")));
    Err(Failure::Failed(why))
}

/// The models the program offers the person signed in to it. It is asked as
/// an editor asks before a conversation, which calls no model.
pub(super) async fn models(
    launcher: &dyn Launcher,
    command: &str,
    on_own_setup: bool,
) -> Result<Vec<DiscoveredModel>, Failure> {
    let setup = OwnSetup::if_allowed(launcher, on_own_setup).await?;
    let mut args = speaks_json(setup.as_ref());
    args.extend(["--input-format", "stream-json", "--no-session-persistence"].map(Into::into));
    let mut running = start(
        launcher,
        Launch {
            command: command.to_owned(),
            args,
            environment: environment(launcher),
            directory: None,
        },
    )?;
    let listed = async {
        running
            .send(&json!({
                "type": "control_request",
                "request_id": "models",
                "request": { "subtype": "initialize" },
            }))
            .await
            .map_err(|_| Failure::closed(&running))?;
        while let Some(message) = running
            .next()
            .await
            .map_err(|error| Failure::broken(&error))?
        {
            if message["type"] == "control_response" {
                return message["response"]["response"]["models"]
                    .as_array()
                    .and_then(|models| listed_models(models))
                    .ok_or_else(|| Failure::Failed("it gave no list of its models".to_owned()));
            }
        }
        Err(Failure::closed(&running))
    }
    .await;
    running.stop().await;
    listed
}

/// None where the program lists models and none of them can be read, which
/// is not a program that offers none.
fn listed_models(models: &[Value]) -> Option<Vec<DiscoveredModel>> {
    let listed: Vec<_> = models.iter().filter_map(listed_model).collect();
    (models.is_empty() || !listed.is_empty()).then_some(listed)
}

fn listed_model(model: &Value) -> Option<DiscoveredModel> {
    let id = model["value"].as_str()?.to_owned();
    let levels: Vec<_> = model["supportedEffortLevels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|level| serde_json::from_value(level.clone()).ok())
        .collect();
    Some(DiscoveredModel {
        listed: ListedCapabilities {
            name: model["displayName"].as_str().map(str::to_owned),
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
        id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use swage_core::Effort;

    #[test]
    fn what_could_sign_somebody_in_is_found_and_what_could_not_is_left() {
        let found = |setup: Value| secrets_in(&setup);
        let in_variable = |name: &str, value: &str| found(json!({ "env": { name: value } }));
        for (name, value, secret) in [
            ("ANTHROPIC_AUTH_TOKEN", "k3y!", "k3y!"),
            ("ANTHROPIC_AUTH_TOKEN", "lettersonly", "lettersonly"),
            // No part of the name says what these are.
            (
                "GATEWAY_LOGIN",
                "sk-live-9f8Kq27XwZ41mN0pLr",
                "sk-live-9f8Kq27XwZ41mN0pLr",
            ),
            (
                "OTEL_EXPORTER_OTLP_HEADERS",
                "team=builders,api-key=short7",
                "short7",
            ),
            (
                "CLAUDE_CODE_EXTRA_BODY",
                r#"{"metadata":{"apiKey":"short8"}}"#,
                "short8",
            ),
            ("HTTPS_PROXY", "http://me:p%40ss7@proxy.example", "p@ss7"),
            ("HTTPS_PROXY", "http://me:p%40ss7@proxy.example", "p%40ss7"),
            (
                "ANTHROPIC_BASE_URL",
                "https://0123abcd4567@gateway.example",
                "0123abcd4567",
            ),
            (
                "ANTHROPIC_BASE_URL",
                "https://gateway.example/9f8Kq27XwZ41mN0pLr/v1",
                "9f8Kq27XwZ41mN0pLr",
            ),
            (
                "ANTHROPIC_BASE_URL",
                "https://gateway.example/v1?key=short9",
                "short9",
            ),
            (
                "ANTHROPIC_CUSTOM_HEADERS",
                "X-Team: builders\nAuthorization: Basic dXM6cHc=",
                "dXM6cHc=",
            ),
            (
                "ANTHROPIC_CUSTOM_HEADERS",
                "Cookie: first=1f2e3d4c5b; second=6a7b8c9d0e",
                "1f2e3d4c5b",
            ),
            (
                "ANTHROPIC_CUSTOM_HEADERS",
                "X-Caller: 9f8Kq27XwZ41mN0pLr",
                "9f8Kq27XwZ41mN0pLr",
            ),
            // Made of short groups.
            (
                "GATEWAY_LOGIN",
                "3f2b8c1d-9a4e-4c7b-8d2f-1e6a9b0c5d7e",
                "3f2b8c1d-9a4e-4c7b-8d2f-1e6a9b0c5d7e",
            ),
            (
                "ANTHROPIC_CUSTOM_HEADERS",
                "X-Caller: QX7F-29KD-81MZ-W4TB",
                "QX7F-29KD-81MZ-W4TB",
            ),
            // An address is often given without its scheme, and a password
            // in one with what should have been written otherwise.
            ("HTTPS_PROXY", "me:p%40ss7@proxy.example:8080", "p%40ss7"),
            ("HTTPS_PROXY", "me:p%40ss7@proxy.example:8080", "p@ss7"),
            ("HTTPS_PROXY", "http://me:pa/ss7@proxy.example", "pa/ss7"),
            // Not a path, though it begins as one.
            (
                "ANTHROPIC_AUTH_TOKEN",
                "/9f8Kq27XwZ41mN0pLr+a/b=",
                "/9f8Kq27XwZ41mN0pLr+a/b=",
            ),
        ] {
            let found = in_variable(name, value);
            assert!(
                found.iter().any(|found| found == secret),
                "{secret} in {found:?}"
            );
        }
        assert_eq!(
            found(json!({ "apiKeyHelper": "print-key --with 9f8Kq27XwZ41mN0pLr" })),
            ["9f8Kq27XwZ41mN0pLr"]
        );
        assert_eq!(
            found(json!({ "env": { "GATEWAY_KEY": 12_345_678 } })),
            ["12345678"]
        );
        for (name, value) in [
            ("ANTHROPIC_AUTH_TOKEN", "none"),
            ("CLAUDE_CODE_SKIP_BEDROCK_AUTH", "1"),
            ("CLAUDE_CODE_API_KEY_HELPER_TTL_MS", "3600000000"),
            ("ANTHROPIC_BASE_URL", "https://gateway.example/v1"),
            ("ANTHROPIC_MODEL", "claude3sonnet20240229v1"),
            ("SONNET", "us.anthropic.claude-sonnet-4-5-20250929-v1:0"),
            ("AWS_REGION", "ap-southeast-2"),
            ("NODE_EXTRA_CA_CERTS", "/etc/ssl/0123456789abcdef0123.pem"),
            // Where a key is, which an error that names it is of use for.
            ("CLAUDE_CODE_CLIENT_KEY", "/home/me/keys/client.pem"),
            (
                "AWS_WEB_IDENTITY_TOKEN_FILE",
                "/var/run/secrets/eks.amazonaws.com/token",
            ),
            ("GATEWAY_KEY_PATH", "keys/gateway"),
            ("HTTPS_PROXY", "proxy.example:8080"),
            ("GATEWAY_CONTACT", "someone@gateway.example"),
            ("BUILD", "claude-sonnet-build-20250929"),
            (
                "ANTHROPIC_CUSTOM_HEADERS",
                "X-Team: builders\nCookie: theme=dark",
            ),
        ] {
            let found = in_variable(name, value);
            // A whole `Cookie` header is one that signs in.
            assert!(
                found.iter().all(|found| found == "theme=dark"),
                "{value}: {found:?}"
            );
        }
    }

    #[test]
    fn a_listed_model_gives_the_levels_the_program_names_for_it() {
        let model = listed_model(&json!({
            "value": "opus", "displayName": "Opus",
            "supportedEffortLevels": ["low", "high"],
        }))
        .unwrap();
        assert_eq!(model.id, "opus");
        assert_eq!(model.listed.name.as_deref(), Some("Opus"));
        assert_eq!(
            model.listed.effort,
            Some(EffortCapability::Levels {
                levels: vec![Effort::Low, Effort::High],
                can_disable: false,
            })
        );
        let plain = listed_model(&json!({ "value": "haiku" })).unwrap();
        assert_eq!(plain.listed.effort, Some(EffortCapability::None));
        let unnamed = json!({ "displayName": "No id" });
        assert!(listed_model(&unnamed).is_none());
        assert!(listed_models(&[unnamed]).is_none());
        assert_eq!(listed_models(&[]).unwrap().len(), 0);
    }
}
