//! Turns run in a program a test plays the part of: it reads what a program
//! would, answers in the program's own protocol, and calls the session's
//! tools over the link as the program does.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use futures::future::BoxFuture;
use swage_agent::AgentConfig;
use swage_agent::approval::{AnswerScope, ApprovalDecisionValue};
use swage_core::{Effort, ToolCall};
use swage_protocol::client::permission::PermissionPreset;
use swage_storage::store::{AuditStore, ToolCallStore};
use swage_storage::{NewTurn, ThreadStore};
use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};
use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};
use swage_tool::tool::Tool;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, Lines, duplex};

use super::process::{Installed, Launch, Running};
use super::*;
use crate::test_support::{MockStorage, NamedTool};

/// The program's side of one run.
struct Stage {
    launch: Launch,
    input: Lines<BufReader<DuplexStream>>,
    output: DuplexStream,
}

impl Stage {
    async fn say(&mut self, message: Value) {
        // A turn that has ended reads no more.
        let _ = self
            .output
            .write_all(format!("{message}\n").as_bytes())
            .await;
    }

    /// The next message the program is sent; none once its input is closed.
    async fn hear(&mut self) -> Option<Value> {
        let line = self.input.next_line().await.unwrap()?;
        Some(serde_json::from_str(&line).unwrap())
    }

    async fn claude_prompt(&mut self) -> String {
        let prompt = self.hear().await.expect("Claude Code gets a prompt");
        prompt["message"]["content"].as_str().unwrap().to_owned()
    }

    /// What the program was started with after `name`.
    fn argument(&self, name: &str) -> Option<&OsString> {
        let at = self.launch.args.iter().position(|arg| arg == name)?;
        self.launch.args.get(at + 1)
    }

    fn argument_file(&self, name: &str) -> String {
        std::fs::read_to_string(self.argument(name).unwrap()).unwrap()
    }
}

type Part = Box<dyn FnOnce(Stage) -> BoxFuture<'static, ()> + Send>;

fn part<F: Future<Output = ()> + Send + 'static>(
    play: impl FnOnce(Stage) -> F + Send + 'static,
) -> Part {
    Box::new(|stage| Box::pin(play(stage)))
}

/// Plays each part in turn, one to a run of the program, and answers for its
/// sign-in in between.
struct Playing {
    /// What the program says of its sign-in, or none where it is not
    /// installed.
    sign_in: Option<&'static str>,
    parts: Mutex<VecDeque<Part>>,
    played: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    home: PathBuf,
    /// Where the person has moved Claude Code's own folder to.
    moved_to: Option<PathBuf>,
    installed: Installed,
}

impl Launcher for Playing {
    fn launch(&self, launch: Launch) -> std::io::Result<Running> {
        let Some(sign_in) = self.sign_in else {
            return Err(std::io::ErrorKind::NotFound.into());
        };
        let asks_of_sign_in = launch
            .args
            .last()
            .is_some_and(|last| last == "status" || last == "--status");
        let part = if asks_of_sign_in {
            part(move |mut stage: Stage| async move {
                let _ = stage.output.write_all(sign_in.as_bytes()).await;
            })
        } else {
            self.parts
                .lock()
                .unwrap()
                .pop_front()
                .expect("the program is run as often as expected")
        };
        let (input, heard) = duplex(64 * 1024);
        let (said, output) = duplex(64 * 1024);
        let stage = Stage {
            launch,
            input: BufReader::new(heard).lines(),
            output: said,
        };
        self.played.lock().unwrap().push(tokio::spawn(part(stage)));
        Ok(Running::over(input, output))
    }

    fn variable(&self, name: &str) -> Option<OsString> {
        match name {
            "HOME" => Some(self.home.clone().into()),
            "CLAUDE_CONFIG_DIR" => self.moved_to.clone().map(OsString::from),
            _ => None,
        }
    }

    fn folder(&self) -> std::io::Result<tempfile::TempDir> {
        self.installed.folder()
    }

    fn conceal(&self, value: &str) {
        self.installed.conceal(value);
    }
}

/// Grants the workspace, all but its `.git`, to write in until a file named
/// `withdrawn` is beside it.
struct Workspace {
    folder: PathBuf,
    /// What the turn takes is added.
    access: crate::turn::TurnAccess,
}

#[async_trait::async_trait]
impl crate::turn::GrantedReach for Workspace {
    async fn reach(&self) -> Result<swage_sandbox::SandboxConfig, swage_core::SandboxError> {
        Ok(swage_sandbox::SandboxConfig {
            write_paths: Some(self.folder.clone())
                .filter(|folder| !folder.with_file_name("withdrawn").exists())
                .into_iter()
                .chain(
                    self.access
                        .taken_folders()
                        .into_iter()
                        .map(|(folder, _)| folder),
                )
                .collect(),
            read_only_paths: Some(self.folder.join(".git"))
                .filter(|git| git.exists())
                .into_iter()
                .collect(),
            ..swage_sandbox::SandboxConfig::builder()
                .working_directory(&self.folder)
                .build()
                .unwrap()
        })
    }

    fn access(&self) -> &crate::turn::TurnAccess {
        &self.access
    }
}

/// Steps that change the instructions before the model call and the reply
/// after it, or fail there where the turn requires them.
#[derive(Default)]
struct Steps {
    fails: bool,
    /// Text to take out of every message there is.
    takes_out: Option<&'static str>,
    /// Whether the last message there is is left out.
    drops_the_last: bool,
    /// Whether all but the last message there is gives way to a summary.
    sums_up: bool,
    /// What the step has the person say as well, last.
    adds: Option<&'static str>,
    failures: Arc<crate::turn_graph::steps::StepFailurePolicy>,
}

#[async_trait::async_trait]
impl ModelCallSteps for Steps {
    async fn before(&self, _: usize, mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        if let Some(text) = self.takes_out {
            messages = messages
                .into_iter()
                .map(|message| {
                    ChatMessage::new(message.role(), message.text_content().replace(text, ""))
                })
                .collect();
        }
        if self.drops_the_last {
            messages.pop();
        }
        if self.sums_up {
            messages.drain(..messages.len() - 1);
            messages.insert(0, user("Summary: the invoice was sent."));
        }
        messages.extend(self.adds.map(user));
        messages.insert(0, system("Added by a step."));
        messages
    }

    fn serves_after(&self) -> bool {
        true
    }

    async fn after(&self, _: usize, mut reply: ModelReply, _: ReplyCalls) -> ModelReply {
        if self.fails {
            self.failures.stop("the check failed".to_owned());
        } else {
            reply.text = "Rewritten.".to_owned();
        }
        reply
    }
}

/// One session's thread, over the turns a test runs in it.
struct Session<S = MockStorage> {
    inputs: Option<Arc<dyn swage_agent::request_input::RequestInputs>>,
    folder: tempfile::TempDir,
    storage: Arc<S>,
    state: AppState,
    session_id: Uuid,
    thread_id: Uuid,
    program: Program,
    sign_in: Option<&'static str>,
    /// What the provider starts its program with, where that is not what the
    /// program is installed as.
    command: Option<&'static str>,
    provider_id: &'static str,
    /// Whether the person lets the program work on whatever it is set up
    /// with.
    on_own_setup: bool,
    /// Where the person has moved Claude Code's own folder to.
    moved_to: Option<PathBuf>,
    steps: Option<Arc<Steps>>,
    /// Whether the session's files are on this machine.
    here: bool,
    schema: Option<(Value, u32)>,
    answers: Vec<ApprovalDecisionValue>,
    discover: bool,
    /// Stop the turn once a question is open that nobody answers.
    stops_at_an_open_question: bool,
    /// Withdraw the session's leave to write while a question is open.
    withdraws_at_an_open_question: bool,
    /// What the turns' work came with.
    limits: crate::turn::Limits,
    /// Stop the turn once this piece of its reply is shown.
    stops_once_shown: Option<&'static str>,
    /// Whether the turns' model reads images.
    reads_images: bool,
}

struct Ran {
    result: Result<OutboundMessage, AgentError>,
    events: Vec<AgentEvent>,
    turn_id: Uuid,
}

/// Tell what the turn cost where `event` says that it completed, as the turn's
/// projection does with the attempts it was `told` of.
pub(super) async fn announce_cost(state: &AppState, told: &[AgentEvent], event: &AgentEvent) {
    let AgentEvent::TurnCompleted {
        turn_id,
        input_tokens,
        output_tokens,
        cached_input,
        ..
    } = event
    else {
        return;
    };
    let total = crate::turn::projection::compute_turn_cost(
        *turn_id,
        &json!({ "provider_attempts": attempts(told) }),
        &state.active_config().runtime.pricing,
        None,
        *input_tokens,
        *output_tokens,
        *cached_input,
    )
    .await;
    if let Some(total) = total {
        let total = swage_storage::TurnCost::whole(total);
        state.storage.update_cost(*turn_id, total).await.unwrap();
    }
}

/// The last each request handed to a program is known to have come to.
pub(super) fn attempts(told: &[AgentEvent]) -> Vec<ProviderAttemptRecord> {
    let mut attempts: Vec<ProviderAttemptRecord> = Vec::new();
    for event in told {
        if let AgentEvent::ProviderAttempt { record, .. } = event {
            attempts.retain(|known| known.id != record.id);
            attempts.push(record.clone());
        }
    }
    attempts
}

impl Ran {
    fn reply(&self) -> &str {
        &self.result.as_ref().expect("the turn completes").response
    }

    fn shown(&self) -> String {
        self.events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::Token { content } => Some(content.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The last the request handed to the program is known to have come to.
    fn attempt(&self) -> &ProviderAttemptRecord {
        self.events
            .iter()
            .rev()
            .find_map(|event| match event {
                AgentEvent::ProviderAttempt { record, .. } => Some(record),
                _ => None,
            })
            .expect("the turn handed its program a request")
    }

    /// What the completed turn says the program's cache served of what its
    /// calls read, wrote, and of that wrote for the longer lifetime.
    fn cached_input(&self) -> (u32, u32, u32) {
        self.events
            .iter()
            .find_map(|event| match event {
                AgentEvent::TurnCompleted { cached_input, .. } => Some((
                    cached_input.read,
                    cached_input.written,
                    cached_input.written_for_longer,
                )),
                _ => None,
            })
            .expect("the turn completes")
    }

    fn questions(&self) -> Vec<&str> {
        self.events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ApprovalRequired { tool_name, .. } => tool_name.as_deref(),
                _ => None,
            })
            .collect()
    }
}

impl Session {
    async fn new(program: Program) -> Self {
        Self::on(program, Arc::new(MockStorage::new())).await
    }
}

impl<S: Storage + swage_storage::TopicStore + 'static> Session<S> {
    async fn on(program: Program, storage: Arc<S>) -> Self {
        let (state, session_id) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            Arc::clone(&storage),
            None,
        )
        .await;
        let thread_id = storage.list_by_session(session_id).await.unwrap()[0].id;
        let folder = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(folder.path().join("work/.git")).unwrap();
        Self {
            folder,
            storage,
            state,
            session_id,
            thread_id,
            program,
            inputs: None,
            sign_in: Some(match program {
                Program::Antigravity => "Signed in as someone@example.com (Google OAuth).\n",
                Program::ClaudeCode => {
                    r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}"#
                }
                Program::Codex => unreachable!("Codex serves its turns from one process"),
            }),
            command: None,
            provider_id: "subscription",
            on_own_setup: false,
            moved_to: None,
            steps: None,
            here: true,
            schema: None,
            answers: Vec::new(),
            discover: false,
            stops_at_an_open_question: false,
            withdraws_at_an_open_question: false,
            limits: crate::turn::Limits::NONE,
            stops_once_shown: None,
            reads_images: true,
        }
    }

    fn workspace(&self) -> PathBuf {
        self.folder.path().canonicalize().unwrap().join("work")
    }

    fn dispatcher(discover: bool) -> ToolDispatcher {
        let tools: [Arc<dyn Tool>; 4] = [
            Arc::new(NamedTool::echoing("note")),
            Arc::new(NamedTool::new("shell")),
            Arc::new(NamedTool::new("file_read")),
            Arc::new(NamedTool::new("file_write")),
        ];
        let base = Arc::new(ToolDispatcher::allow_all(tools));
        let mut registry = base.registry().withholding(&[]);
        if discover {
            crate::turn::discovery::register(&mut registry, base).unwrap();
        }
        ToolDispatcher::new(
            Arc::new(registry),
            PermissionConfig {
                allow: vec!["*".into()],
                deny: if discover {
                    vec!["file_read".into()]
                } else {
                    Vec::new()
                },
                bundles: Default::default(),
                require_approval: ["shell", "file_write"]
                    .map(|name| RequireApprovalEntry {
                        tool_name: name.into(),
                        timeout_secs: None,
                        timeout_policy: None,
                    })
                    .into(),
                ..Default::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(swage_safety::LeakDetector::default()),
            false,
        )
        .with_call_policy(TurnCallPolicy {
            session: SessionPolicy {
                preset: PermissionPreset::Workspace,
                ask_before_changes: false,
                sandbox_enabled: true,
                skip_questions: false,
                allow_unanswered_unattended: false,
            },
            attendance: TurnAttendance::Attended,
            sandboxed: true,
        })
    }

    async fn run(
        &self,
        context: Vec<ChatMessage>,
        message: &str,
        parts: impl IntoIterator<Item = Part>,
    ) -> Ran {
        self.run_with_dispatcher(context, message, parts, Self::dispatcher(self.discover))
            .await
    }

    async fn run_with_dispatcher(
        &self,
        context: Vec<ChatMessage>,
        message: &str,
        parts: impl IntoIterator<Item = Part>,
        dispatcher: ToolDispatcher,
    ) -> Ran {
        let turn = {
            self.storage
                .create_turn(NewTurn {
                    thread_id: self.thread_id,
                    agent_id: "gateway".to_owned(),
                    state: TurnState::Pending,
                    user_input: Some(message.to_owned()),
                    parent_turn_id: None,
                })
                .await
                .unwrap()
        };
        let playing = Arc::new(Playing {
            sign_in: self.sign_in,
            parts: Mutex::new(parts.into_iter().collect()),
            played: Mutex::default(),
            home: self.folder.path().join("home"),
            moved_to: self.moved_to.clone(),
            installed: Installed::new(
                self.folder.path().join("data"),
                self.state.storage.registered_secret_values(),
            ),
        });
        let workspace = self.workspace();
        let mut config =
            AgentConfig::new("gateway").with_workspace(&workspace, vec![workspace.clone()]);
        config.reads_images = self.reads_images;
        if let Some((schema, retries)) = &self.schema {
            config = config.with_output_schema(schema.clone(), *retries);
        }
        if self.limits != crate::turn::Limits::NONE {
            // The folder is one Swage made for the conversation.
            config.working_directory_source = Some(crate::turn::ToolRootSource::ManagedScratch);
        }
        let reach = Workspace {
            folder: workspace,
            access: crate::turn::TurnAccess::of_test_turn(&self.state, &config)
                .under(self.limits.clone()),
        };
        let mut agent = swage_agent::AgentBuilder::new()
            .config(config)
            .provider(Arc::new(swage_provider::UnsupportedLlmProvider::new(
                "the program runs the model",
            )))
            .storage(self.state.storage.clone())
            .tool_dispatcher(dispatcher)
            .leak_detector(Arc::new(swage_safety::LeakDetector::default()))
            .approval_registrar(crate::turn::build_approval_registrar(
                self.state.approval_channels.clone(),
            ))
            .interruption(Arc::clone(&self.state.turn_interruption));
        if let Some(inputs) = self.inputs.clone() {
            agent = agent.request_inputs(inputs);
        }
        let agent = agent.build().unwrap();
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let cancellation = CancellationToken::new();
        let request = ProgramTurn {
            turn: HostedTurn::new(
                agent,
                swage_agent::context::TurnExecutionContext {
                    session_id: self.session_id,
                    thread_id: self.thread_id,
                    turn_id: turn.id,
                    topic_id: None,
                },
                context,
                event_tx,
                cancellation.clone(),
            ),
            reach: self
                .here
                .then(|| Arc::new(reach) as Arc<dyn crate::turn::GrantedReach>),
            program: self.program,
            command: self
                .command
                .unwrap_or(self.program.default_command())
                .to_owned(),
            launcher: playing.clone(),
            on_own_setup: self.on_own_setup,
            model: "a-model".to_owned(),
            provider_id: self.provider_id.to_owned(),
            effort: Some(swage_core::resolve_effort(
                Effort::High,
                &swage_core::EffortCapability::Levels {
                    levels: vec![Effort::High],
                    can_disable: false,
                },
            )),
            user_message: message.to_owned(),
            model_call_steps: self
                .steps
                .clone()
                .map(|steps| steps as Arc<dyn ModelCallSteps>),
            step_failures: self.steps.as_ref().map(|steps| Arc::clone(&steps.failures)),
            failure_wording: crate::turn::TurnFailureWording::new("a-model", None),
        };
        // As the turn's coordinator does before it hands the turn over.
        let costs = crate::completion_record::turn_cost::TurnCosts::watch(&self.state, turn.id);
        crate::model_calls::record_installed_program_turn(
            &self.state,
            self.session_id,
            turn.id,
            self.program.name(),
            self.provider_id,
        )
        .await;
        let state = self.state.clone();
        let mut answers = self.answers.clone().into_iter();
        let stops = self.stops_at_an_open_question;
        let stops_once_shown = self.stops_once_shown;
        let withdrawn = self
            .withdraws_at_an_open_question
            .then(|| self.folder.path().join("withdrawn"));
        let person = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(event) = events.recv().await {
                announce_cost(&state, &seen, &event).await;
                if matches!(&event, AgentEvent::Token { content } if stops_once_shown == Some(content.as_str()))
                {
                    cancellation.cancel();
                }
                if let AgentEvent::ApprovalRequired { approval_id, .. } = &event {
                    if let Some(withdrawn) = &withdrawn {
                        std::fs::write(withdrawn, "").unwrap();
                    }
                    if let Some(decision) = answers.next() {
                        let approval = state
                            .storage
                            .get_approval(*approval_id)
                            .await
                            .unwrap()
                            .unwrap();
                        crate::approval_scope::decide_approval(
                            &state,
                            &approval,
                            swage_agent::ApprovalDecision {
                                alternative: None,
                                decision,
                                scope: AnswerScope::Once,
                                reason: None,
                            },
                        )
                        .await
                        .unwrap_or_else(|_| panic!("the answer is taken"));
                    } else if stops {
                        cancellation.cancel();
                    }
                }
                seen.push(event);
            }
            seen
        });
        let result = tokio::time::timeout(
            Duration::from_secs(10),
            Box::pin(run_turn(self.state.clone(), request)),
        )
        .await
        .expect("the turn ends");
        assert!(
            playing.parts.lock().unwrap().is_empty(),
            "the program was run fewer times than expected: {result:?}"
        );
        let events = person.await.unwrap();
        drop(costs);
        let played = std::mem::take(&mut *playing.played.lock().unwrap());
        for part in played {
            tokio::time::timeout(Duration::from_secs(5), part)
                .await
                .expect("the program's part ends")
                .expect("the program was asked what it expected");
        }
        Ran {
            result,
            events,
            turn_id: turn.id,
        }
    }
}

impl Session {
    async fn turn(&self, id: Uuid) -> swage_storage::model::Turn {
        self.storage.db.lock().await.turns[&id].clone()
    }

    async fn actions(&self) -> Vec<Value> {
        self.storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "installed_program_action")
            .map(|event| event.metadata)
            .collect()
    }
}

/// Speak to the session's tools as a program does.
async fn over_the_link(url: &str, authorization: &str, method: &str, params: Value) -> Value {
    reqwest::Client::new()
        .post(url)
        .header("Authorization", authorization)
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()["result"]
        .clone()
}

fn system(text: &str) -> ChatMessage {
    ChatMessage::new(Role::System, text)
}

fn user(text: &str) -> ChatMessage {
    ChatMessage::new(Role::User, text)
}

fn assistant(text: &str) -> ChatMessage {
    ChatMessage::new(Role::Assistant, text)
}

// --- Claude Code ---

fn claude_opens(conversation: &str) -> Value {
    json!({
        "type": "system",
        "subtype": "init",
        "session_id": conversation,
        "mcp_servers": [{ "name": "session", "status": "connected" }],
    })
}

async fn claude_says(stage: &mut Stage, message: &str, text: &str) {
    claude_begins(stage, message, text).await;
    stage
        .say(
            json!({ "type": "stream_event", "event": { "type": "message_delta", "usage": {
                "input_tokens": 10, "cache_read_input_tokens": null, "output_tokens": 5,
            }}}),
        )
        .await;
}

/// A message as far as its text, without the end that tells its last counts.
async fn claude_begins(stage: &mut Stage, message: &str, text: &str) {
    stage.say(claude_starts(message)).await;
    for event in [
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": text } }),
    ] {
        stage
            .say(json!({ "type": "stream_event", "event": event }))
            .await;
    }
}

/// The start of a message, which tells what its prompt took.
fn claude_starts(message: &str) -> Value {
    json!({ "type": "stream_event", "event": { "type": "message_start", "message": {
        "id": message, "model": "claude-a",
        "usage": {
            "input_tokens": 10, "cache_read_input_tokens": 200,
            "cache_creation_input_tokens": 30, "output_tokens": 1,
            "cache_creation": {
                "ephemeral_5m_input_tokens": 10, "ephemeral_1h_input_tokens": 20,
            },
        },
    }}})
}

fn claude_done() -> Value {
    json!({ "type": "result", "subtype": "success", "is_error": false, "result": "" })
}

/// A run that answers `reply` in conversation `conversation`, once it has
/// checked what it was started with and asked.
fn claude_replies(
    conversation: &'static str,
    reply: &'static str,
    check: impl FnOnce(&Stage, &str) + Send + 'static,
) -> Part {
    part(move |mut stage| async move {
        let prompt = stage.claude_prompt().await;
        check(&stage, &prompt);
        stage.say(claude_opens(conversation)).await;
        claude_says(&mut stage, "m1", reply).await;
        stage.say(claude_done()).await;
    })
}

#[tokio::test]
async fn an_installed_program_can_fetch_two_pages_together_over_the_link() {
    struct Fetch(tokio::sync::Barrier);

    #[async_trait::async_trait]
    impl Tool for Fetch {
        fn name(&self) -> &str {
            "fetch"
        }
        fn description(&self) -> &str {
            "Fetch a page."
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        fn effect(&self, _: &Value) -> swage_tool::session_policy::CallEffect {
            swage_tool::session_policy::CallEffect::Observe
        }
        async fn execute(
            &self,
            args: Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            self.0.wait().await;
            Ok(args)
        }
    }

    let session = Session::new(Program::ClaudeCode).await;
    let run = session.run_with_dispatcher(
        vec![user("Fetch both pages.")],
        "Fetch both pages.",
        [part(|mut stage: Stage| async move {
            stage.claude_prompt().await;
            stage.say(claude_opens("pages")).await;
            let config: Value = serde_json::from_str(&stage.argument_file("--mcp-config")).unwrap();
            let server = &config["mcpServers"]["session"];
            let fetch = |page: &str| over_the_link(
                server["url"].as_str().unwrap(),
                server["headers"]["Authorization"].as_str().unwrap(),
                "tools/call",
                json!({"name":"fetch","arguments":{"page":page},"_meta":{"claudecode/toolUseId":"same"}}),
            );
            let (first, second) = tokio::join!(fetch("first"), fetch("second"));
            for (result, page) in [(first, "first"), (second, "second")] {
                assert_eq!(result["isError"], false);
                assert!(result["content"][0]["text"].as_str().unwrap().contains(page));
            }
            claude_says(&mut stage, "m1", "Both fetched.").await;
            stage.say(claude_done()).await;
        })],
        ToolDispatcher::allow_all([Arc::new(Fetch(tokio::sync::Barrier::new(2))) as Arc<dyn Tool>]),
    );
    let ran = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .expect("both fetches must start before either finishes");
    assert_eq!(ran.reply(), "Both fetched.");
    let calls = session
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].call_id, calls[1].call_id);
    for call in calls {
        assert!(ran.events.iter().any(|event| matches!(event,
            AgentEvent::ToolEnd { call_id, result, .. } if *call_id == call.call_id
                && result == &serde_json::from_str::<Value>(&call.arguments).unwrap()
        )));
    }
}

/// The program's model sees what a tool returned to be looked at, the last
/// of them where there are more than it is sent, and is told which it was not
/// given. One that reads no images is told that it saw none.
#[tokio::test]
async fn an_installed_program_is_handed_the_pictures_of_a_result() {
    struct Look(Vec<PathBuf>);

    impl Look {
        /// As the gateway leaves a result's images once it has saved them.
        fn returns(&self) -> Value {
            json!({
                "output": "the page",
                "images": self.0.iter().map(|path| json!({
                    "path": path, "media_type": "image/png",
                })).collect::<Vec<_>>(),
            })
        }
    }

    #[async_trait::async_trait]
    impl Tool for Look {
        fn name(&self) -> &str {
            "look"
        }
        fn description(&self) -> &str {
            "Look at the page."
        }
        fn parameters(&self) -> Value {
            json!({"type":"object"})
        }
        async fn execute(
            &self,
            _: Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            Ok(self.returns())
        }
    }

    // How many pictures one result has, beyond those that are sent.
    let most = swage_core::AUTHORED_RECENT_RESULT_IMAGES as usize;
    for (reads_images, beyond) in [(true, 1), (true, 0), (false, 0)] {
        let mut session = Session::new(Program::ClaudeCode).await;
        session.reads_images = reads_images;
        let saved = session
            .workspace()
            .join(swage_tool::context::TOOL_OUTPUT_ROOT)
            .join("call");
        std::fs::create_dir_all(&saved).unwrap();
        let saved: Vec<_> = (0..most + beyond)
            .map(|n| saved.join(format!("image-{n}.png")))
            .collect();
        for (width, path) in (1..).zip(&saved) {
            image::RgbImage::new(width, 2).save(path).unwrap();
        }
        let look = Look(saved.clone());
        let returned = look.returns();
        let ran = session
            .run_with_dispatcher(
                vec![user("Look.")],
                "Look.",
                [part(move |mut stage: Stage| async move {
                    stage.claude_prompt().await;
                    stage.say(claude_opens("looking")).await;
                    let config: Value =
                        serde_json::from_str(&stage.argument_file("--mcp-config")).unwrap();
                    let server = &config["mcpServers"]["session"];
                    let result = over_the_link(
                        server["url"].as_str().unwrap(),
                        server["headers"]["Authorization"].as_str().unwrap(),
                        "tools/call",
                        json!({"name": "look", "arguments": {}}),
                    )
                    .await;
                    let content = result["content"].as_array().unwrap();
                    let told = content[0]["text"].as_str().unwrap();
                    assert!(told.contains("the page"), "{told}");
                    assert_eq!(
                        told.contains(swage_tool::result_images::IMAGES_NOT_SHOWN_FIELD),
                        !reads_images
                    );
                    if reads_images {
                        use base64::Engine as _;
                        assert_eq!(content.len(), 1 + most);
                        for (item, picture) in content[1..].iter().zip(&saved[beyond..]) {
                            assert_eq!(item["type"], "image");
                            assert_eq!(item["mimeType"], "image/png");
                            assert_eq!(
                                base64::engine::general_purpose::STANDARD
                                    .decode(item["data"].as_str().unwrap())
                                    .unwrap(),
                                std::fs::read(picture).unwrap()
                            );
                        }
                        // The text is what the tool returned, with more
                        // after it where a picture was left out.
                        let mut parts =
                            serde_json::Deserializer::from_str(told).into_iter::<Value>();
                        assert_eq!(parts.next().unwrap().unwrap(), returned);
                        let added = told[parts.byte_offset()..].trim();
                        assert_eq!(added.is_empty(), beyond == 0, "{told}");
                    } else {
                        assert_eq!(content.len(), 1);
                    }
                    claude_says(&mut stage, "m1", "Seen.").await;
                    stage.say(claude_done()).await;
                })],
                ToolDispatcher::allow_all([Arc::new(look) as Arc<dyn Tool>]),
            )
            .await;
        assert_eq!(ran.reply(), "Seen.");
    }
}

#[tokio::test]
async fn claude_code_works_with_the_session_s_tools_and_nothing_of_its_own() {
    let session = Session::new(Program::ClaudeCode).await;
    let workspace = session.workspace();
    let ran = session
        .run(
            vec![system("Be brief."), user("Take a note.")],
            "Take a note.",
            [part(move |mut stage: Stage| async move {
                assert_eq!(stage.launch.command, "claude");
                assert_eq!(stage.launch.directory.as_deref(), Some(workspace.as_path()));
                assert_eq!(stage.argument("--model").unwrap(), "a-model");
                assert_eq!(stage.argument("--effort").unwrap(), "high");
                assert_eq!(stage.argument("--tools").unwrap(), "");
                assert_eq!(stage.argument("--resume"), None);
                assert_eq!(
                    stage.argument_file("--append-system-prompt-file"),
                    "Be brief."
                );
                assert_eq!(stage.claude_prompt().await, "Take a note.");
                stage.say(claude_opens("conversation-1")).await;
                claude_says(&mut stage, "m1", "One moment.").await;

                let config: Value =
                    serde_json::from_str(&stage.argument_file("--mcp-config")).unwrap();
                let server = &config["mcpServers"]["session"];
                let url = server["url"].as_str().unwrap();
                let key = server["headers"]["Authorization"].as_str().unwrap();
                let refused = reqwest::Client::new()
                    .post(url)
                    .header("Authorization", "Bearer guessed")
                    .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(refused.status(), 401);
                let listed = over_the_link(url, key, "tools/list", json!({})).await;
                assert!(
                    listed["tools"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|tool| tool["name"] == "note" && tool["inputSchema"].is_object())
                );
                let called = over_the_link(
                    url,
                    key,
                    "tools/call",
                    json!({
                        "name": "note",
                        "arguments": { "text": "milk" },
                        "_meta": { "claudecode/toolUseId": "toolu_1" },
                    }),
                )
                .await;
                assert_eq!(called["isError"], false);
                assert!(
                    called["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("milk")
                );
                claude_says(&mut stage, "m2", "Noted.").await;
                stage.say(claude_done()).await;
            })],
        )
        .await;

    assert_eq!(ran.reply(), "One moment.\n\nNoted.");
    assert_eq!(ran.shown(), "One moment.\n\nNoted.");
    let sent = ran.result.as_ref().unwrap();
    assert_eq!((sent.input_tokens, sent.output_tokens), (480, 10));
    // The turn's cost is given what the cache served and wrote of both
    // calls, and how much of what it wrote is kept for the longer lifetime.
    assert_eq!(ran.cached_input(), (400, 60, 40));
    let written: Vec<_> = session
        .storage
        .db
        .lock()
        .await
        .prompt_cache_observations
        .iter()
        .map(|call| (call.cache_write_tokens, call.cache_write_long_tokens))
        .collect();
    assert_eq!(written, [(Some(30), Some(20)), (Some(30), Some(20))]);
    assert_eq!(sent.tool_calls_count, 1);
    assert!(ran.events.iter().any(|event| matches!(
        event,
        AgentEvent::RuntimeModelServed { model, .. }
            if model.model_id == "claude-a" && model.provider == "anthropic"
    )));
    let calls = session
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "note");
}

/// The next turn goes on with the conversation the program kept, and is
/// handed only what is new. One another model answered in between is not
/// the thread as it stands, so the program is handed the whole again, and
/// told on every turn after it what its new conversation does not hold.
#[tokio::test]
async fn a_thread_goes_on_in_the_program_s_own_conversation_while_it_is_whole() {
    let mut session = Session::new(Program::ClaudeCode).await;
    let first = vec![system("Be brief."), user("One?")];
    session
        .run(
            first.clone(),
            "One?",
            [claude_replies("kept", "One.", |_, _| {})],
        )
        .await;

    let mut second = first;
    second.extend([assistant("One."), user("Two?")]);
    session
        .run(
            second.clone(),
            "Two?",
            [claude_replies("kept", "Two.", |stage, prompt| {
                assert_eq!(stage.argument("--resume").unwrap(), "kept");
                assert_eq!(prompt, "Two?");
                assert_eq!(
                    stage.argument_file("--append-system-prompt-file"),
                    "Be brief."
                );
            })],
        )
        .await;

    {
        use swage_storage::TurnStore;
        session
            .storage
            .create_turn(NewTurn {
                thread_id: session.thread_id,
                agent_id: "gateway".to_owned(),
                state: TurnState::Completed,
                user_input: Some("Three?".to_owned()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
    }
    let mut fourth = second;
    fourth.extend([
        assistant("Two."),
        user("Three?"),
        assistant("Three."),
        user("Four?"),
    ]);
    session
        .run(
            fourth.clone(),
            "Four?",
            [claude_replies("new", "Four.", |stage, prompt| {
                assert_eq!(stage.argument("--resume"), None);
                assert_eq!(prompt, "Four?");
                let instructions = stage.argument_file("--append-system-prompt-file");
                assert!(instructions.starts_with("Be brief."));
                assert!(instructions.contains("[assistant] Three."));
                assert!(!instructions.contains("Four?"));
            })],
        )
        .await;

    let mut fifth = fourth;
    fifth.extend([assistant("Four."), user("Five?")]);
    session
        .run(
            fifth.clone(),
            "Five?",
            [claude_replies("new", "Five.", |stage, prompt| {
                assert_eq!(stage.argument("--resume").unwrap(), "new");
                assert_eq!(prompt, "Five?");
                let instructions = stage.argument_file("--append-system-prompt-file");
                assert!(instructions.contains("[assistant] Three."));
                assert!(!instructions.contains("Four."));
            })],
        )
        .await;

    // Another provider's sign-in may be another person's.
    session.provider_id = "another";
    fifth.extend([assistant("Five."), user("Six?")]);
    session
        .run(
            fifth,
            "Six?",
            [claude_replies("other", "Six.", |stage, _| {
                assert_eq!(stage.argument("--resume"), None);
                let instructions = stage.argument_file("--append-system-prompt-file");
                assert!(instructions.contains("[assistant] Five."));
            })],
        )
        .await;
}

/// Have the thread as release 0.3.0 left it: one completed turn, and the
/// conversation the program held it in, noted in the words of that release.
async fn held_by_0_3_0(session: &Session, setup: &Value) {
    use swage_storage::TurnStore;
    let turn = session
        .storage
        .create_turn(NewTurn {
            thread_id: session.thread_id,
            agent_id: "gateway".to_owned(),
            state: TurnState::Completed,
            user_input: Some("One?".to_owned()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    session
        .storage
        .set_program_conversation(
            session.thread_id,
            Some(&ProgramConversation {
                id: "conversation-1".to_owned(),
                setup: setup.to_string(),
                last_turn_id: turn.id,
                said_before: String::new(),
            }),
        )
        .await
        .unwrap();
}

/// A conversation is worth keeping through an upgrade: begun again it is sent
/// whole, and what else the program held is gone.
#[tokio::test]
async fn a_conversation_kept_by_an_earlier_release_goes_on() {
    let second = vec![
        system("Be brief."),
        user("One?"),
        assistant("One."),
        user("Two?"),
    ];

    let session = Session::new(Program::ClaudeCode).await;
    let workspace = session.workspace();
    held_by_0_3_0(
        &session,
        &json!({
            "command": "claude",
            "directory": workspace,
            "program": "Claude Code",
            "provider": "subscription",
            "roots": [workspace],
        }),
    )
    .await;
    session
        .run(
            second.clone(),
            "Two?",
            [claude_replies("conversation-1", "Two.", |stage, prompt| {
                assert_eq!(stage.argument("--resume").unwrap(), "conversation-1");
                assert_eq!(prompt, "Two?");
            })],
        )
        .await;

    let session = Session::new(Program::Antigravity).await;
    let workspace = session.workspace();
    held_by_0_3_0(
        &session,
        &json!({
            "command": "agy",
            "directory": workspace,
            "program": "Antigravity",
            "provider": "subscription",
            "roots": [workspace],
        }),
    )
    .await;
    session
        .run(
            second,
            "Two?",
            [part(|mut stage: Stage| async move {
                let (prompt, opening) = antigravity_opens(&mut stage).await;
                assert_eq!(opening["method"], "session/resume");
                assert_eq!(opening["sessionId"], "conversation-1");
                assert_eq!(prompt["params"]["prompt"][0]["text"], "Two?");
                antigravity_ends(&mut stage, &prompt, "Two.").await;
            })],
        )
        .await;
}

/// The person's own setup may reach the model by another account, which is not
/// sent what was said on their plan as its own conversation.
#[tokio::test]
async fn a_conversation_held_on_the_plan_is_not_gone_on_with_on_another_setup() {
    let mut session = Session::new(Program::ClaudeCode).await;
    let first = vec![system("Be brief."), user("One?")];
    session
        .run(
            first.clone(),
            "One?",
            [claude_replies("on-the-plan", "One.", |_, _| {})],
        )
        .await;
    session.on_own_setup = true;
    let mut second = first;
    second.extend([assistant("One."), user("Two?")]);
    session
        .run(
            second,
            "Two?",
            [claude_replies("on-the-setup", "Two.", |stage, _| {
                assert_eq!(stage.argument("--resume"), None);
            })],
        )
        .await;
}

/// What the session's tools have done is told with the rest, so that a
/// program taking over a thread does not do it again.
#[tokio::test]
async fn a_program_taking_over_a_thread_is_told_which_tools_ran_and_what_they_returned() {
    let session = Session::new(Program::ClaudeCode).await;
    let mut context = vec![system("Be brief."), user("Take a note.")];
    context.extend(swage_core::build_tool_round_messages(
        &[ToolCall {
            call_id: "c1".into(),
            name: "note".into(),
            arguments: json!({ "text": "milk" }),
        }],
        &[swage_core::ToolResult {
            call_id: "c1".into(),
            content: "kept as note 7".into(),
            is_error: false,
        }],
        "One moment.",
    ));
    context.push(user("Go on."));
    session
        .run(
            context,
            "Go on.",
            [claude_replies("new", "Done.", |stage, prompt| {
                assert_eq!(prompt, "Go on.");
                let instructions = stage.argument_file("--append-system-prompt-file");
                for told in [
                    "[user] Take a note.",
                    "[assistant] One moment.",
                    "milk",
                    "[tool] ",
                    "kept as note 7",
                ] {
                    assert!(instructions.contains(told), "{told}: {instructions}");
                }
            })],
        )
        .await;
}

/// A result that arrived as the turn began is handed over with the person's
/// message, and does not take its place.
#[tokio::test]
async fn what_was_delivered_after_the_person_spoke_goes_with_what_they_asked() {
    let session = Session::new(Program::ClaudeCode).await;
    let context = vec![
        system("Be brief."),
        user("Look into it."),
        assistant("Looking."),
        user("What of the other matter?"),
        user("The look is done.").with_delivered(true),
    ];
    session
        .run(
            context,
            "What of the other matter?",
            [claude_replies("new", "Done.", |stage, prompt| {
                assert_eq!(prompt, "What of the other matter?\n\nThe look is done.");
                let instructions = stage.argument_file("--append-system-prompt-file");
                assert!(instructions.contains("[user] Look into it."));
                assert!(!instructions.contains("other matter"));
            })],
        )
        .await;
}

#[tokio::test]
async fn a_conversation_the_program_no_longer_has_starts_over_whole() {
    // Whether the program had put the prompt to its model by the time it gave
    // up, of which nothing had come.
    for asked in [false, true] {
        let session = Session::new(Program::ClaudeCode).await;
        let first = vec![system("Be brief."), user("One?")];
        session
            .run(
                first.clone(),
                "One?",
                [claude_replies("lost", "One.", |_, _| {})],
            )
            .await;
        let mut second = first;
        second.extend([assistant("One."), user("Two?")]);
        let ran = session
            .run(
                second,
                "Two?",
                [
                    part(move |mut stage: Stage| async move {
                        stage.claude_prompt().await;
                        if asked {
                            stage.say(claude_starts("m1")).await;
                        }
                        stage
                            .say(json!({
                                "type": "result", "subtype": "error_during_execution",
                                "is_error": true, "errors": ["No conversation found"],
                            }))
                            .await;
                    }),
                    claude_replies("new", "Two.", |stage, _| {
                        assert_eq!(stage.argument("--resume"), None);
                        assert!(
                            stage
                                .argument_file("--append-system-prompt-file")
                                .contains("[assistant] One.")
                        );
                    }),
                ],
            )
            .await;
        assert_eq!(ran.reply(), "Two.", "asked: {asked}");
    }
}

/// The person sees a reply once the steps after it are done with it, and
/// nothing of one that a step they require failed on.
#[tokio::test]
async fn a_reply_is_shown_as_its_steps_leave_it_and_not_where_one_fails() {
    let mut session = Session::new(Program::ClaudeCode).await;
    for fails in [false, true] {
        session.steps = Some(Arc::new(Steps {
            fails,
            ..Steps::default()
        }));
        let ran = session
            .run(
                vec![user("Hello?")],
                "Hello?",
                [claude_replies(
                    "kept",
                    "As the model said it.",
                    |stage, _| {
                        assert_eq!(
                            stage.argument_file("--append-system-prompt-file"),
                            "Added by a step."
                        );
                    },
                )],
            )
            .await;
        if fails {
            assert!(matches!(ran.result, Err(AgentError::RequiredStepFailed(_))));
            assert_eq!(ran.shown(), "");
            let kept = session.turn(ran.turn_id).await.assistant_response;
            assert_eq!(kept.unwrap_or_default(), "");
        } else {
            assert_eq!(ran.reply(), "Rewritten.");
            assert_eq!(ran.shown(), "Rewritten.");
        }
    }
}

#[tokio::test]
async fn a_program_nobody_is_signed_in_to_says_what_to_run() {
    // The sign-in may end between the program's word on it and the turn.
    let mut session = Session::new(Program::ClaudeCode).await;
    let ended = session
        .run(
            vec![user("Hello?")],
            "Hello?",
            [part(|mut stage: Stage| async move {
                stage.claude_prompt().await;
                stage.say(claude_opens("none")).await;
                stage
                    .say(json!({
                        "type": "assistant", "error": "authentication_failed",
                        "message": { "content": [{ "type": "text", "text": "Not logged in" }] },
                    }))
                    .await;
            })],
        )
        .await;
    session.sign_in = Some(r#"{"loggedIn":false,"authMethod":"none"}"#);
    let signed_out = session.run(vec![user("Hello?")], "Hello?", []).await;
    for ran in [ended, signed_out] {
        let error = ran.result.unwrap_err().to_string();
        assert!(error.contains("`claude auth login`"), "{error}");
        assert!(ran.events.iter().any(|event| matches!(
            event,
            AgentEvent::Error { message, .. } if message.contains("`claude auth login`")
        )));
    }

    session.sign_in = None;
    let ran = session.run(vec![user("Hello?")], "Hello?", []).await;
    let error = ran.result.unwrap_err().to_string();
    assert!(
        error.contains("Check that it is installed there"),
        "{error}"
    );
}

/// Where it is Swage that could not make ready what the program is handed, the
/// person is told that and not to see whether the program is installed.
#[tokio::test]
async fn what_swage_could_not_make_ready_is_not_blamed_on_a_missing_program() {
    let session = Session::new(Program::ClaudeCode).await;
    let data = session.folder.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("program-runs"), "").unwrap();
    let ran = session.run(vec![user("Hello?")], "Hello?", []).await;
    let error = ran.result.as_ref().unwrap_err().to_string();
    assert!(error.contains("could not be written"), "{error}");
    assert!(!error.contains("installed there"), "{error}");
    assert_eq!(ran.attempt().outcome, ProviderAttemptOutcome::NotSent);
}

/// A person who lets Claude Code work on its own setup may still be on their
/// plan. Where that sign-in runs out they are told to sign in again.
#[tokio::test]
async fn a_plan_whose_sign_in_ran_out_says_what_to_run_on_the_person_s_own_setup_too() {
    let mut session = Session::new(Program::ClaudeCode).await;
    session.on_own_setup = true;
    let ran = session
        .run(
            vec![user("Hello?")],
            "Hello?",
            [part(|mut stage: Stage| async move {
                stage.claude_prompt().await;
                stage.say(claude_opens("none")).await;
                stage
                    .say(json!({
                        "type": "assistant", "error": "authentication_failed",
                        "message": { "content": [{ "type": "text", "text": "401" }] },
                    }))
                    .await;
                stage
                    .say(json!({
                        "type": "result", "subtype": "success", "is_error": true,
                        "result": "401 OAuth token has expired",
                    }))
                    .await;
            })],
        )
        .await;
    let error = ran.result.unwrap_err().to_string();
    assert!(error.contains("`claude auth login`"), "{error}");
}

/// A program signed in with a key or a cloud account works as well as on the
/// person's plan, and bills them for it, so it is not started on the turn.
#[tokio::test]
async fn a_program_that_would_bill_another_way_is_not_given_the_turn() {
    for (program, sign_in, how, command) in [
        (
            Program::ClaudeCode,
            r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"firstParty","apiKeySource":"ANTHROPIC_API_KEY"}"#,
            "'ANTHROPIC_API_KEY'",
            "`claude auth login`",
        ),
        (
            Program::Antigravity,
            "Signed in via Gemini API key (GEMINI_API_KEY).\n",
            "'Gemini API key (GEMINI_API_KEY)'",
            "`agy login`",
        ),
        // Nor is one that does not say, whatever it might have used.
        (
            Program::Antigravity,
            "Error: the keyring could not be opened\n",
            "did not say",
            "Antigravity",
        ),
    ] {
        let mut session = Session::new(program).await;
        session.sign_in = Some(sign_in);
        let ran = session.run(vec![user("Hello?")], "Hello?", []).await;
        let error = ran.result.unwrap_err().to_string();
        assert!(error.contains(how) && error.contains(command), "{error}");
    }
}

/// A program whose person lets it work on a gateway or a key it is set up with
/// does so, given what their settings say of that and none of what would change
/// how it works, and the turn's record says what it worked on.
#[tokio::test]
async fn a_program_let_work_on_its_own_setup_runs_the_turn_and_the_record_names_it() {
    let mut session = Session::new(Program::ClaudeCode).await;
    session.sign_in =
        Some(r#"{"loggedIn":true,"authMethod":"oauth_token","apiProvider":"firstParty"}"#);
    let refused = session.run(vec![user("Hello?")], "Hello?", []).await;
    let error = refused.result.as_ref().unwrap_err().to_string();
    assert!(error.contains("Settings, under Providers"), "{error}");
    assert!(!error.contains("empty Command"), "{error}");
    assert_eq!(refused.attempt().outcome, ProviderAttemptOutcome::NotSent);

    // A script the person entered may be all that keeps it off their plan.
    session.command = Some("/opt/through-the-gateway");
    let refused = session.run(vec![user("Hello?")], "Hello?", []).await;
    let error = refused.result.as_ref().unwrap_err().to_string();
    assert!(
        error.contains("If `/opt/through-the-gateway` is what sets that up, empty Command"),
        "{error}"
    );
    session.command = None;

    session.on_own_setup = true;
    let settings = session.folder.path().join("home/.claude/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let held = json!({
        "env": {
            "ANTHROPIC_BASE_URL": "https://gateway.example",
            "ANTHROPIC_AUTH_TOKEN": "a-token",
            "CLAUDE_CODE_USE_BEDROCK": "1",
            "KEY_VAULT": "https://vault.example",
            // Each would put something of the person's own terminal before
            // what the session says.
            "CLAUDE_CODE_PLUGIN_DIRS": "/home/me/plugin",
            "CLAUDE_CODE_EFFORT_LEVEL": "low",
            "CLAUDE_CODE_DISABLE_CLAUDE_MDS": "0",
            "ENABLE_TOOL_SEARCH": "true",
        },
        "apiKeyHelper": "print-a-key",
        "modelOverrides": { "opus": "the-gateway-s-opus" },
        "outputStyle": "Pirate",
        "language": "French",
        "agent": "a-persona",
        "enabledPlugins": { "a@market": true },
        "statusLine": { "type": "command", "command": "status" },
        "hooks": { "SessionStart": [] },
        "permissions": { "defaultMode": "acceptEdits" },
    });
    std::fs::write(&settings, held.to_string()).unwrap();
    let ran = session
        .run(
            vec![user("Hello?")],
            "Hello?",
            [claude_replies("kept", "Hello.", |stage, _| {
                assert_eq!(stage.argument("--setting-sources").unwrap(), "");
                let mut given: Value =
                    serde_json::from_str(&stage.argument_file("--settings")).unwrap();
                let variables = given["env"].take();
                assert_eq!(
                    given,
                    json!({
                        "env": null,
                        "apiKeyHelper": "print-a-key",
                        "modelOverrides": { "opus": "the-gateway-s-opus" },
                    })
                );
                for (name, value) in [
                    ("ANTHROPIC_BASE_URL", "https://gateway.example"),
                    ("ANTHROPIC_AUTH_TOKEN", "a-token"),
                    ("CLAUDE_CODE_USE_BEDROCK", "1"),
                    ("KEY_VAULT", "https://vault.example"),
                    ("CLAUDE_CODE_DISABLE_CLAUDE_MDS", "1"),
                    ("ENABLE_TOOL_SEARCH", "false"),
                ] {
                    assert_eq!(variables[name], value, "{name}");
                }
                for name in ["CLAUDE_CODE_PLUGIN_DIRS", "CLAUDE_CODE_EFFORT_LEVEL"] {
                    assert!(variables.get(name).is_none(), "{name}");
                }
            })],
        )
        .await;
    assert_eq!(ran.reply(), "Hello.");
    let attempt = ran.attempt();
    assert_eq!(attempt.outcome, ProviderAttemptOutcome::Succeeded);
    assert_eq!(
        attempt.request.as_ref().unwrap()["works_on"],
        "a token it was given (oauth_token)"
    );

    // The folder the person keeps the program's own files in is the one it
    // is run with and the one its settings are read from.
    let moved = session.folder.path().join("claude");
    std::fs::create_dir_all(&moved).unwrap();
    std::fs::write(
        moved.join("settings.json"),
        json!({ "env": { "ANTHROPIC_BASE_URL": "https://moved.example" } }).to_string(),
    )
    .unwrap();
    session.moved_to = Some(moved.clone());
    session
        .run(
            vec![user("Hello?")],
            "Hello?",
            [claude_replies("moved", "Hello.", move |stage, _| {
                let given: Value =
                    serde_json::from_str(&stage.argument_file("--settings")).unwrap();
                assert_eq!(given["env"]["ANTHROPIC_BASE_URL"], "https://moved.example");
                let kept_in = ("CLAUDE_CONFIG_DIR", moved.into_os_string());
                assert!(stage.launch.environment.contains(&kept_in));
            })],
        )
        .await;
    session.moved_to = None;

    std::fs::write(&settings, "{").unwrap();
    let unread = session.run(vec![user("Hello?")], "Hello?", []).await;
    let error = unread.result.as_ref().unwrap_err().to_string();
    assert!(error.contains("settings.json could not be read"), "{error}");
}

/// A key a run is handed from the person's settings is shown to nobody where
/// their gateway repeats it, whichever part of the settings it came in.
#[tokio::test]
async fn a_key_the_person_s_gateway_repeats_is_not_shown() {
    let mut session = Session::new(Program::ClaudeCode).await;
    session.sign_in =
        Some(r#"{"loggedIn":true,"authMethod":"oauth_token","apiProvider":"firstParty"}"#);
    session.on_own_setup = true;
    let settings = session.folder.path().join("home/.claude/settings.json");
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let held = json!({ "env": {
        "ANTHROPIC_BASE_URL": "https://me:addressed-7Kq2@gateway.example",
        "ANTHROPIC_AUTH_TOKEN": "handed-over-9Xw4",
        "ANTHROPIC_CUSTOM_HEADERS": "X-Team: builders\nX-Api-Key: in-a-header-3Vb8\n\
                                     Cookie: first=in-a-cookie-5Tn1; second=its-second-2Hd6",
        "GATEWAY_LOGIN": "oddly-named-9f8Kq27XwZ41mN0pLr",
        "GATEWAY_PASS": "sh0rt",
    }});
    std::fs::write(&settings, held.to_string()).unwrap();
    let ran = session
        .run(
            vec![user("Hello?")],
            "Hello?",
            [part(|mut stage: Stage| async move {
                stage.claude_prompt().await;
                stage.say(claude_opens("kept")).await;
                claude_says(&mut stage, "m1", "I was given handed-").await;
                let rest = json!({ "type": "text_delta", "text": "over-9Xw4 to use." });
                stage
                    .say(json!({ "type": "stream_event", "event": {
                        "type": "content_block_delta", "index": 0, "delta": rest,
                    }}))
                    .await;
                stage
                    .say(json!({
                        "type": "assistant", "error": "authentication_failed",
                        "message": { "content": [{ "type": "text", "text": "401" }] },
                    }))
                    .await;
                stage
                    .say(json!({
                        "type": "result", "subtype": "success", "is_error": true,
                        "result": "401 for builders: no such key as handed-over-9Xw4, \
                                   in-a-header-3Vb8, addressed-7Kq2, in-a-cookie-5Tn1, \
                                   its-second-2Hd6, oddly-named-9f8Kq27XwZ41mN0pLr or sh0rt",
                    }))
                    .await;
            })],
        )
        .await;
    let error = ran.result.as_ref().unwrap_err().to_string();
    assert!(error.contains("401 for builders"), "{error}");
    // Signing in to a plan mends nothing where the gateway refused the key.
    assert!(!error.contains("auth login"), "{error}");
    let (views, mut seen) = mpsc::unbounded_channel();
    let mut live =
        crate::turn::live_turn::LiveTurn::new(views, session.state.storage.clone(), "a-model");
    let kept_back = ran.events.into_iter();
    let not_shown: Vec<_> = kept_back
        .filter_map(|event| live.show(ran.turn_id, event))
        .collect();
    let shown: Vec<_> = std::iter::from_fn(|| seen.try_recv().ok()).collect();
    assert!(format!("{shown:?}").contains("I was given"), "{shown:?}");
    let told = format!(
        "{error} {shown:?} {not_shown:?} {:?}",
        session.turn(ran.turn_id).await
    );
    for key in [
        "handed-over-9Xw4",
        "in-a-header-3Vb8",
        "addressed-7Kq2",
        "in-a-cookie-5Tn1",
        "its-second-2Hd6",
        "oddly-named-9f8Kq27XwZ41mN0pLr",
        "sh0rt",
    ] {
        assert!(!told.contains(key), "{key} in {told}");
    }
}

/// A program tells which model it is on before that model has answered, and
/// tells it again in other words once it has.
#[tokio::test]
async fn a_model_is_named_once_and_only_once_it_answered() {
    let session = Session::new(Program::ClaudeCode).await;
    let served = |ran: &Ran| -> Vec<String> {
        ran.events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::RuntimeModelServed { model, .. } => Some(model.model_id.clone()),
                _ => None,
            })
            .collect()
    };
    let ran = session
        .run(
            vec![user("Hello?")],
            "Hello?",
            [part(|mut stage: Stage| async move {
                stage.claude_prompt().await;
                stage.say(claude_opens("kept")).await;
                stage
                    .say(json!({ "type": "stream_event", "event": {
                        "type": "message_start",
                        "message": { "id": "m1", "model": "claude-a" },
                    }}))
                    .await;
                stage
                    .say(json!({
                        "type": "result", "subtype": "success", "is_error": true,
                        "result": "overloaded",
                    }))
                    .await;
            })],
        )
        .await;
    assert!(ran.result.is_err());
    assert!(served(&ran).is_empty(), "{:?}", served(&ran));
    assert!(!ran.attempt().contributed_output);

    let ran = session
        .run(
            vec![user("Hello?")],
            "Hello?",
            [claude_replies("kept", "Hello.", |_, _| {})],
        )
        .await;
    assert_eq!(served(&ran), ["claude-a"]);
    assert!(ran.attempt().contributed_output);
}

/// The program's own conversation holds what was said as it was said, so
/// where a step takes something out of it the program is handed the rest
/// afresh, on that turn and the one after.
#[tokio::test]
async fn what_a_step_takes_out_of_earlier_messages_does_not_reach_the_program() {
    let mut session = Session::new(Program::ClaudeCode).await;
    let mut context = vec![user("My address is 1 High Street."), assistant("Noted.")];
    session
        .run(
            context[..1].to_vec(),
            "My address is 1 High Street.",
            [claude_replies("kept", "Noted.", |_, _| {})],
        )
        .await;
    session.steps = Some(Arc::new(Steps {
        takes_out: Some("1 High Street"),
        ..Steps::default()
    }));
    context.push(user("Go on."));
    session
        .run(
            context.clone(),
            "Go on.",
            [claude_replies("without", "Gone on.", |stage, prompt| {
                assert_eq!(stage.argument("--resume"), None);
                assert_eq!(prompt, "Go on.");
                let told = stage.argument_file("--append-system-prompt-file");
                assert!(told.contains("My address is ."), "{told}");
                assert!(!told.contains("High Street"), "{told}");
            })],
        )
        .await;
    session.steps = None;
    context.extend([assistant("Rewritten."), user("And again.")]);
    session
        .run(
            context,
            "And again.",
            [claude_replies("whole", "Done.", |stage, _| {
                assert_eq!(stage.argument("--resume"), None);
            })],
        )
        .await;
}

/// Where a step takes out what the person has just asked, there is nothing to
/// answer. What they asked before has been answered, so asking it again would
/// have the program do its work twice.
#[tokio::test]
async fn an_answered_message_is_not_asked_again_where_a_step_takes_out_the_latest() {
    for kept in [true, false] {
        let mut session = Session::new(Program::ClaudeCode).await;
        let mut context = vec![user("Send the invoice.")];
        if kept {
            session
                .run(
                    context.clone(),
                    "Send the invoice.",
                    [claude_replies("kept", "Sent.", |_, _| {})],
                )
                .await;
        }
        context.extend([assistant("Sent."), user("Thank you.")]);
        session.steps = Some(Arc::new(Steps {
            drops_the_last: true,
            ..Steps::default()
        }));
        // No part is played: the program is not to be run at all.
        let ran = session.run(context, "Thank you.", []).await;
        let refused = ran.result.expect_err("nothing is asked").to_string();
        assert!(refused.contains("left nothing for the model"), "{refused}");
    }
}

/// A step can put the request in words the person has used before. It is asked
/// all the same, and where a step takes it out, the earlier message in those
/// words is not.
#[tokio::test]
async fn a_request_in_words_used_before_is_told_from_the_one_already_answered() {
    let mut session = Session::new(Program::ClaudeCode).await;
    session.steps = Some(Arc::new(Steps {
        takes_out: Some("Please "),
        ..Steps::default()
    }));
    let context = vec![
        user("Run the tests."),
        assistant("They passed."),
        user("Please Run the tests."),
    ];
    let asks = claude_replies("new", "They passed again.", |stage, prompt| {
        assert_eq!(prompt, "Run the tests.");
        let told = stage.argument_file("--append-system-prompt-file");
        assert!(told.contains("They passed."), "{told}");
    });
    let ran = session.run(context, "Please Run the tests.", [asks]).await;
    ran.result.expect("the request is answered");

    session.steps = Some(Arc::new(Steps {
        takes_out: Some(" All green."),
        drops_the_last: true,
        ..Steps::default()
    }));
    let context = vec![
        user("Run the tests."),
        assistant("They passed. All green."),
        user("Run the tests."),
    ];
    let ran = session.run(context, "Run the tests.", []).await;
    let refused = ran.result.expect_err("nothing is asked").to_string();
    assert!(refused.contains("left nothing for the model"), "{refused}");
}

/// A step can put a summary in place of what was said before and rewrite the
/// request as well, in words used before too. The summary is told, and is no
/// part of what is asked.
#[tokio::test]
async fn a_step_s_summary_is_told_and_not_asked_with_a_rewritten_request() {
    for request in ["Book the room.", "Send the invoice."] {
        let mut session = Session::new(Program::ClaudeCode).await;
        session.steps = Some(Arc::new(Steps {
            takes_out: Some("Please "),
            sums_up: true,
            ..Steps::default()
        }));
        let as_sent = format!("Please {request}");
        let context = vec![
            user("Send the invoice."),
            assistant("Sent."),
            user(&as_sent),
        ];
        let asks = claude_replies("new", "Done.", move |stage, prompt| {
            assert_eq!(prompt, request);
            let told = stage.argument_file("--append-system-prompt-file");
            assert!(told.contains("the invoice was sent"), "{told}");
        });
        let ran = session.run(context, &as_sent, [asks]).await;
        ran.result.expect("the request is answered");
    }
}

/// Where a step rewrites an answered message into the words of the request and
/// takes the request out, none of what was answered is asked again.
#[tokio::test]
async fn answered_messages_a_step_makes_alike_are_not_asked_again() {
    let mut session = Session::new(Program::ClaudeCode).await;
    session.steps = Some(Arc::new(Steps {
        takes_out: Some("Please "),
        drops_the_last: true,
        ..Steps::default()
    }));
    let context = vec![
        user("Please Run the tests."),
        assistant("They passed."),
        user("Run the tests."),
        assistant("They passed again."),
        user("Run the tests."),
    ];
    let ran = session.run(context, "Run the tests.", []).await;
    let refused = ran.result.expect_err("nothing is asked").to_string();
    assert!(refused.contains("left nothing for the model"), "{refused}");
}

/// A step can add to what the person asks and rewrite it as well, or rewrite
/// the reply before it. The program is asked both, and nothing earlier.
#[tokio::test]
async fn a_rewritten_request_is_asked_with_what_a_step_adds_to_it() {
    for takes_out in ["Please ", "e"] {
        let mut session = Session::new(Program::ClaudeCode).await;
        session.steps = Some(Arc::new(Steps {
            takes_out: Some(takes_out),
            adds: Some("Also book a projector."),
            ..Steps::default()
        }));
        let context = vec![
            user("Send the invoice."),
            assistant("Sent."),
            user("Please Book the room."),
        ];
        let request = "Please Book the room.".replace(takes_out, "");
        let asks = claude_replies("new", "Booked.", move |_, prompt| {
            assert_eq!(prompt, format!("{request}\n\nAlso book a projector."));
        });
        let ran = session.run(context, "Please Book the room.", [asks]).await;
        ran.result.expect("the request is answered");
    }
}

/// A context put together without the person's message has it added, and what
/// they asked before stays what was said before.
#[tokio::test]
async fn a_context_without_the_person_s_message_asks_it_and_no_earlier_one() {
    let session = Session::new(Program::ClaudeCode).await;
    session
        .run(
            vec![user("Send the invoice."), assistant("Sent.")],
            "Thank you.",
            [claude_replies("new", "Done.", |stage, prompt| {
                assert_eq!(prompt, "Thank you.");
                let told = stage.argument_file("--append-system-prompt-file");
                assert!(told.contains("[user] Send the invoice."), "{told}");
            })],
        )
        .await;
}

/// Messages that waited for the turn before to end are answered by one turn,
/// so a program new to the conversation is asked all of them.
#[tokio::test]
async fn messages_that_waited_together_are_all_asked_of_a_new_program() {
    let session = Session::new(Program::ClaudeCode).await;
    session
        .run(
            vec![
                user("Send the invoice."),
                assistant("Sent."),
                user("Book the room."),
                user("And the projector."),
            ],
            "Book the room.\n\nAnd the projector.",
            [claude_replies("new", "Booked.", |stage, prompt| {
                assert_eq!(prompt, "Book the room.\n\nAnd the projector.");
                let told = stage.argument_file("--append-system-prompt-file");
                assert!(!told.contains("Book the room."), "{told}");
            })],
        )
        .await;
}

/// What corrects something the program was told earlier goes with the
/// person's message. Where a step takes it out, the program would go on by
/// what it was told, so it begins another conversation.
#[tokio::test]
async fn a_program_is_not_gone_on_with_where_a_step_takes_out_the_correction() {
    let note = swage_context::opening::change_note(&[swage_context::opening::OpeningChange {
        element: "prompts".to_owned(),
        key: "AGENTS.md".to_owned(),
        label: "AGENTS.md".to_owned(),
        text: Some("Release on Tuesdays.".to_owned()),
        earlier: None,
    }])
    .expect("a change is told");
    let mut session = Session::new(Program::ClaudeCode).await;
    let mut context = vec![user("One?")];
    session
        .run(
            context.clone(),
            "One?",
            [claude_replies("kept", "One.", |_, _| {})],
        )
        .await;
    context.extend([
        assistant("One."),
        swage_context::opening::noted(user("Two?"), &note),
    ]);
    session.steps = Some(Arc::new(Steps {
        takes_out: Some(Box::leak(note.into_boxed_str())),
        ..Steps::default()
    }));
    session
        .run(
            context,
            "Two?",
            [claude_replies("new", "Two.", |stage, prompt| {
                assert_eq!(stage.argument("--resume"), None);
                assert_eq!(prompt.trim(), "Two?");
            })],
        )
        .await;
}

/// A call of the model cut off by a Stop took what it had been counted at.
#[tokio::test]
async fn a_stopped_turn_counts_the_call_in_hand() {
    let mut session = Session::new(Program::ClaudeCode).await;
    session.stops_at_an_open_question = true;
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(|mut stage: Stage| async move {
                stage.claude_prompt().await;
                stage.say(claude_opens("kept")).await;
                claude_says(&mut stage, "m1", "One moment.").await;
                stage
                    .say(json!({ "type": "stream_event", "event": {
                        "type": "message_start",
                        "message": {
                            "id": "m2", "model": "claude-a",
                            "usage": { "input_tokens": 300, "output_tokens": 1 },
                        },
                    }}))
                    .await;
                let config: Value =
                    serde_json::from_str(&stage.argument_file("--mcp-config")).unwrap();
                let server = &config["mcpServers"]["session"];
                // The question it raises stops the turn, so nothing answers.
                let _ = reqwest::Client::new()
                    .post(server["url"].as_str().unwrap())
                    .header(
                        "Authorization",
                        server["headers"]["Authorization"].as_str().unwrap(),
                    )
                    .json(&json!({
                        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": { "name": "shell", "arguments": { "command": "make" } },
                    }))
                    .send()
                    .await;
            })],
        )
        .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    assert_eq!(ran.attempt().outcome, ProviderAttemptOutcome::Interrupted);
    let turn = session.turn(ran.turn_id).await;
    assert_eq!(
        (turn.input_tokens, turn.output_tokens),
        (Some(540), Some(6))
    );
}

/// A reply of the wrong shape is corrected in the same conversation, so the
/// calls already made are not made again.
#[tokio::test]
async fn a_reply_of_the_wrong_shape_is_corrected_where_it_was_given() {
    // What is wrong with it quotes a key, which goes no further.
    const KEY: &str = "AKIAABCDEFGHIJKLMNOP"; // Invented. gitleaks:allow
    const WRONG: &str = r#"{"answer":"yes","AKIAABCDEFGHIJKLMNOP":1}"#; // gitleaks:allow
    let mut session = Session::new(Program::ClaudeCode).await;
    session.schema = Some((
        json!({
            "type": "object",
            "properties": { "answer": { "type": "string" } },
            "required": ["answer"],
            "additionalProperties": false,
        }),
        1,
    ));
    let ran = session
        .run(
            vec![user("The answer?")],
            "The answer?",
            [
                claude_replies("kept", WRONG, |stage, _| {
                    assert!(
                        stage
                            .argument_file("--append-system-prompt-file")
                            .contains("answer")
                    );
                }),
                claude_replies("kept", r#"{"answer":"yes"}"#, |stage, prompt| {
                    assert_eq!(stage.argument("--resume").unwrap(), "kept");
                    assert!(!prompt.contains("The answer?"));
                    assert!(
                        prompt.contains("unexpected") && !prompt.contains(KEY),
                        "{prompt}"
                    );
                }),
            ],
        )
        .await;
    assert_eq!(ran.reply(), r#"{"answer":"yes"}"#);
    assert_eq!(ran.shown(), format!(r#"{WRONG}{{"answer":"yes"}}"#));
    assert!(ran.events.iter().any(|event| matches!(
        event,
        AgentEvent::OutputSchemaRetry { errors, .. }
            if !errors.is_empty() && errors.iter().all(|error| !error.message.contains(KEY))
    )));
    assert_eq!(
        ran.result.unwrap().structured_output,
        Some(json!({ "answer": "yes" }))
    );
}

// --- Antigravity ---

/// Answer what the program is asked up to its prompt, and give the prompt's
/// request with the parameters the conversation was opened with.
async fn antigravity_opens(stage: &mut Stage) -> (Value, Value) {
    antigravity_version(stage, "1.6.6").await
}

async fn antigravity_version(stage: &mut Stage, version: &str) -> (Value, Value) {
    let mut opening = Value::Null;
    let mut chosen = Vec::new();
    loop {
        let asked = stage.hear().await.expect("the turn goes on");
        let result = match asked["method"].as_str().unwrap() {
            "initialize" => json!({ "protocolVersion": 1, "agentInfo":{"version":version},
                "agentCapabilities":{"promptCapabilities":{"image":true}} }),
            method @ ("session/new" | "session/resume") => {
                opening = asked["params"].clone();
                opening["method"] = method.into();
                json!({ "sessionId": "conversation-1" })
            }
            "session/set_config_option" => {
                let choice = &asked["params"];
                assert_eq!(choice["sessionId"], "conversation-1");
                chosen.push(json!([choice["configId"], choice["value"]]));
                json!({ "configOptions": [{ "id": "model", "currentValue": "gemini-a" }] })
            }
            "session/prompt" => {
                let session_s = [["model", "a-model"], ["thought_level", "high"]];
                assert_eq!(json!(chosen), json!(session_s));
                return (asked, opening);
            }
            other => panic!("unexpected request: {other}"),
        };
        stage
            .say(json!({ "jsonrpc": "2.0", "id": asked["id"], "result": result }))
            .await;
    }
}

/// Ask leave for `call`, and give whether it was granted.
async fn leave_for(stage: &mut Stage, call: Value) -> bool {
    stage
        .say(json!({
            "jsonrpc": "2.0", "id": "leave", "method": "session/request_permission",
            "params": {
                "sessionId": "conversation-1",
                "options": [
                    { "optionId": "yes", "kind": "allow_once" },
                    { "optionId": "always", "kind": "allow_always" },
                    { "optionId": "no", "kind": "reject_once" },
                ],
                "toolCall": call,
            },
        }))
        .await;
    let answer = stage.hear().await.expect("the program is answered");
    assert_eq!(answer["id"], "leave");
    match answer["result"]["outcome"]["optionId"].as_str() {
        Some("yes") => true,
        Some("no") => false,
        other => panic!("unexpected answer: {other:?}"),
    }
}

async fn antigravity_ends(stage: &mut Stage, prompt: &Value, reply: &str) {
    stage
        .say(
            json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "update": {
                "sessionUpdate": "agent_message_chunk", "messageId": "m1",
                "content": { "type": "text", "text": reply },
            }}}),
        )
        .await;
    stage
        .say(json!({ "jsonrpc": "2.0", "id": prompt["id"], "result": {
            "stopReason": "end_turn",
            "usage": { "inputTokens": 40, "cachedReadTokens": 60, "outputTokens": 7 },
        }}))
        .await;
}

/// Three minutes is all the program allows a call, so the call is made while
/// it waits for leave, and once only.
#[tokio::test]
async fn antigravity_is_given_leave_for_a_session_tool_once_its_result_is_there() {
    let session = Session::new(Program::Antigravity).await;
    let storage = Arc::clone(&session.storage);
    let ran = session
        .run(
            vec![system("Be brief."), user("Take a note.")],
            "Take a note.",
            [part(move |mut stage: Stage| async move {
                let (prompt, opening) = antigravity_opens(&mut stage).await;
                assert_eq!(opening["method"], "session/new");
                assert_eq!(
                    opening["_meta"]["antigravity"]["systemPrompt"]["append"],
                    "Be brief."
                );
                assert_eq!(prompt["params"]["prompt"][0]["text"], "Take a note.");
                let allowed = leave_for(
                    &mut stage,
                    json!({
                        "toolCallId": "c1", "name": "call_mcp_tool", "kind": "other",
                        "rawInput": {
                            "ServerName": "session", "ToolName": "note",
                            "Arguments": { "text": "milk" },
                        },
                    }),
                )
                .await;
                assert!(allowed);
                assert_eq!(storage.db.lock().await.tool_calls.len(), 1);
                let server = &opening["mcpServers"][0];
                let called = over_the_link(
                    server["url"].as_str().unwrap(),
                    server["headers"][0]["value"].as_str().unwrap(),
                    "tools/call",
                    json!({ "name": "note", "arguments": { "text": "milk" } }),
                )
                .await;
                assert!(
                    called["content"][0]["text"]
                        .as_str()
                        .unwrap()
                        .contains("milk")
                );
                antigravity_ends(&mut stage, &prompt, "Noted.").await;
            })],
        )
        .await;
    assert_eq!(ran.reply(), "Noted.");
    let sent = ran.result.as_ref().unwrap();
    assert_eq!((sent.input_tokens, sent.output_tokens), (100, 7));
    assert_eq!(ran.cached_input(), (60, 0, 0));
    let calls = session
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1, "the call ran once");
    let settings = session
        .folder
        .path()
        .join("home/.gemini/antigravity-cli/swage/settings.json");
    let settings: Value = serde_json::from_slice(&std::fs::read(settings).unwrap()).unwrap();
    assert_eq!(settings["permissions"]["allow"], json!([]));
}

fn command(line: &str) -> Value {
    json!({
        "toolCallId": "c1", "name": "run_command", "kind": "execute",
        "rawInput": { "CommandLine": line },
    })
}

fn reading(path: &Path) -> Value {
    json!({
        "toolCallId": "c2", "name": "read_file", "kind": "read",
        "locations": [{ "path": path }],
    })
}

fn writing(path: &Path) -> Value {
    json!({
        "toolCallId": "c3", "name": "write_file", "kind": "edit",
        "locations": [{ "path": path }],
        "rawInput": { "Path": path, "Content": "x" },
    })
}

/// A run that asks leave for each of `calls` in turn.
fn asks_leave_for(calls: Vec<(Value, bool)>) -> Part {
    part(move |mut stage| async move {
        let (prompt, _) = antigravity_opens(&mut stage).await;
        for (call, expected) in calls {
            assert_eq!(
                leave_for(&mut stage, call.clone()).await,
                expected,
                "{call}"
            );
        }
        antigravity_ends(&mut stage, &prompt, "Done.").await;
    })
}

#[tokio::test]
async fn what_antigravity_does_itself_is_put_to_the_person_as_the_session_s_tool_would_be() {
    let mut session = Session::new(Program::Antigravity).await;
    // The sandbox Antigravity runs a command in opens the whole workspace.
    std::fs::remove_dir(session.workspace().join(".git")).unwrap();
    session.answers = vec![
        ApprovalDecisionValue::Approved,
        ApprovalDecisionValue::Rejected,
    ];
    let workspace = session.workspace();
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [asks_leave_for(vec![
                (command("make"), true),
                (writing(&workspace.join("notes.md")), false),
                // Neither of these is the person's to be asked about.
                (reading(&workspace.join("notes.md")), true),
                (
                    json!({ "toolCallId": "c4", "name": "browse", "kind": "fetch" }),
                    false,
                ),
            ])],
        )
        .await;
    assert_eq!(ran.reply(), "Done.");
    assert_eq!(ran.questions(), ["shell", "file_write"]);
    let actions = session.actions().await;
    assert_eq!(actions.len(), 4);
    let mut allowed: Vec<_> = actions
        .iter()
        .filter(|action| action["allowed"] == true)
        .map(|action| action["reviewed_as"][0]["tool"].as_str().unwrap())
        .collect();
    allowed.sort_unstable();
    assert_eq!(allowed, ["file_read", "shell"]);
}

/// What the program did itself is told as the calls of the session's tools it
/// amounts to, beside whatever leave it was given for them.
#[tokio::test]
async fn what_antigravity_does_itself_is_shown_and_recorded_as_calls() {
    let mut session = Session::new(Program::Antigravity).await;
    // The sandbox Antigravity runs a command in opens the whole workspace.
    std::fs::remove_dir(session.workspace().join(".git")).unwrap();
    session.answers = vec![ApprovalDecisionValue::Approved];
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(|mut stage: Stage| async move {
                let (prompt, _) = antigravity_opens(&mut stage).await;
                assert!(leave_for(&mut stage, command("make")).await);
                let mut done = command("make");
                done["sessionUpdate"] = "tool_call_update".into();
                done["status"] = "completed".into();
                done["rawOutput"] = "built".into();
                stage
                    .say(json!({
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": { "update": done },
                    }))
                    .await;
                antigravity_ends(&mut stage, &prompt, "Built.").await;
            })],
        )
        .await;
    assert_eq!(ran.result.as_ref().unwrap().tool_calls_count, 1);
    let calls = session
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "shell");
    assert!(ran.events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolEnd { call_id, status, .. } if call_id == "c1" && status == "success"
    )));
}

#[tokio::test]
async fn declining_an_antigravity_command_is_kept_even_when_reported_as_failed() {
    let mut session = Session::new(Program::Antigravity).await;
    std::fs::remove_dir(session.workspace().join(".git")).unwrap();
    session.answers = vec![ApprovalDecisionValue::Rejected];
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(|mut stage: Stage| async move {
                let (prompt, _) = antigravity_opens(&mut stage).await;
                let mut done = command("make");
                assert!(!leave_for(&mut stage, done.clone()).await);
                done["sessionUpdate"] = "tool_call_update".into();
                done["status"] = "failed".into();
                stage
                    .say(json!({
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": { "update": done },
                    }))
                    .await;
                antigravity_ends(&mut stage, &prompt, "Done.").await;
            })],
        )
        .await;
    assert_eq!(ran.reply(), "Done.");
    assert_eq!(ran.questions(), ["shell"]);
    let calls = session
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status.as_deref(), Some("rejected"));
    assert_eq!(
        calls[0].execution.unwrap().completion,
        swage_protocol::client::conversation::ToolCompletion::NotRun
    );
}

/// The program may do as much beside a question as it likes. What it ends
/// meanwhile is recorded at once, and it can go on without the answer.
#[tokio::test]
async fn antigravity_works_on_and_takes_its_question_back_while_it_is_open() {
    let session = Session::new(Program::Antigravity).await;
    std::fs::remove_dir(session.workspace().join(".git")).unwrap();
    let storage = Arc::clone(&session.storage);
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(move |mut stage: Stage| async move {
                let (prompt, _) = antigravity_opens(&mut stage).await;
                stage
                    .say(json!({
                        "jsonrpc": "2.0", "id": "leave", "method": "session/request_permission",
                        "params": {
                            "options": [{ "optionId": "yes", "kind": "allow_once" }],
                            "toolCall": command("make"),
                        },
                    }))
                    .await;
                while storage.db.lock().await.approvals.is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                stage
                    .say(ended_as("completed", "other", command("ls")))
                    .await;
                let recorded = async {
                    while !storage
                        .db
                        .lock()
                        .await
                        .tool_calls
                        .iter()
                        .any(|call| call.status.as_deref() == Some("success"))
                    {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                tokio::time::timeout(Duration::from_secs(5), recorded)
                    .await
                    .expect("the action is recorded while the question is open");
                antigravity_ends(&mut stage, &prompt, "Went on without it.").await;
            })],
        )
        .await;
    assert_eq!(ran.reply(), "Went on without it.");
    assert_eq!(ran.questions(), ["shell"]);
    let db = session.storage.db.lock().await;
    let questions: Vec<_> = db.approvals.values().map(|asked| &asked.state).collect();
    assert_eq!(questions, [&swage_storage::ApprovalState::Expired]);
    let calls: Vec<_> = db
        .tool_calls
        .iter()
        .map(|call| (call.call_id.as_str(), call.status.as_deref()))
        .collect();
    assert_eq!(calls, [("other", Some("success"))]);
}

/// The program says that `call`, by the name `id`, ended with `status`.
fn ended_as(status: &str, id: &str, mut call: Value) -> Value {
    call["toolCallId"] = id.into();
    call["sessionUpdate"] = "tool_call_update".into();
    call["status"] = status.into();
    json!({
        "jsonrpc": "2.0", "method": "session/update", "params": { "update": call },
    })
}

/// Antigravity reports what Swage refused it as an action that failed. None
/// of it ran, and asking for it over and over ends the turn even with the
/// person there.
#[tokio::test]
async fn what_swage_refuses_antigravity_is_recorded_as_not_run_and_counts() {
    use swage_protocol::client::conversation::ToolExecution;

    let session = Session::new(Program::Antigravity).await;
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(|mut stage: Stage| async move {
                antigravity_opens(&mut stage).await;
                for id in ["1", "2", "3"] {
                    let browse = json!({
                        "toolCallId": id, "name": "browse", "kind": "fetch",
                        "rawInput": { "url": "https://example.test" },
                    });
                    assert!(!leave_for(&mut stage, browse.clone()).await);
                    stage.say(ended_as("failed", id, browse)).await;
                }
                assert_eq!(stage.hear().await, None);
            })],
        )
        .await;
    assert!(ran.questions().is_empty());
    assert!(
        matches!(ran.result, Err(AgentError::RepeatedToolFailure(_))),
        "{:?}",
        ran.result
    );
    let calls = session
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 3);
    assert!(
        calls
            .iter()
            .all(|call| call.execution == Some(ToolExecution::refused())),
        "{calls:?}"
    );
}

/// What Antigravity asked for before something it did well is no part of the
/// failures after it, and what it asked for since is, whichever of them the
/// turn came to first.
#[tokio::test]
async fn antigravitys_calls_count_in_the_order_it_made_them() {
    let browse = json!({
        "name": "browse", "kind": "fetch", "rawInput": { "url": "https://example.test" },
    });
    let session_call = json!({
        "name": "call_mcp_tool", "kind": "other",
        "rawInput": { "ServerName": "session", "ToolName": "missing", "Arguments": {} },
    });
    let asks = |id: &str, call: &Value| {
        let mut call = call.clone();
        call["toolCallId"] = id.into();
        json!({
            "jsonrpc": "2.0", "id": id, "method": "session/request_permission",
            "params": {
                "options": [
                    { "optionId": "yes", "kind": "allow_once" },
                    { "optionId": "no", "kind": "reject_once" },
                ],
                "toolCall": call,
            },
        })
    };
    for refused in [browse, session_call] {
        let own = refused["name"] == "browse";
        for behind_a_question in [true, false] {
            let session = Session::new(Program::Antigravity).await;
            std::fs::remove_dir(session.workspace().join(".git")).unwrap();
            let state = session.state.clone();
            let storage = Arc::clone(&session.storage);
            let call = refused.clone();
            let ran = session
                .run(
                    vec![user("Go.")],
                    "Go.",
                    [part(move |mut stage: Stage| async move {
                        antigravity_opens(&mut stage).await;
                        let well_done = ended_as("completed", "other", command("ls"));
                        if behind_a_question {
                            stage.say(asks("make", &command("make"))).await;
                            let approval = loop {
                                let asked =
                                    storage.db.lock().await.approvals.values().next().cloned();
                                if let Some(asked) = asked {
                                    break asked;
                                }
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            };
                            stage.say(asks("1", &call)).await;
                            stage.say(well_done.clone()).await;
                            while !storage
                                .db
                                .lock()
                                .await
                                .tool_calls
                                .iter()
                                .any(|call| call.status.as_deref() == Some("success"))
                            {
                                tokio::time::sleep(Duration::from_millis(5)).await;
                            }
                            crate::approval_scope::decide_approval(
                                &state,
                                &approval,
                                swage_agent::ApprovalDecision {
                                    alternative: None,
                                    decision: ApprovalDecisionValue::Approved,
                                    scope: AnswerScope::Once,
                                    reason: None,
                                },
                            )
                            .await
                            .unwrap_or_else(|_| panic!("the answer is taken"));
                            assert_eq!(stage.hear().await.unwrap()["id"], "make");
                        } else {
                            stage.say(asks("1", &call)).await;
                        }
                        for id in ["1", "2", "3", "4"] {
                            if id != "1" {
                                stage.say(asks(id, &call)).await;
                            }
                            // The session's own call is the last that is
                            // answered with the turn's end.
                            if own || id != "4" {
                                assert_eq!(stage.hear().await.unwrap()["id"], id);
                            }
                            if own {
                                stage.say(ended_as("failed", id, call.clone())).await;
                            }
                            if id == "1" && !behind_a_question {
                                // The next request is there before the turn
                                // has taken this up.
                                stage.say(well_done.clone()).await;
                            }
                        }
                        assert_eq!(stage.hear().await, None);
                    })],
                )
                .await;
            assert!(
                matches!(ran.result, Err(AgentError::RepeatedToolFailure(_))),
                "{refused} {behind_a_question} {:?}",
                ran.result
            );
            let calls = session
                .storage
                .list_tool_calls_by_turn(ran.turn_id)
                .await
                .unwrap();
            let refusals = calls
                .iter()
                .filter(|call| call.status.as_deref() == Some("error"))
                .count();
            assert_eq!(refusals, 4, "{refused} {behind_a_question} {calls:?}");
        }
    }
}

/// A file the program read is in the record by its path, which the program
/// says beside the call and not in it.
#[tokio::test]
async fn a_file_antigravity_read_is_recorded_by_its_path() {
    let session = Session::new(Program::Antigravity).await;
    let notes = session.workspace().join("notes.md");
    let read = notes.clone();
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(|mut stage: Stage| async move {
                let (prompt, _) = antigravity_opens(&mut stage).await;
                assert!(leave_for(&mut stage, reading(&read)).await);
                // What it says as it ends leaves the file out.
                stage
                    .say(json!({
                        "jsonrpc": "2.0", "method": "session/update",
                        "params": { "update": {
                            "sessionUpdate": "tool_call_update", "toolCallId": "c2",
                            "name": "read_file", "kind": "read", "status": "completed",
                            "rawOutput": "notes",
                        }},
                    }))
                    .await;
                antigravity_ends(&mut stage, &prompt, "Read.").await;
            })],
        )
        .await;
    ran.result.as_ref().unwrap();
    let calls = session
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    let recorded: Value = serde_json::from_str(&calls[0].arguments).unwrap();
    assert_eq!(recorded, json!({ "path": notes }));
}

/// The program says nothing of a command until it is over, and one that ends
/// with the turn never is.
#[tokio::test]
async fn a_command_antigravity_was_running_as_its_turn_ended_is_shown_as_cancelled() {
    let mut other = command("make install");
    other["toolCallId"] = "c9".into();
    for stopped in [true, false] {
        let mut session = Session::new(Program::Antigravity).await;
        // The sandbox Antigravity runs a command in opens the whole workspace.
        std::fs::remove_dir(session.workspace().join(".git")).unwrap();
        session.answers = vec![ApprovalDecisionValue::Approved];
        session.stops_at_an_open_question = true;
        let other = other.clone();
        let ran = session
            .run(
                vec![user("Go.")],
                "Go.",
                [part(move |mut stage: Stage| async move {
                    let (prompt, _) = antigravity_opens(&mut stage).await;
                    assert!(leave_for(&mut stage, command("make")).await);
                    if !stopped {
                        antigravity_ends(&mut stage, &prompt, "Building.").await;
                        return;
                    }
                    // The person stops the turn at this question, so what it
                    // is about never begins.
                    stage
                        .say(json!({
                            "jsonrpc": "2.0", "id": "leave",
                            "method": "session/request_permission",
                            "params": {
                                "options": [{ "optionId": "yes", "kind": "allow_once" }],
                                "toolCall": other,
                            },
                        }))
                        .await;
                    assert_eq!(stage.hear().await, None);
                })],
            )
            .await;
        assert_eq!(ran.result.is_err(), stopped);
        let calls = session
            .storage
            .list_tool_calls_by_turn(ran.turn_id)
            .await
            .unwrap();
        let calls: Vec<_> = calls
            .iter()
            .map(|call| {
                (
                    call.call_id.as_str(),
                    call.tool.as_str(),
                    call.status.as_deref(),
                )
            })
            .collect();
        assert_eq!(calls, [("c1", "shell", Some("cancelled"))], "{stopped}");
    }
}

#[tokio::test]
async fn a_program_loses_reads_in_a_withdrawn_folder_except_where_still_granted() {
    let mut session = Session::new(Program::Antigravity).await;
    session.answers = vec![ApprovalDecisionValue::Rejected; 2];
    let workspace = session.workspace();
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(move |mut stage| async move {
                let (prompt, _) = antigravity_opens(&mut stage).await;
                let notes = workspace.join("notes.md");
                assert!(leave_for(&mut stage, reading(&notes)).await);
                std::fs::write(workspace.with_file_name("withdrawn"), "").unwrap();
                assert!(!leave_for(&mut stage, reading(&notes)).await);
                assert!(leave_for(&mut stage, reading(&workspace.join(".git/config"))).await);
                assert!(!leave_for(&mut stage, reading(Path::new("notes.md"))).await);
                antigravity_ends(&mut stage, &prompt, "Done.").await;
            })],
        )
        .await;
    assert_eq!(ran.reply(), "Done.");
    // The run has to ask for the folder now, whichever way a file is named.
    assert_eq!(ran.questions(), ["file_read", "file_read"]);
}

#[tokio::test]
async fn leave_the_session_lost_while_the_person_thought_is_not_given() {
    let mut session = Session::new(Program::Antigravity).await;
    session.answers = vec![ApprovalDecisionValue::Approved];
    session.withdraws_at_an_open_question = true;
    let notes = session.workspace().join("notes.md");
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [asks_leave_for(vec![(writing(&notes), false)])],
        )
        .await;
    assert_eq!(ran.questions(), ["file_write"]);
    assert_eq!(session.actions().await[0]["allowed"], false);
}

/// Outside the workspace, Antigravity's own file actions name their places as
/// the session's tools would, and a command its sandbox does not hold waits
/// for the yes that running outside Swage's limits does. A place Swage keeps
/// read-only is nobody's to open.
#[tokio::test]
async fn what_antigravity_lacks_is_settled_as_for_the_session_s_own_tools() {
    let mut session = Session::new(Program::Antigravity).await;
    session.answers = vec![
        ApprovalDecisionValue::Approved,
        ApprovalDecisionValue::Rejected,
        // Whether the command may run, and outside the limits.
        ApprovalDecisionValue::Approved,
    ];
    let outside = tempfile::tempdir().unwrap();
    let outside = outside.path().canonicalize().unwrap();
    std::fs::write(outside.join("a"), "").unwrap();
    let git = session.workspace().join(".git/config");
    let mut unheld = command("make");
    unheld["rawInput"]["BypassSandbox"] = json!(true);
    session
        .run(
            vec![user("Go.")],
            "Go.",
            [asks_leave_for(vec![
                (reading(&outside.join("a")), true),
                (reading(Path::new("/etc/passwd")), false),
                (writing(&git), false),
                (unheld, true),
            ])],
        )
        .await;
    let events = session.storage.list_audit_events().await.unwrap();
    let decided: Vec<_> = events
        .iter()
        .filter(|event| event.event_kind == "resource_decided")
        .map(|event| {
            let said = |key: &str| event.metadata[key].as_str().unwrap_or_default().to_owned();
            (
                said("tool"),
                said("resource"),
                said("decision"),
                said("because"),
            )
        })
        .collect();
    let row = |tool: &str, resource: String, decision: &str, because: &str| {
        (
            tool.to_owned(),
            resource,
            decision.to_owned(),
            because.to_owned(),
        )
    };
    let git = git.parent().unwrap().display();
    assert_eq!(
        decided,
        [
            row(
                "file_read",
                format!("folder.read:{}", outside.display()),
                "asked",
                ""
            ),
            row(
                "file_read",
                format!("folder.read:{}", outside.display()),
                "allowed",
                ""
            ),
            row("file_read", "folder.read:/etc".into(), "asked", ""),
            row(
                "file_read",
                "folder.read:/etc".into(),
                "refused",
                "declined"
            ),
            row(
                "file_write",
                format!("folder:{git}"),
                "refused",
                "not_offered"
            ),
            row("shell", "tool:shell".into(), "asked", ""),
            row("shell", "tool:shell".into(), "allowed", ""),
            row("shell", "unconfined".into(), "asked", ""),
            row("shell", "unconfined".into(), "allowed", ""),
        ]
    );
}

/// Work handed on by an agent that lacked the tool, in a folder of the
/// conversation's own: the person is asked once whether the work may use it.
#[tokio::test]
async fn antigravity_waits_once_for_a_tool_the_handing_agent_lacked() {
    let mut session = Session::new(Program::Antigravity).await;
    (session.state).replace_tool_dispatcher(Session::<MockStorage>::dispatcher(false));
    let workspace = session.workspace().canonicalize().unwrap();
    session.limits = crate::turn::Limits::of(swage_tool::run_access::RunAccess::default());
    session.answers = vec![ApprovalDecisionValue::Approved];
    let notes = workspace.join("notes.md");
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [asks_leave_for(vec![
                (reading(&notes), true),
                (reading(&notes), true),
            ])],
        )
        .await;
    assert_eq!(ran.reply(), "Done.");
    assert_eq!(ran.questions(), ["file_read"]);
}

/// The program's sandbox goes on opening what the session has lost, so a
/// command that sandbox was to hold is no longer held by it.
#[tokio::test]
async fn a_command_is_not_let_run_in_a_sandbox_that_opens_more_than_the_session_has_left() {
    let mut session = Session::new(Program::Antigravity).await;
    std::fs::remove_dir(session.workspace().join(".git")).unwrap();
    session.answers = vec![ApprovalDecisionValue::Approved];
    for withdraws in [false, true] {
        session.withdraws_at_an_open_question = withdraws;
        let ran = session
            .run(
                vec![user("Go.")],
                "Go.",
                [asks_leave_for(vec![(command("make"), !withdraws)])],
            )
            .await;
        assert_eq!(ran.questions(), ["shell"]);
    }
    let actions = session.actions().await;
    assert_eq!(
        actions[1]["reason"],
        "what the session may reach narrowed while it was reviewed"
    );
}

/// The program works on this machine, so it is let do nothing itself for a
/// session whose commands and files are on another.
#[tokio::test]
async fn antigravity_does_nothing_itself_for_a_session_on_another_machine() {
    let mut session = Session::new(Program::Antigravity).await;
    session.here = false;
    let workspace = session.workspace();
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(move |mut stage: Stage| async move {
                let directory = stage.launch.directory.clone().unwrap();
                assert_ne!(directory, workspace);
                assert!(!stage.launch.args.iter().any(|arg| arg == "--add-dir"));
                let (prompt, _) = antigravity_opens(&mut stage).await;
                assert!(!leave_for(&mut stage, command("ls")).await);
                assert!(!leave_for(&mut stage, reading(&directory.join("a"))).await);
                antigravity_ends(&mut stage, &prompt, "Done.").await;
            })],
        )
        .await;
    assert_eq!(ran.reply(), "Done.");
    assert!(ran.questions().is_empty());
}

#[tokio::test]
async fn a_stop_while_a_question_is_open_ends_the_program_unanswered() {
    let mut session = Session::new(Program::Antigravity).await;
    session.stops_at_an_open_question = true;
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(|mut stage: Stage| async move {
                antigravity_opens(&mut stage).await;
                stage
                    .say(json!({
                        "jsonrpc": "2.0", "id": "leave", "method": "session/request_permission",
                        "params": {
                            "options": [{ "optionId": "yes", "kind": "allow_once" }],
                            "toolCall": command("make"),
                        },
                    }))
                    .await;
                assert_eq!(stage.hear().await, None);
            })],
        )
        .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    let turn = session.storage.db.lock().await.turns[&ran.turn_id].clone();
    assert_eq!(turn.state, TurnState::Cancelled);
}

/// The program's conversation notes are its own, and its leave to touch them
/// is on the record beside every other.
#[tokio::test]
async fn antigravity_keeps_its_own_notes_and_the_record_says_it_was_let() {
    let session = Session::new(Program::Antigravity).await;
    let notes = session
        .folder
        .path()
        .join("home/.gemini/antigravity-cli/brain/conversation-1/plan.md");
    std::fs::create_dir_all(notes.parent().unwrap()).unwrap();
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [asks_leave_for(vec![(writing(&notes), true)])],
        )
        .await;
    assert!(ran.questions().is_empty());
    let actions = session.actions().await;
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["allowed"], true);
}

/// Nothing the person could answer would reach a program that has gone.
#[tokio::test]
async fn a_program_that_ends_while_a_question_is_open_ends_the_turn() {
    let session = Session::new(Program::Antigravity).await;
    let storage = Arc::clone(&session.storage);
    let ran = session
        .run(
            vec![user("Go.")],
            "Go.",
            [part(move |mut stage: Stage| async move {
                antigravity_opens(&mut stage).await;
                stage
                    .say(json!({
                        "jsonrpc": "2.0", "method": "session/update", "params": { "update": {
                            "sessionUpdate": "usage_update",
                            "_meta": { "antigravity": { "turnUsage": {
                                "inputTokens": 40, "outputTokens": 7,
                            }}},
                        }},
                    }))
                    .await;
                stage
                    .say(json!({
                        "jsonrpc": "2.0", "id": "leave", "method": "session/request_permission",
                        "params": {
                            "options": [{ "optionId": "yes", "kind": "allow_once" }],
                            "toolCall": command("make"),
                        },
                    }))
                    .await;
                while storage.db.lock().await.approvals.is_empty() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })],
        )
        .await;
    assert_eq!(ran.questions(), ["shell"]);
    let turn = session.turn(ran.turn_id).await;
    assert!(matches!(turn.state, TurnState::Failed), "{:?}", turn.state);
    assert_eq!((turn.input_tokens, turn.output_tokens), (Some(40), Some(7)));
}

/// What a program was let do it may have done, though it never said so.
#[tokio::test]
async fn a_resumed_program_that_fails_once_let_act_is_not_asked_again() {
    let mut session = Session::new(Program::Antigravity).await;
    std::fs::remove_dir(session.workspace().join(".git")).unwrap();
    let first = vec![user("One?")];
    session
        .run(
            first.clone(),
            "One?",
            [part(|mut stage: Stage| async move {
                let (prompt, _) = antigravity_opens(&mut stage).await;
                antigravity_ends(&mut stage, &prompt, "One.").await;
            })],
        )
        .await;
    session.answers = vec![ApprovalDecisionValue::Approved];
    let mut second = first;
    second.extend([assistant("One."), user("Two?")]);
    let ran = session
        .run(
            second,
            "Two?",
            [part(|mut stage: Stage| async move {
                let (_, opening) = antigravity_opens(&mut stage).await;
                assert_eq!(opening["method"], "session/resume");
                assert!(leave_for(&mut stage, command("make")).await);
            })],
        )
        .await;
    assert!(matches!(ran.result, Err(AgentError::ProviderFailed(_))));
}

impl Session {
    /// A session whose turns cost a microcent a token.
    async fn priced(program: Program) -> Self {
        let session = Self::new(program).await;
        let mut config = session.state.active_config();
        for model in ["claude-a", "gemini-a"] {
            config.runtime.pricing.models.insert(
                model.into(),
                swage_config::ModelPricing {
                    input_price_per_mtok: 1_000_000,
                    output_price_per_mtok: 1_000_000,
                    ..Default::default()
                },
            );
        }
        session.state.replace_runtime(
            config,
            session.state.active_provider(),
            ToolDispatcher::allow_all(vec![]),
        );
        session
    }

    /// What is known of the turn's cost, and its total where that is all.
    async fn cost(&self, ran: &Ran) -> (Option<i64>, Option<i64>) {
        crate::completion_record::completion_records_written(Duration::from_secs(5)).await;
        let turn = self.turn(ran.turn_id).await;
        (turn.known_cost_microcents, turn.cost_microcents)
    }
}

/// How a program's work is cut short.
#[derive(Clone, Copy, Debug, PartialEq)]
enum CutShort {
    SaysItFailed,
    Dies,
    PersonStops,
}

impl CutShort {
    async fn end(self, stage: &mut Stage) {
        match self {
            Self::SaysItFailed => {
                stage
                    .say(json!({
                        "type": "result", "subtype": "error_during_execution",
                        "is_error": true, "result": "The program broke.",
                    }))
                    .await;
            }
            Self::Dies => {}
            // Still at work when the turn lets go of it.
            Self::PersonStops => {
                while stage.output.write_all(b"\n").await.is_ok() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        }
    }
}

/// A program cut short leaves the turn charged for what it had told of its
/// calls, as a part of a cost not known whole: what it did not get to tell
/// is missing from it. Claude Code tells a call's prompt as the call starts
/// and its reply as it ends, so a call cut off in between counts for what
/// was told by then.
#[tokio::test]
async fn a_program_cut_short_leaves_the_turn_what_it_told_of_its_calls() {
    for cut in [
        CutShort::SaysItFailed,
        CutShort::Dies,
        CutShort::PersonStops,
    ] {
        // A finished call read 240 tokens and wrote 5; one cut off had told
        // of the 240 and the first it wrote.
        for (finished, begun, known) in [(2, false, 490), (0, true, 241), (1, true, 486)] {
            let mut session = Session::priced(Program::ClaudeCode).await;
            session.stops_once_shown = (cut == CutShort::PersonStops).then_some("The last.");
            let ran = session
                .run(
                    vec![user("Go.")],
                    "Go.",
                    [part(move |mut stage: Stage| async move {
                        stage.claude_prompt().await;
                        stage.say(claude_opens("conversation-1")).await;
                        for call in 0..finished {
                            let last = !begun && call + 1 == finished;
                            let text = if last { "The last." } else { "One moment." };
                            claude_says(&mut stage, &format!("m{call}"), text).await;
                        }
                        if begun {
                            claude_begins(&mut stage, "cut", "The last.").await;
                        }
                        cut.end(&mut stage).await;
                    })],
                )
                .await;
            assert!(ran.result.is_err(), "{:?}", ran.result);
            assert_eq!(
                session.cost(&ran).await,
                (Some(known), None),
                "{cut:?} after {finished} finished calls, another begun: {begun}"
            );
            // A restart prices the turn from these.
            let kept = session
                .storage
                .db
                .lock()
                .await
                .prompt_cache_observations
                .clone();
            let kept: u32 = kept
                .iter()
                .map(|call| call.input_tokens.unwrap() + call.output_tokens.unwrap())
                .sum();
            assert_eq!(i64::from(kept), known);
        }
    }
}

/// A call that broke off and was made again is counted with the one that
/// took its place, and leaves a turn that completes without a total: how
/// much more the first took was never told.
#[tokio::test]
async fn a_call_the_program_made_again_counts_for_what_it_had_told() {
    for (broke_off, cost) in [(false, (Some(245), Some(245))), (true, (Some(486), None))] {
        let session = Session::priced(Program::ClaudeCode).await;
        let ran = session
            .run(
                vec![user("Go.")],
                "Go.",
                [part(move |mut stage: Stage| async move {
                    stage.claude_prompt().await;
                    stage.say(claude_opens("conversation-1")).await;
                    if broke_off {
                        claude_begins(&mut stage, "m1", "One mo").await;
                    }
                    claude_says(&mut stage, "m2", "Done.").await;
                    stage.say(claude_done()).await;
                })],
            )
            .await;
        assert!(ran.result.is_ok(), "{:?}", ran.result);
        assert_eq!(session.cost(&ran).await, cost, "broke off: {broke_off}");
    }
}

/// Antigravity counts its calls together as it goes, and what it had
/// counted is kept where its work is cut short.
#[tokio::test]
async fn antigravity_cut_short_leaves_the_turn_what_it_had_counted() {
    for cut in [
        CutShort::SaysItFailed,
        CutShort::Dies,
        CutShort::PersonStops,
    ] {
        let mut session = Session::priced(Program::Antigravity).await;
        session.stops_once_shown = (cut == CutShort::PersonStops).then_some("The last.");
        let ran = session
            .run(
                vec![user("Go.")],
                "Go.",
                [part(move |mut stage: Stage| async move {
                    let (prompt, _) = antigravity_opens(&mut stage).await;
                    for update in [
                        json!({ "sessionUpdate": "usage_update", "_meta": { "antigravity": {
                            "turnUsage": {
                                "inputTokens": 40, "cachedReadTokens": 60, "outputTokens": 7,
                            },
                        }}}),
                        json!({
                            "sessionUpdate": "agent_message_chunk", "messageId": "m1",
                            "content": { "type": "text", "text": "The last." },
                        }),
                    ] {
                        stage
                            .say(json!({
                                "jsonrpc": "2.0", "method": "session/update",
                                "params": { "update": update },
                            }))
                            .await;
                    }
                    if cut == CutShort::SaysItFailed {
                        stage
                            .say(json!({
                                "jsonrpc": "2.0", "id": prompt["id"],
                                "error": { "code": -32000, "message": "The program broke." },
                            }))
                            .await;
                    } else {
                        cut.end(&mut stage).await;
                    }
                })],
            )
            .await;
        assert!(ran.result.is_err(), "{:?}", ran.result);
        assert_eq!(session.cost(&ran).await, (Some(107), None), "{cut:?}");
    }
}

#[tokio::test]
async fn discovery_calls_over_the_program_link_keep_the_targets_questions_and_denials() {
    let mut session = Session::new(Program::ClaudeCode).await;
    session.discover = true;
    session.answers = vec![
        ApprovalDecisionValue::Rejected,
        ApprovalDecisionValue::Approved,
    ];
    let ran = session
        .run(
            vec![user("Write a file.")],
            "Write a file.",
            [part(|mut stage: Stage| async move {
                stage.claude_prompt().await;
                stage.say(claude_opens("with-discovery")).await;
                let config: Value =
                    serde_json::from_str(&stage.argument_file("--mcp-config")).unwrap();
                let server = &config["mcpServers"]["session"];
                let url = server["url"].as_str().unwrap();
                let key = server["headers"]["Authorization"].as_str().unwrap();
                for (arguments, failed) in [
                    (json!({}), true),
                    (json!({"tool":"file_read","arguments":{"path":"a"}}), true),
                    (
                        json!({"tool":"file_write","arguments":{"path":"a","content":"a"}}),
                        true,
                    ),
                    (
                        json!({"tool":"file_write","arguments":{"path":"b","content":"b"}}),
                        false,
                    ),
                ] {
                    let reply = over_the_link(
                        url,
                        key,
                        "tools/call",
                        json!({"name":"tool_call","arguments":arguments}),
                    )
                    .await;
                    assert_eq!(reply["isError"], failed, "{reply}");
                }
                claude_says(&mut stage, "m1", "Done.").await;
                stage.say(claude_done()).await;
            })],
        )
        .await;
    assert_eq!(ran.reply(), "Done.");
    assert_eq!(ran.questions(), ["file_write", "file_write"]);
    let calls = session
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(
        calls
            .iter()
            .map(|call| call.tool.as_str())
            .collect::<Vec<_>>(),
        ["tool_call", "file_read", "file_write", "file_write"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn installed_program_board_read_counts_as_delivered() {
    use swage_protocol::client::workflow::board::{
        AddressedTurns, BoardDeliveryState, BoardDestination, BoardDirectory, BoardMember,
        BoardPostRequest, BoardRole,
    };
    use swage_storage::{
        ContextSnapshotStore, NewBoardPost, NewSession, NewThread, NewTurn,
        NewWorkflowJournalIntent, SessionOrigin, SessionStore, SqliteStorage, ThreadStore,
        TopicStore, TurnState, TurnStore, WorkflowStore,
    };

    let sqlite = SqliteStorage::in_memory().unwrap();
    let topic = sqlite.general_scope().await.unwrap();
    let run = sqlite
        .create_workflow_run(swage_storage::fixtures::new_workflow_run(topic.id))
        .await
        .unwrap();
    let worker_entry = sqlite
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 1,
            kind: "worker".into(),
            args_hash: "open".into(),
            request: json!({"action": "open"}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    let call_entry = sqlite
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 2,
            kind: "agent_call".into(),
            args_hash: "call".into(),
            request: json!({"worker": worker_entry.id}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    let board_entry = sqlite
        .create_workflow_journal_intent(NewWorkflowJournalIntent {
            run_id: run.id,
            seq: 3,
            kind: "board".into(),
            args_hash: "board".into(),
            request: json!({"action": "open"}),
            effect_kind: None,
            idempotency_key: None,
            target_kind: None,
        })
        .await
        .unwrap();
    let operator_id = Uuid::new_v4();
    let writer_member_id = Uuid::new_v4();
    sqlite
        .open_workflow_board(
            board_entry.id,
            BoardDirectory {
                run_id: run.id,
                addressed_turns: AddressedTurns::NextTurn,
                members: vec![
                    BoardMember {
                        id: operator_id,
                        address: "operator".into(),
                        responsibility: "Person".into(),
                        role: BoardRole::Operator,
                        available: true,
                        cannot_post: false,
                    },
                    BoardMember {
                        id: writer_member_id,
                        address: "writer".into(),
                        responsibility: "Draft".into(),
                        role: BoardRole::Worker {
                            worker_id: worker_entry.id,
                        },
                        available: true,
                        cannot_post: false,
                    },
                ],
            },
        )
        .await
        .unwrap();
    let receipt = sqlite
        .send_board_post(
            NewBoardPost {
                run_id: run.id,
                journal_entry_id: None,
                author_id: operator_id,
                source: swage_protocol::client::workflow::WorkflowRunEventSource {
                    surface: "operator".into(),
                    session_id: None,
                    turn_id: None,
                    agent_id: None,
                    agent_display_name: None,
                },
                request: BoardPostRequest {
                    request_id: Uuid::new_v4(),
                    destination: BoardDestination::Open {
                        title: "Margins".into(),
                    },
                    body: "Use wide gutters.".into(),
                    addressed: vec![],
                    reply_to: None,
                    answers: None,
                },
            },
            vec!["writer".into()],
        )
        .await
        .unwrap()
        .unwrap()
        .receipt;
    let worker_session = sqlite
        .create_session(NewSession {
            topic_id: topic.id,
            agent_id: "gateway".into(),
            origin: SessionOrigin::WorkflowWorker { run_id: run.id },
            metadata: Some(json!({"agent_call_scope": call_entry.id})),
            active_workspace_attachment_id: None,
        })
        .await
        .unwrap();
    let thread = ThreadStore::create(
        &sqlite,
        NewThread {
            session_id: worker_session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let turn = sqlite
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("Continue".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();

    let inspect_payload = json!({
        "run_id": run.id,
        "discussion_id": receipt.post.id,
        "title": "Margins",
        "post": {
            "post_id": receipt.post.id,
            "seq": receipt.post.seq,
            "author": "operator",
            "body": "Use wide gutters.",
        }
    });
    let session = Session::new(Program::ClaudeCode).await;
    let payload_for_stage = inspect_payload.clone();
    let ran = session
        .run(
            vec![system("Be brief."), user("Continue.")],
            "Continue.",
            [part(move |mut stage: Stage| async move {
                stage.say(claude_opens("conv-board")).await;
                let config: Value =
                    serde_json::from_str(&stage.argument_file("--mcp-config")).unwrap();
                let server = &config["mcpServers"]["session"];
                let url = server["url"].as_str().unwrap();
                let key = server["headers"]["Authorization"].as_str().unwrap();
                let called = over_the_link(
                    url,
                    key,
                    "tools/call",
                    json!({
                        "name": "note",
                        "arguments": payload_for_stage,
                        "_meta": { "claudecode/toolUseId": "toolu_board" },
                    }),
                )
                .await;
                assert_eq!(called["isError"], false);
                claude_says(&mut stage, "m1", "Read the board post.").await;
                stage.say(claude_done()).await;
            })],
        )
        .await;

    let report = json!({ "provider_attempts": [ran.attempt()] });
    sqlite
        .store_snapshot(turn.id, &report.to_string())
        .await
        .unwrap();
    let board = sqlite.board_snapshot(run.id).await.unwrap();
    assert!(
        matches!(
            board.deliveries[0].delivery,
            BoardDeliveryState::Sent {
                notice_only: false,
                ..
            }
        ),
        "a board read served to an installed program must mark the post delivered in full, got {:?}",
        board.deliveries[0].delivery
    );
}

mod steering;
