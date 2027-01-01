//! Codex turns run against an App Server a test scripts, frame by frame.

mod costs;
mod sign_in;
mod steering;

use std::path::Path;

use swage_agent::approval::{AnswerScope, ApprovalDecisionValue};
use swage_agent::model_call::{ModelCallSteps, ModelReply, ReplyCalls};
use swage_agent::{AgentConfig, AgentEvent, OutboundMessage, ProviderRoundOutcome};
use swage_core::{ChatMessage, Effort, EffortControl, ResolvedEffort, Role, ToolCall};
use swage_protocol::client::context::{ProviderAttemptOutcome, ProviderAttemptRecord};
use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};
use swage_protocol::client::runtime_settings::CachedInput;
use swage_protocol::client::turn::TurnServingModel;
use swage_storage::model::{ProgramConversation, ThreadState, TurnState};
use swage_storage::store::{AuditStore, Storage, ToolCallStore};
use swage_storage::{NewTurn, SessionStore, ThreadStore, TurnStore};
use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};
use swage_tool::session_policy::{SessionPolicy, TurnAttendance, TurnCallPolicy};
use swage_tool::tool::Tool;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::super::program::Program;
use super::super::tests::{announce_cost, attempts};
use super::super::{ATTEMPT_ROUTE, run_turn};
use super::*;
use crate::test_support::{ASKS_BEFORE_CHANGES, NamedTool};
use swage_protocol::client::conversation::{ToolCompletion, ToolOutcome};
use swage_tool::dispatch::ToolDispatcher;

mod asking_for_more;

fn permissions(allow: &[&str], approval: &[&str]) -> PermissionConfig {
    PermissionConfig {
        allow: allow.iter().map(|value| (*value).to_string()).collect(),
        deny: Vec::new(),
        bundles: Default::default(),
        require_approval: approval
            .iter()
            .map(|value| RequireApprovalEntry {
                tool_name: (*value).to_string(),
                timeout_secs: None,
                timeout_policy: None,
            })
            .collect(),
        ..Default::default()
    }
}

/// A session's tools that stand for what Codex does itself.
fn own_action_tools() -> [Arc<dyn Tool>; 3] {
    ["shell", "file_edit", "file_write"].map(|name| Arc::new(NamedTool::new(name)) as Arc<dyn Tool>)
}

/// A dispatcher over `tools` with the grants given, for a session that
/// runs as `choice` says, asks for the sandbox and has it.
fn dispatcher_for(
    tools: impl IntoIterator<Item = Arc<dyn Tool>>,
    permissions: PermissionConfig,
    choice: impl Into<PermissionChoice>,
    attendance: TurnAttendance,
) -> ToolDispatcher {
    let choice = choice.into();
    ToolDispatcher::new(
        Arc::clone(ToolDispatcher::allow_all(tools).registry()),
        permissions,
        Arc::new(swage_tool::rate_limit::RateLimiter::new()),
        swage_tool::rate_limit::RateLimitConfig::default(),
        Arc::new(swage_safety::LeakDetector::default()),
        false,
    )
    .with_call_policy(TurnCallPolicy {
        session: SessionPolicy {
            preset: choice.preset,
            ask_before_changes: choice.ask_before_changes,
            sandbox_enabled: true,
            skip_questions: false,
            allow_unanswered_unattended: false,
        },
        attendance,
        sandboxed: true,
    })
}

fn workspace_config() -> AgentConfig {
    AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()])
}

/// What the commands of a session working in `/work` may reach.
fn workspace_reach() -> swage_sandbox::SandboxConfig {
    swage_sandbox::SandboxConfig::builder()
        .working_directory("/work")
        .write_path("/work")
        .build()
        .unwrap()
}

/// What the record grants, and what it grants once the person has been
/// asked something.
struct Granted {
    reach: swage_sandbox::SandboxConfig,
    once_asked: Option<swage_sandbox::SandboxConfig>,
    /// How long the record takes to say what it grants by then, the first
    /// time it is asked.
    takes_once_asked: std::time::Duration,
    has_said: std::sync::atomic::AtomicBool,
    asked: Arc<std::sync::atomic::AtomicBool>,
    /// What stays shut once a folder around it is open.
    shut_inside: Vec<std::path::PathBuf>,
    /// What the turn takes is added to either.
    access: crate::turn::TurnAccess,
}

#[async_trait::async_trait]
impl crate::turn::GrantedReach for Granted {
    async fn reach(&self) -> Result<swage_sandbox::SandboxConfig, swage_core::SandboxError> {
        let asked = self.asked.load(std::sync::atomic::Ordering::SeqCst);
        if asked
            && !self
                .has_said
                .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            tokio::time::sleep(self.takes_once_asked).await;
        }
        let once_asked = self.once_asked.as_ref().filter(|_| asked);
        let mut reach = once_asked.unwrap_or(&self.reach).clone();
        let taken = self.access.taken_folders().into_iter();
        reach.write_paths.extend(taken.map(|(folder, _)| folder));
        let opened = reach.write_paths.clone();
        let shut = self.shut_inside.iter();
        reach.read_only_paths.extend(
            shut.filter(|place| opened.iter().any(|folder| place.starts_with(folder)))
                .cloned(),
        );
        Ok(reach)
    }

    fn access(&self) -> &crate::turn::TurnAccess {
        &self.access
    }
}

/// A turn run against a scripted App Server.
struct Scripted {
    scenario: Value,
    dispatcher: ToolDispatcher,
    config: AgentConfig,
    reach: swage_sandbox::SandboxConfig,
    reach_once_asked: Option<swage_sandbox::SandboxConfig>,
    reach_takes_once_asked: std::time::Duration,
    shut_inside: Vec<std::path::PathBuf>,
    effort: Option<ResolvedEffort>,
    /// Whether the person has let the session write in its folders for good,
    /// so that only its asking before changes shuts them.
    has_its_folders: bool,
    /// Whether they take that back once a question is open.
    loses_them_at_a_question: bool,
    /// The kind of audit event that cannot be written.
    fail_audit_writes_of: Option<&'static str>,
    cancellation: CancellationToken,
    model_call_steps: Option<Arc<dyn ModelCallSteps>>,
    step_failures: Option<Arc<crate::turn_graph::steps::StepFailurePolicy>>,
    /// What the turn's work came with.
    limits: crate::turn::Limits,
    /// What the person answers each question with, in turn. A question
    /// past the last is left open.
    answers: Vec<(ApprovalDecisionValue, AnswerScope)>,
    /// Stop the turn once a question is open that nobody answers.
    stops_at_an_open_question: bool,
    /// Stop the turn this long after it began.
    stops_after: Option<std::time::Duration>,
    /// The person's own Stop is accepted this long after the turn began.
    person_stops_after: Option<std::time::Duration>,
    /// Whether it is the gateway shutting down that stops it: it settles how
    /// the turn ends, and stops it before it has said why.
    shuts_down: bool,
    /// Whether neither the reply nor why the turn failed can be written.
    refuses_writes: bool,
    /// Say that the record's grants changed when a question opens, before
    /// it is answered.
    grants_change_at_a_question: bool,
    /// A tool the person puts on the list of what waits for their yes, and
    /// when.
    lists: Option<(&'static str, Listed)>,
    /// What the turn is given of the conversation.
    context: Vec<ChatMessage>,
    /// The Codex thread that served the turn before this one, and how it was
    /// opened.
    kept_thread: Option<(String, String)>,
    /// What Codex answered as it started that thread.
    started_with: Value,
    /// Whether the app server serving the turn is the one that started the
    /// kept thread.
    same_server: bool,
    /// The program the turn has to start, in place of a server already
    /// running.
    starts: Option<std::path::PathBuf>,
    /// What the turn's models cost.
    price: Option<swage_config::ModelPricing>,
    /// Swage is gone this long after the turn began, whatever is going on,
    /// and what it had yet to write is not written.
    gone_after: Option<std::time::Duration>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Listed {
    /// After the turn read its settings, and before Codex starts on it.
    BeforeCodexStarts,
    /// Once Codex has said something in it.
    WhileCodexWorks,
}

/// The person has `tool` wait for their yes from now on, everywhere.
async fn put_on_the_list(state: &AppState, tool: &str) {
    crate::turn::access::listed::put_on_the_list(
        state,
        &swage_protocol::client::security_settings::SettingsScope::Install,
        Vec::new(),
        vec![tool.to_owned()],
        "operator_http",
    )
    .await
    .unwrap_or_else(|_| panic!("{tool} is listed"));
}

struct Ran<S = crate::test_support::MockStorage> {
    result: Result<OutboundMessage, AgentError>,
    frames: Vec<Value>,
    storage: Arc<S>,
    events: Vec<AgentEvent>,
    turn_id: Uuid,
    state: AppState,
    /// What holds the session for the turn.
    owner: crate::turn::ownership::OwnedTurn,
}

impl Ran {
    async fn turn(&self) -> swage_storage::Turn {
        self.storage.db.lock().await.turns[&self.turn_id].clone()
    }

    /// What the record holds of `kind`, oldest first.
    async fn recorded(&self, kind: &str) -> Vec<Value> {
        self.storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == kind)
            .map(|event| event.metadata)
            .collect()
    }

    /// The last each request handed to Codex is known to have come to.
    fn attempts(&self) -> Vec<ProviderAttemptRecord> {
        attempts(&self.events)
    }

    fn questions(&self) -> Vec<(String, Value)> {
        self.events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ApprovalRequired {
                    tool_name,
                    tool_arguments,
                    ..
                } => Some((
                    tool_name.clone().unwrap_or_default(),
                    tool_arguments.clone().unwrap_or_default(),
                )),
                _ => None,
            })
            .collect()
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
}

impl Scripted {
    fn new(scenario: Value) -> Self {
        Self {
            scenario,
            dispatcher: ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            config: workspace_config(),
            reach: workspace_reach(),
            reach_once_asked: None,
            reach_takes_once_asked: std::time::Duration::ZERO,
            shut_inside: Vec::new(),
            effort: None,
            has_its_folders: false,
            loses_them_at_a_question: false,
            fail_audit_writes_of: None,
            cancellation: CancellationToken::new(),
            model_call_steps: None,
            step_failures: None,
            limits: crate::turn::Limits::NONE,
            answers: Vec::new(),
            stops_at_an_open_question: false,
            stops_after: None,
            person_stops_after: None,
            shuts_down: false,
            refuses_writes: false,
            grants_change_at_a_question: false,
            lists: None,
            context: Vec::new(),
            kept_thread: None,
            started_with: Value::Null,
            same_server: true,
            starts: None,
            price: None,
            gone_after: None,
        }
    }

    async fn run(self) -> Ran {
        let storage = Arc::new(crate::test_support::MockStorage::new());
        if let Some(kind) = self.fail_audit_writes_of {
            storage.fail_audit_writes_of(kind);
        }
        if self.refuses_writes {
            storage.fail_next_response_write();
            storage.fail_failure_message_writes();
        }
        self.run_on(storage, None).await
    }

    async fn run_on<S: Storage + swage_storage::store::TopicStore + 'static>(
        self,
        storage: Arc<S>,
        inputs: Option<Arc<dyn swage_agent::request_input::RequestInputs>>,
    ) -> Ran<S> {
        let (mut state, session_id) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            Arc::clone(&storage),
            None,
        )
        .await;
        if let Some(price) = self.price {
            let mut config = state.active_config();
            for model in ["fake-codex", "fallback"] {
                let models = &mut config.runtime.pricing.models;
                models.insert(model.into(), price.clone());
            }
            let provider = state.active_provider();
            state.replace_runtime(config, provider, ToolDispatcher::allow_all(vec![]));
        }
        let thread = state
            .storage
            .list_by_session(session_id)
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let new_turn = |turn_state| {
            state.storage.create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".to_string(),
                state: turn_state,
                user_input: Some("scripted turn".to_string()),
                parent_turn_id: None,
            })
        };
        let started = self.kept_thread.as_ref().map(|(id, _)| id.clone());
        if let Some((codex_thread, setup)) = self.kept_thread {
            let before = new_turn(TurnState::Completed).await.unwrap();
            let kept = ProgramConversation {
                id: codex_thread,
                setup,
                last_turn_id: before.id,
                said_before: String::new(),
            };
            state
                .storage
                .set_program_conversation(thread.id, Some(&kept))
                .await
                .unwrap();
        }
        let turn = new_turn(TurnState::Pending).await.unwrap();
        if self.has_its_folders {
            for folder in &self.config.allowed_paths {
                let yes = swage_protocol::client::question::RememberedAnswer {
                    subject: swage_protocol::client::question::QuestionSubject::Location {
                        path: folder.display().to_string(),
                        access: swage_protocol::client::question::LocationAccess::Write,
                    },
                    remembered_for: swage_protocol::client::question::RememberedFor::Everywhere,
                    leaves_out: Vec::new(),
                };
                state.storage.remember_answer(yes, None).await.unwrap();
            }
        }
        let claim = state.turn_ownership.session(session_id).claim().await;
        let owner = claim
            .expect("nothing else holds the session")
            .start(turn.id, self.cancellation.clone());
        let (client_side, server_side) = tokio::io::duplex(64 * 1024);
        let (client_read, client_write) = tokio::io::split(client_side);
        let (server_read, server_write) = tokio::io::split(server_side);
        let client =
            AppServerClient::new(client_write, client_read, std::time::Duration::from_secs(2));
        if let Some(codex_thread) = started.filter(|_| self.same_server) {
            client.note_started(&codex_thread, self.started_with);
        }
        state.replace_tool_dispatcher(ToolDispatcher::allow_all(own_action_tools()));
        state.codex_supervisor = swage_codex::AppServerSupervisor::with_client(
            swage_codex::AppServerConfig::codex("/tmp/swage-codex-scenario".into()),
            client,
        );
        if let Some(program) = self.starts {
            let provider = swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::Codex,
                command: Some(program.to_str().unwrap().to_owned()),
                state_dir: Some(program.with_file_name("home")),
                ..Default::default()
            };
            let mut config = state.runtime_config.write().unwrap();
            config.providers.entries.insert("codex".into(), provider);
            drop(config);
            let wanted = codex_app_server(&state.active_config(), &state.config_root);
            state.codex_supervisor = swage_codex::AppServerSupervisor::new(
                wanted,
                state.storage.registered_secret_values(),
            );
        }
        let scenario = self.scenario;
        let mut server = tokio::spawn(async move {
            swage_codex::fake::run_scenario(
                &scenario,
                tokio::io::BufReader::new(server_read),
                server_write,
            )
            .await
        });
        let (event_tx, mut events) = mpsc::unbounded_channel();
        let failure_wording = crate::turn::TurnFailureWording::new("fake-codex", None);
        let access = crate::turn::TurnAccess::of_test_turn(&state, &self.config).under(self.limits);
        if let Some((tool, Listed::BeforeCodexStarts)) = self.lists {
            Box::pin(put_on_the_list(&state, tool)).await;
        }
        let mut lists = (self.lists)
            .filter(|(_, when)| *when == Listed::WhileCodexWorks)
            .map(|(tool, _)| tool);
        let mut agent = swage_agent::AgentBuilder::new()
            .config(self.config)
            .provider(Arc::new(swage_provider::UnsupportedLlmProvider::new(
                "Codex runs the model",
            )))
            .storage(state.storage.clone())
            .tool_dispatcher(self.dispatcher)
            .approval_registrar(crate::turn::build_approval_registrar(
                state.approval_channels.clone(),
            ))
            .interruption(Arc::clone(&state.turn_interruption));
        if let Some(inputs) = inputs {
            agent = agent.request_inputs(inputs);
        }
        if let Some(policy) = &self.step_failures {
            agent = agent.required_step_failure(policy.stop_reason());
        }
        let asked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let request = ProgramTurn {
            turn: HostedTurn::new(
                agent.build().expect("the turn's agent"),
                swage_agent::context::TurnExecutionContext {
                    session_id,
                    thread_id: thread.id,
                    turn_id: turn.id,
                    topic_id: None,
                },
                self.context,
                event_tx,
                self.cancellation.clone(),
            ),
            reach: Some(Arc::new(Granted {
                reach: self.reach,
                once_asked: self.reach_once_asked,
                takes_once_asked: self.reach_takes_once_asked,
                has_said: Default::default(),
                shut_inside: self.shut_inside,
                asked: Arc::clone(&asked),
                access,
            })),
            program: Program::Codex,
            command: "codex".to_owned(),
            launcher: state.installed_programs.clone(),
            on_own_setup: false,
            model: "fake-codex".to_string(),
            provider_id: "test-codex".to_owned(),
            effort: self.effort,
            user_message: "scripted turn".to_string(),
            model_call_steps: self.model_call_steps,
            step_failures: self.step_failures,
            failure_wording,
        };
        // As the turn's coordinator does before it hands the turn over.
        let costs = TurnCosts::watch(&state, turn.id);
        crate::completion_record::turn_cost::reply_unrecorded(turn.id);
        let person_state = state.clone();
        let mut answers = self.answers.into_iter();
        let stops = self.stops_at_an_open_question;
        let stop = {
            let (state, cancellation) = (state.clone(), self.cancellation.clone());
            let (shuts_down, turn_id) = (self.shuts_down, turn.id);
            async move || {
                if shuts_down {
                    let session = state.turn_ownership.session(session_id);
                    session.conclude(turn_id, TurnState::Interrupted).await;
                    state.turn_endings_sealed.cancel();
                }
                cancellation.cancel();
            }
        };
        if let Some(after) = self.stops_after {
            let stop = stop.clone();
            tokio::spawn(async move {
                tokio::time::sleep(after).await;
                stop().await;
            });
        }
        if let Some(after) = self.person_stops_after {
            let session = state.turn_ownership.session(session_id);
            tokio::spawn(async move {
                tokio::time::sleep(after).await;
                let stopped = session.stop("Stopped".into(), async |_| {}).await;
                assert!(stopped.is_some(), "the Stop is accepted");
            });
        }
        let grants_change = self.grants_change_at_a_question;
        let loses_its_folders = self.loses_them_at_a_question;
        let person = tokio::spawn(async move {
            let mut seen = Vec::new();
            while let Some(event) = events.recv().await {
                if matches!(event, AgentEvent::Token { .. })
                    && let Some(tool) = lists.take()
                {
                    Box::pin(put_on_the_list(&person_state, tool)).await;
                }
                announce_cost(&person_state, &seen, &event).await;
                if let AgentEvent::ApprovalRequired { approval_id, .. } = &event {
                    asked.store(true, std::sync::atomic::Ordering::SeqCst);
                    if loses_its_folders {
                        let storage = &person_state.storage;
                        for kept in storage.every_remembered_answer().await.unwrap() {
                            storage
                                .forget_answer(kept.id, "operator_http", None)
                                .await
                                .unwrap();
                        }
                    }
                    if grants_change {
                        person_state.sandbox_grants.changed();
                    }
                    if let Some((decision, scope)) = answers.next() {
                        let approval = person_state
                            .storage
                            .get_approval(*approval_id)
                            .await
                            .unwrap()
                            .expect("the question is recorded before it is asked");
                        crate::approval_scope::decide_approval(
                            &person_state,
                            &approval,
                            swage_agent::ApprovalDecision {
                                alternative: None,
                                decision,
                                scope,
                                reason: None,
                            },
                        )
                        .await
                        .unwrap_or_else(|_| panic!("the answer is taken"));
                    } else if stops {
                        stop().await;
                    }
                }
                seen.push(event);
            }
            seen
        });
        let running = Box::pin(run_turn(state.clone(), request));
        if let Some(after) = self.gone_after {
            let ended = tokio::time::timeout(after, running).await;
            assert!(ended.is_err(), "the turn was over by then: {ended:?}");
            std::mem::forget(costs);
            server.abort();
            return Ran {
                result: Err(AgentError::Cancelled),
                frames: Vec::new(),
                storage,
                events: person.await.expect("the person's side"),
                turn_id: turn.id,
                state,
                owner,
            };
        }
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), running)
            .await
            .expect("scripted turn timed out");
        drop(costs);
        let frames =
            match tokio::time::timeout(std::time::Duration::from_millis(100), &mut server).await {
                Ok(server) => server
                    .expect("scenario task panicked")
                    .expect("scenario mismatch"),
                Err(_elapsed) if result.is_ok() => {
                    server.abort();
                    Vec::new()
                }
                Err(elapsed) => {
                    panic!("scenario server did not finish ({elapsed}); turn result: {result:?}")
                }
            };
        Ran {
            result,
            frames,
            storage,
            events: person.await.expect("the person's side"),
            turn_id: turn.id,
            state,
            owner,
        }
    }
}

async fn run_scripted_turn(
    scenario: Value,
    dispatcher: ToolDispatcher,
) -> (
    Result<OutboundMessage, AgentError>,
    Vec<Value>,
    Arc<crate::test_support::MockStorage>,
    Vec<AgentEvent>,
) {
    run_scripted_turn_inner(
        scenario,
        dispatcher,
        None,
        workspace_config(),
        CancellationToken::new(),
        None,
        None,
    )
    .await
}

async fn run_scripted_turn_inner(
    scenario: Value,
    dispatcher: ToolDispatcher,
    effort: Option<ResolvedEffort>,
    config: AgentConfig,
    cancellation: CancellationToken,
    model_call_steps: Option<Arc<dyn ModelCallSteps>>,
    step_failures: Option<Arc<crate::turn_graph::steps::StepFailurePolicy>>,
) -> (
    Result<OutboundMessage, AgentError>,
    Vec<Value>,
    Arc<crate::test_support::MockStorage>,
    Vec<AgentEvent>,
) {
    let scripted = Scripted {
        dispatcher,
        config,
        effort,
        cancellation,
        model_call_steps,
        step_failures,
        ..Scripted::new(scenario)
    };
    let Ran {
        result,
        frames,
        storage,
        events,
        ..
    } = Box::pin(scripted.run()).await;
    (result, frames, storage, events)
}

async fn run_scripted_turn_with_effort(
    scenario: Value,
    dispatcher: ToolDispatcher,
    effort: Option<ResolvedEffort>,
) -> (
    Result<OutboundMessage, AgentError>,
    Vec<Value>,
    Arc<crate::test_support::MockStorage>,
    Vec<AgentEvent>,
) {
    run_scripted_turn_inner(
        scenario,
        dispatcher,
        effort,
        workspace_config(),
        CancellationToken::new(),
        None,
        None,
    )
    .await
}

async fn run_scripted_turn_with_config(
    scenario: Value,
    dispatcher: ToolDispatcher,
    config: AgentConfig,
) -> (
    Result<OutboundMessage, AgentError>,
    Vec<Value>,
    Arc<crate::test_support::MockStorage>,
    Vec<AgentEvent>,
) {
    run_scripted_turn_inner(
        scenario,
        dispatcher,
        None,
        config,
        CancellationToken::new(),
        None,
        None,
    )
    .await
}

async fn run_scripted_turn_with_schema(
    scenario: Value,
    schema: Value,
) -> Result<OutboundMessage, AgentError> {
    Box::pin(run_scripted_turn_with_config(
        scenario,
        ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
        workspace_config().with_output_schema(schema, 0),
    ))
    .await
    .0
}

/// Each request the turn handed Codex.
fn prepared(events: &[AgentEvent]) -> Vec<Value> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ProviderRequestPrepared { request, .. } => Some(request.clone()),
            _ => None,
        })
        .collect()
}

fn successful_turn_notifications() -> Vec<Value> {
    vec![
        json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"done"}}),
        json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"completed","error":null}}}),
    ]
}

#[tokio::test]
async fn a_call_is_credited_to_the_model_codex_sent_it_on_to_once_that_answers() {
    let mut turn = vec![
        json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}}),
        json!({"jsonrpc":"2.0","method":"model/rerouted","params":{
            "threadId":"fake-thread","turnId":"other-turn","toModel":"wrong-turn"
        }}),
        json!({"jsonrpc":"2.0","method":"model/rerouted","params":{
            "threadId":"fake-thread","turnId":"fake-turn","toModel":"never-answered"
        }}),
        json!({"jsonrpc":"2.0","method":"model/rerouted","params":{
            "threadId":"fake-thread","turnId":"fake-turn","toModel":"fake-codex"
        }}),
        json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"opening"}}),
        json!({"jsonrpc":"2.0","method":"model/rerouted","params":{
            "threadId":"fake-thread","turnId":"fake-turn","toModel":"fallback"
        }}),
    ];
    turn.extend(successful_turn_notifications());
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{
                "thread":{"id":"fake-thread"},"model":"original","modelProvider":"serving-backend"
            }}]
        },
        {"receive":{"method":"turn/start"},"send":turn}
    ]});
    let (result, _, _, events) = run_scripted_turn_inner(
        scenario,
        ToolDispatcher::allow_all(vec![]),
        None,
        AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
        CancellationToken::new(),
        None,
        None,
    )
    .await;
    result.unwrap();
    let models: Vec<_> = events
        .into_iter()
        .filter_map(|event| match event {
            AgentEvent::RuntimeModelServed { model, .. } => Some(model),
            _ => None,
        })
        .collect();
    assert_eq!(
        models,
        ["fake-codex", "fallback"].map(|model_id| TurnServingModel {
            model_id: model_id.into(),
            provider: "serving-backend".into(),
            provider_id: Some("test-codex".into()),
        })
    );
}

/// Rewrites each reply's text to a fixed answer and records what it saw.
struct RewriteReply {
    seen: std::sync::Mutex<Vec<(usize, ModelReply, ReplyCalls)>>,
}

#[async_trait::async_trait]
impl ModelCallSteps for RewriteReply {
    async fn before(&self, _round: usize, messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        messages
    }

    fn serves_after(&self) -> bool {
        true
    }

    async fn after(&self, round: usize, reply: ModelReply, calls: ReplyCalls) -> ModelReply {
        self.seen
            .lock()
            .unwrap()
            .push((round, reply.clone(), calls));
        ModelReply {
            text: "{\"answer\":\"edited\"}".into(),
            ..reply
        }
    }
}

/// Adds a note to the context and records each round it saw; serves
/// nothing after the call.
struct NoteContext {
    rounds: std::sync::Mutex<Vec<usize>>,
}

#[async_trait::async_trait]
impl ModelCallSteps for NoteContext {
    async fn before(&self, round: usize, mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        self.rounds.lock().unwrap().push(round);
        messages.push(ChatMessage::new(Role::System, "Keep to the brief."));
        messages
    }

    fn serves_after(&self) -> bool {
        false
    }

    async fn after(&self, _round: usize, reply: ModelReply, _calls: ReplyCalls) -> ModelReply {
        unreachable!("no step is served after the call: {reply:?}")
    }
}

#[tokio::test]
async fn a_step_before_the_model_call_edits_the_context_a_codex_thread_is_handed() {
    let mut turn =
        vec![json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}})];
    turn.extend(successful_turn_notifications());
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {"receive":{"method":"turn/start"},"send":turn}
    ]});
    let steps = Arc::new(NoteContext {
        rounds: std::sync::Mutex::new(Vec::new()),
    });
    let (result, _, _, events) = run_scripted_turn_inner(
        scenario,
        ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
        None,
        AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
        CancellationToken::new(),
        Some(steps.clone() as Arc<dyn ModelCallSteps>),
        None,
    )
    .await;
    assert_eq!(result.expect("the turn completes").response, "done");

    assert_eq!(*steps.rounds.lock().unwrap(), [1], "one visit, as round 1");
    let handed = prepared(&events);
    assert_eq!(handed.len(), 1);
    assert!(
        handed[0]["instructions"]
            .as_str()
            .unwrap()
            .contains("Keep to the brief."),
        "{handed:?}"
    );
    let tokens: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Token { content } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tokens,
        ["done"],
        "nothing is held without a step after the call"
    );
}

#[tokio::test]
async fn steps_after_the_model_call_edit_a_codex_round_before_it_is_checked_or_shown() {
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"not "}},
                {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"json"}},
                {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"completed","error":null}}}
            ]
        }
    ]});
    let steps = Arc::new(RewriteReply {
        seen: std::sync::Mutex::new(Vec::new()),
    });
    let (result, _, storage, events) = run_scripted_turn_inner(
        scenario,
        ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
        None,
        AgentConfig::new("gateway")
            .with_workspace("/work", vec!["/work".into()])
            .with_output_schema(
                json!({
                    "type": "object",
                    "properties": {"answer": {"type": "string"}},
                    "required": ["answer"]
                }),
                0,
            ),
        CancellationToken::new(),
        Some(steps.clone() as Arc<dyn ModelCallSteps>),
        None,
    )
    .await;
    let result = result.expect("the edited reply satisfies the schema");

    assert_eq!(result.response, "{\"answer\":\"edited\"}");
    assert_eq!(result.structured_output, Some(json!({"answer": "edited"})));
    let seen = steps.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, 1);
    assert_eq!(seen[0].1.text, "not json");
    assert_eq!(seen[0].2, ReplyCalls::Closed);
    let tokens: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Token { content } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        tokens,
        ["{\"answer\":\"edited\"}"],
        "the held round is sent once, as edited"
    );
    let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
    let threads = storage.list_by_session(sessions[0].id).await.unwrap();
    let turns = storage.list_turns_by_thread(threads[0].id).await.unwrap();
    assert_eq!(
        turns[0].assistant_response.as_deref(),
        Some("{\"answer\":\"edited\"}")
    );
}

#[tokio::test]
async fn codex_output_schema_uses_the_last_valid_json_value() {
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"Draft:\n```json\n{\"answer\":\"draft\"}\n```\nFinal: {\"answer\":\"done\"}"}},
                {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"completed","error":null}}}
            ]
        }
    ]});
    let result = Box::pin(run_scripted_turn_with_schema(
        scenario,
        json!({
            "type": "object",
            "properties": {"answer": {"type": "string"}},
            "required": ["answer"],
            "additionalProperties": false
        }),
    ))
    .await
    .expect("the final schema-valid Codex value should win");

    assert_eq!(result.structured_output, Some(json!({"answer": "done"})));
}

#[tokio::test]
async fn resolved_codex_levels_and_clamps_reach_the_turn_start_request() {
    for (requested, expected) in [
        (Effort::Low, "low"),
        (Effort::Medium, "medium"),
        (Effort::High, "high"),
        (Effort::Xhigh, "xhigh"),
        (Effort::Max, "xhigh"),
        (Effort::Off, "low"),
    ] {
        let resolved = swage_core::resolve_effort(
            requested,
            &swage_config::effort_control::codex_effort_capability("gpt-5.3-codex")
                .expect("documented Codex model"),
        );
        let notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start","params":{"effort":expected}},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    notifications[0].clone(),
                    notifications[1].clone()
                ]
            }
        ]});
        let result = run_scripted_turn_with_effort(
            scenario,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            Some(resolved),
        )
        .await
        .0;
        assert_eq!(
            result.expect("scripted Codex turn succeeds").response,
            "done"
        );
    }
}

#[tokio::test]
async fn codex_omits_non_named_resolved_controls() {
    for (control_name, control) in [
        ("omitted", EffortControl::Omitted),
        ("budget", EffortControl::Budget { tokens: 512 }),
        ("disabled", EffortControl::Disabled),
    ] {
        let notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    notifications[0].clone(),
                    notifications[1].clone()
                ]
            }
        ]});
        let resolved = ResolvedEffort {
            requested: Effort::Minimal,
            control,
            clamped_to: None,
            note: None,
            parameters: None,
        };
        let (result, _, _, events) = run_scripted_turn_with_effort(
            scenario,
            ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
            Some(resolved),
        )
        .await;
        assert_eq!(
            result.expect("scripted Codex turn succeeds").response,
            "done"
        );
        assert!(
            prepared(&events)[0]["effort"].is_null(),
            "Codex is told no level for a resolved {control_name} control"
        );
    }
}

#[tokio::test]
async fn scripted_malformed_frame_does_not_corrupt_the_turn_stream() {
    let notifications = successful_turn_notifications();
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"raw":"malformed frame"},
                notifications[0].clone(),
                notifications[1].clone()
            ]
        }
    ]});
    let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

    let (result, _, _, _) = run_scripted_turn(scenario, dispatcher).await;
    assert_eq!(
        result
            .expect("valid frames after malformed input win")
            .response,
        "done"
    );
}

#[tokio::test]
async fn incomplete_codex_usage_notifications_do_not_persist_known_usage() {
    for (case, usage_params) in [
        ("missing last", json!({})),
        (
            "partial last",
            json!({"tokenUsage":{"last":{"inputTokens":4}}}),
        ),
        (
            "unparseable last",
            json!({"tokenUsage":{"last":{"inputTokens":"four","outputTokens":2}}}),
        ),
        (
            "overflowing last",
            json!({"tokenUsage":{"last":{"inputTokens":4_294_967_296_u64,"outputTokens":2}}}),
        ),
    ] {
        let notifications = successful_turn_notifications();
        let scenario = json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    {"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":usage_params},
                    notifications[0].clone(),
                    notifications[1].clone()
                ]
            }
        ]});
        let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

        let (result, _, storage, _) = run_scripted_turn(scenario, dispatcher).await;
        result.unwrap_or_else(|error| panic!("{case} turn failed: {error}"));
        let db = storage.db.lock().await;
        let turn = db.turns.values().next().expect("scripted turn");
        assert_eq!(
            (turn.input_tokens, turn.output_tokens),
            (None, None),
            "{case} must remain unavailable instead of fabricating known usage"
        );
        // The call is still recorded, as saying nothing of its cache.
        let verdicts: Vec<_> = db
            .prompt_cache_observations
            .iter()
            .map(|observation| observation.verdict)
            .collect();
        assert_eq!(
            verdicts,
            [swage_protocol::hosting::PromptCacheVerdict::Unreported],
            "{case}"
        );
    }
}

/// A turn that answered without any usage notification made a model
/// call all the same, recorded as saying nothing of its cache.
#[tokio::test]
async fn a_codex_turn_without_usage_records_its_call_as_unreported() {
    let notifications = successful_turn_notifications();
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                notifications[0].clone(),
                notifications[1].clone()
            ]
        }
    ]});
    let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

    let (result, _, storage, _) = run_scripted_turn(scenario, dispatcher).await;
    let output = result.expect("the turn completes");
    let observations = storage.db.lock().await.prompt_cache_observations.clone();
    assert_eq!(observations.len(), 1);
    assert_eq!(
        observations[0].verdict,
        swage_protocol::hosting::PromptCacheVerdict::Unreported
    );
    assert_eq!(observations[0].input_tokens, None);
    assert_eq!(observations[0].turn_id, Some(output.turn_id));
}

/// A turn stopped before it was handed to Codex asks nothing of it.
#[tokio::test]
async fn a_turn_stopped_before_it_reaches_codex_asks_nothing_of_it() {
    let cancellation = CancellationToken::new();
    cancellation.cancel();
    let ran = Scripted {
        cancellation,
        ..Scripted::new(json!({"steps":[]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    assert!(ran.frames.is_empty(), "{:?}", ran.frames);
    assert_eq!(ran.turn().await.state, TurnState::Cancelled);
}

/// A Stop after the person was shown part of the reply keeps that part
/// with the cancelled ending.
#[tokio::test]
async fn a_stopped_codex_turn_keeps_the_reply_it_showed() {
    let scenario = json!({"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"half a reply"}}
            ]
        },
        {
            "receive":{"method":"turn/interrupt"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
        }
    ]});
    let cancellation = CancellationToken::new();
    let stopping = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        stopping.cancel();
    });
    let (result, _, storage, events) = run_scripted_turn_inner(
        scenario,
        ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
        None,
        AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
        cancellation,
        None,
        None,
    )
    .await;

    assert!(matches!(result, Err(AgentError::Cancelled)), "{result:?}");
    assert!(
        events.iter().any(
            |event| matches!(event, AgentEvent::Token { content } if content == "half a reply")
        )
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ProviderRoundSettled {
            round: 1,
            outcome: ProviderRoundOutcome::Interrupted,
            ..
        }
    )));
    let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
    let threads = storage.list_by_session(sessions[0].id).await.unwrap();
    let turn = storage.list_turns_by_thread(threads[0].id).await.unwrap()[0].clone();
    assert_eq!(turn.state, TurnState::Cancelled);
    assert_eq!(turn.assistant_response.as_deref(), Some("half a reply"));
    let messages = swage_storage::store::MessageStore::list_messages_by_thread(
        storage.as_ref(),
        threads[0].id,
    )
    .await
    .unwrap();
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Assistant && message.content == "half a reply"),
        "{messages:?}"
    );
    assert_eq!(threads[0].state, ThreadState::Idle);
}

#[tokio::test]
async fn scripted_schema_exhaustion_retries_to_the_configured_bound_and_fails_the_turn() {
    let invalid_turn = |turn_id: &str| {
        vec![
            json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":turn_id}}}),
            json!({"jsonrpc":"2.0","method":"item/reasoning/textDelta","params":{"delta":"reasoning"}}),
            json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"not json"}}),
            json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn_id,"status":"completed"}}}),
        ]
    };
    let scenario = json!({"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {"receive":{"method":"turn/start","params":{"input":[{"type":"text","text":"scripted turn"}]}},"send":invalid_turn("first")},
        {"receive":{"method":"turn/start","params":{"threadId":"fake-thread"}},"send":invalid_turn("second")}
    ]});
    let config = AgentConfig::new("gateway")
        .with_workspace("/work", vec!["/work".into()])
        .with_output_schema(json!({"type":"object","required":["result"]}), 1);
    let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

    let (result, _, storage, events) =
        Box::pin(run_scripted_turn_with_config(scenario, dispatcher, config)).await;

    assert!(matches!(
        result,
        Err(AgentError::OutputSchemaFailed { attempts: 2, .. })
    ));
    let handed = prepared(&events);
    assert_eq!(handed.len(), 2, "the first request and the one retry");
    let correction = handed[1]["prompt"].as_str().unwrap();
    assert!(
        correction.contains("the reply holds no JSON value"),
        "{correction}"
    );
    assert!(
        !correction.contains("scripted turn"),
        "asking again would repeat what was done: {correction}"
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::OutputSchemaRetry {
            attempt: 1,
            max_retries: 1,
            ..
        }
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::OutputSchemaFailed {
            attempts: 2,
            errors,
            ..
        } if errors.len() == 1
    )));
    let terminal = storage.terminal_writes();
    assert!(terminal.iter().any(|write| {
        write.state == TurnState::Failed
            && write
                .failure_message
                .as_deref()
                .is_some_and(|reason| reason.contains("the reply holds no JSON value"))
    }));
    let turns = storage.db.lock().await.turns.clone();
    let turn = turns
        .values()
        .next()
        .expect("schema-exhausted turn is retained");
    assert_eq!(turn.state, TurnState::Failed);
    assert_eq!(
        turn.assistant_response.as_deref(),
        Some("not jsonnot json"),
        "a turn that ends without an accepted reply keeps its attempts"
    );
    assert_eq!(turn.structured_output, None);
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                AgentEvent::ProviderReasoningCaptured { round, .. } => Some(*round),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![1, 2],
        "reasoning must remain attributed to the provider turn that emitted it"
    );
}

#[tokio::test]
async fn scripted_schema_retry_accumulates_usage_from_each_attempt() {
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start","params":{"input":[{"type":"text","text":"scripted turn"}]}},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"first"}}},
                {"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"inputTokens":10,"outputTokens":3}}}},
                {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"not json"}},
                {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"first","status":"completed"}}}
            ]
        },
        {
            "receive":{"method":"turn/start","params":{"threadId":"fake-thread"}},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"second"}}},
                {"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{"last":{"inputTokens":20,"cachedInputTokens":10,"outputTokens":4}}}},
                {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":r#"{"result":true}"#}},
                {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"second","status":"completed"}}}
            ]
        }
    ]});
    let config = AgentConfig::new("gateway")
        .with_workspace("/work", vec!["/work".into()])
        .with_output_schema(json!({"type":"object","required":["result"]}), 1);

    let (result, _, storage, _) = Box::pin(run_scripted_turn_with_config(
        scenario,
        ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new()),
        config,
    ))
    .await;

    let output = result.expect("a valid retry completes the turn");
    assert_eq!(output.response, r#"{"result":true}"#);
    assert_eq!(output.structured_output, Some(json!({"result": true})));
    assert_eq!((output.input_tokens, output.output_tokens), (30, 7));
    let turn = storage
        .db
        .lock()
        .await
        .turns
        .get(&output.turn_id)
        .cloned()
        .expect("completed turn is retained");
    assert_eq!((turn.input_tokens, turn.output_tokens), (Some(30), Some(7)));
    // Each model call's use of the prompt cache is recorded, from what
    // Codex reported of it.
    let observations = storage.db.lock().await.prompt_cache_observations.clone();
    let cache_use: Vec<_> = observations
        .iter()
        .map(|observation| {
            (
                observation.input_tokens,
                observation.cache_read_tokens,
                observation.verdict,
                observation.turn_id,
            )
        })
        .collect();
    assert_eq!(
        cache_use,
        [
            (
                Some(10),
                None,
                swage_protocol::hosting::PromptCacheVerdict::Unreported,
                Some(output.turn_id)
            ),
            (
                Some(20),
                Some(10),
                swage_protocol::hosting::PromptCacheVerdict::Served,
                Some(output.turn_id)
            ),
        ]
    );
}

#[tokio::test]
async fn scripted_mid_turn_server_death_fails_the_turn() {
    let scenario = json!({"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","method":"turn/started","params":{"turn":{"id":"fake-turn","status":"inProgress"}}}
            ],
            "close":true
        }
    ]});
    let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

    let (result, _, _, _) = run_scripted_turn(scenario, dispatcher).await;
    assert!(
        result
            .expect_err("child death must fail the turn")
            .to_string()
            .contains("it stopped before finishing")
    );
}

#[tokio::test]
async fn failed_turn_completion_is_cleaned_up_once() {
    let scenario = json!({"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"failed","error":{"message":"scripted failure"}}}}
            ]
        }
    ]});
    let dispatcher = ToolDispatcher::allow_all(Vec::<Arc<dyn Tool>>::new());

    let (result, _, storage, events) = run_scripted_turn(scenario, dispatcher).await;

    assert!(
        result
            .expect_err("failed completion must fail the turn")
            .to_string()
            .contains("scripted failure")
    );
    assert_eq!(
        storage.turn_state_write_calls(),
        2,
        "one processing write and one failed write must complete the lifecycle"
    );
    assert_eq!(
        storage.idle_thread_state_write_calls(),
        1,
        "a failed Codex turn must return its thread to idle exactly once"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentEvent::Error { .. }))
            .count(),
        1,
        "a failed Codex turn must emit exactly one error event"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::ProviderRoundSettled {
                round: 1,
                outcome: ProviderRoundOutcome::Failed { .. },
                ..
            }
        )),
        "a failed Codex completion must settle its turn request as failed"
    );
}

/// A tool that notes the call record its context names, and either
/// answers or runs until it is stopped.
struct RecordNotingTool {
    seen: Arc<std::sync::Mutex<Vec<Option<uuid::Uuid>>>>,
    hangs: bool,
}

#[async_trait::async_trait]
impl Tool for RecordNotingTool {
    fn name(&self) -> &str {
        "file_read"
    }

    fn description(&self) -> &str {
        "Test tool"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(
        &self,
        _: Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        self.seen.lock().unwrap().push(ctx.tool_call_record_id());
        if self.hangs {
            std::future::pending::<()>().await;
        }
        Ok(json!("read"))
    }
}

/// Two calls sharing a call id each run under their own record, which
/// their context names.
#[tokio::test]
async fn codex_calls_sharing_an_id_each_run_under_their_own_record() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let dispatcher = ToolDispatcher::allow_all([Arc::new(RecordNotingTool {
        seen: Arc::clone(&seen),
        hangs: false,
    }) as Arc<dyn Tool>]);
    let call = |id: &str| json!({"jsonrpc":"2.0","id":id,"method":"item/tool/call","params":{"tool":"file_read","callId":"same","arguments":{}}});
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                call("tool-1")
            ]
        },
        {"receive":{"id":"tool-1"},"send":[call("tool-2")]},
        {"receive":{"id":"tool-2"},"send":successful_turn_notifications()}
    ]});

    let (result, _, storage, _) = run_scripted_turn(scenario, dispatcher).await;
    result.expect("scripted tool turn succeeds");

    let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
    let threads = storage.list_by_session(sessions[0].id).await.unwrap();
    let turn = storage.list_turns_by_thread(threads[0].id).await.unwrap()[0].clone();
    let records: Vec<_> = storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .unwrap()
        .into_iter()
        .map(|call| Some(call.id))
        .collect();
    let seen = seen.lock().unwrap().clone();
    assert_eq!(records.len(), 2);
    assert_ne!(records[0], records[1]);
    assert_eq!(seen, records);
}

/// A Stop that cuts off a running call keeps the call's record, settled
/// with the turn's ending.
#[tokio::test]
async fn a_stopped_codex_turn_keeps_the_call_it_cut_off() {
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let dispatcher = ToolDispatcher::allow_all([Arc::new(RecordNotingTool {
        seen: Arc::clone(&seen),
        hangs: true,
    }) as Arc<dyn Tool>]);
    let scenario = json!({"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","id":"tool-1","method":"item/tool/call","params":{"tool":"file_read","callId":"call-1","arguments":{}}}
            ]
        },
        {
            "receive":{"method":"turn/interrupt"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
        }
    ]});
    let cancellation = CancellationToken::new();
    let stopping = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        stopping.cancel();
    });
    let (result, _, storage, _) = run_scripted_turn_inner(
        scenario,
        dispatcher,
        None,
        AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
        cancellation,
        None,
        None,
    )
    .await;

    assert!(matches!(result, Err(AgentError::Cancelled)), "{result:?}");
    assert_eq!(seen.lock().unwrap().len(), 1, "the call was running");
    let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
    let threads = storage.list_by_session(sessions[0].id).await.unwrap();
    let turn = storage.list_turns_by_thread(threads[0].id).await.unwrap()[0].clone();
    assert_eq!(turn.state, TurnState::Cancelled);
    let calls = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
}

#[tokio::test]
async fn scripted_tool_call_offers_dispatcher_definitions_and_returns_result() {
    let dispatcher =
        ToolDispatcher::allow_all([Arc::new(NamedTool::echoing("file_read")) as Arc<dyn Tool>]);
    let expected_tools = json!([{
        "type":"function",
        "name":"file_read",
        "description":"Test tool",
        "inputSchema":{"type":"object"}
    }]);
    let success_notifications = successful_turn_notifications();
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start","params":{"dynamicTools":expected_tools}},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","id":"tool-request","method":"item/tool/call","params":{"tool":"file_read","callId":"call-1","arguments":{"path":"probe.txt"}}}
            ]
        },
        {
            "receiveExact":true,
            "receive":{"jsonrpc":"2.0","id":"tool-request","result":{"success":true,"contentItems":[{"type":"inputText","text":"{\"path\":\"probe.txt\"}"}]}},
            "send":success_notifications
        }
    ]});

    let (result, _, _, _) = run_scripted_turn(scenario, dispatcher).await;
    let output = result.expect("scripted tool turn succeeds");
    assert_eq!(output.response, "done");
    assert_eq!(output.tool_calls_count, 1);
}

struct StopOnTool(Arc<crate::turn_graph::steps::StepFailurePolicy>);

#[async_trait::async_trait]
impl swage_tool::dispatch::ToolCallHook for StopOnTool {
    async fn before_dispatch(
        &self,
        _: &str,
        _: Value,
        _: &dyn swage_tool::context::ToolContext,
    ) -> swage_tool::dispatch::CallHookDecision {
        self.0.stop("The prerequisite for this call failed.".into());
        swage_tool::dispatch::CallHookDecision::Veto(None)
    }
}

#[tokio::test]
async fn step_failure_interrupts_a_codex_round_without_sending_the_fallback() {
    use swage_protocol::client::turn_graph::{
        StepFailureAction, StepFiller, StepPosition, TurnGraph, TurnSlot, TurnStep,
    };
    let call = json!({"jsonrpc":"2.0","id":"tool-request","method":"item/tool/call","params":{"tool":"file_read","callId":"call-1","arguments":{}}});
    for request in [call, command_request("command", "make")] {
        let mut graph = TurnGraph::shipped();
        let body = graph
            .steps
            .iter()
            .position(|step| step.slot == TurnSlot::ToolDispatch)
            .unwrap();
        graph.steps.insert(
            body,
            TurnStep {
                id: "prepare_call".into(),
                slot: TurnSlot::ToolDispatch,
                position: StepPosition::Before,
                filler: StepFiller::Plugin {
                    name: "prepare".into(),
                },
                placed_by: None,
            },
        );
        let policy = crate::turn_graph::steps::StepFailurePlan::validate(
            Arc::new(crate::turn_graph::ActiveGraph { revision: 1, graph }),
            [("prepare_call".into(), StepFailureAction::Stop)].into(),
        )
        .unwrap()
        .unwrap()
        .into_policy();
        let dispatcher = ToolDispatcher::allow_all(
            ["file_read", "shell"].map(|name| Arc::new(NamedTool::echoing(name)) as Arc<dyn Tool>),
        )
        .with_call_hook(Arc::new(StopOnTool(policy.clone())));
        let scenario = json!({"steps":[
            {
                "receive":{"method":"thread/start"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                    request
                ]
            },
            {
                "receive":{"method":"turn/interrupt","params":{"threadId":"fake-thread","turnId":"fake-turn"}},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
            }
        ]});
        let (result, _, storage, events) = run_scripted_turn_inner(
            scenario,
            dispatcher,
            None,
            AgentConfig::new("gateway").with_workspace("/work", vec!["/work".into()]),
            CancellationToken::new(),
            None,
            Some(policy),
        )
        .await;
        assert!(
            matches!(result, Err(AgentError::RequiredStepFailed(message)) if message == "The prerequisite for this call failed.")
        );
        let sessions = storage.list_sessions_by_agent_id("gateway").await.unwrap();
        let threads = storage.list_by_session(sessions[0].id).await.unwrap();
        let turns = storage.list_turns_by_thread(threads[0].id).await.unwrap();
        assert_eq!(turns[0].state, TurnState::Failed);
        assert_eq!(
            events.iter().any(
                |event| matches!(event, AgentEvent::ToolEnd { call_id, .. } if call_id == "call-1")
            ),
            request["method"] == "item/tool/call"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, AgentEvent::TurnCompleted { .. }))
        );
    }
}

/// A hook over the session's tool calls has its say on a command Codex
/// asks to run itself, before anyone is asked about it.
#[tokio::test]
async fn a_command_a_call_hook_refuses_is_declined_unasked() {
    struct Refuses;
    #[async_trait::async_trait]
    impl swage_tool::dispatch::ToolCallHook for Refuses {
        async fn before_dispatch(
            &self,
            tool: &str,
            arguments: Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> swage_tool::dispatch::CallHookDecision {
            assert_eq!((tool, &arguments["command"]), ("shell", &json!("make")));
            swage_tool::dispatch::CallHookDecision::Veto(Some("not on a Friday".into()))
        }
    }
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()).with_call_hook(Arc::new(Refuses)),
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending([command_request("command", "make")]),
            answered("command", "decline", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    assert!(ran.questions().is_empty());
    let recorded = ran.storage.list_audit_events().await.unwrap();
    assert!(recorded.iter().any(|event| {
        event.event_kind == "installed_program_action" && event.summary.contains("not on a Friday")
    }));
    assert_eq!(ran.result.expect("the turn completes").response, "done");
}

#[tokio::test]
async fn scripted_schema_retry_records_tool_calls_in_their_provider_round() {
    let dispatcher =
        ToolDispatcher::allow_all([Arc::new(NamedTool::echoing("file_read")) as Arc<dyn Tool>]);
    let tool_request = |id: &str, call_id: &str| json!({"jsonrpc":"2.0","id":id,"method":"item/tool/call","params":{"tool":"file_read","callId":call_id,"arguments":{"path":"probe.txt"}}});
    let tool_response = |id: &str| json!({"jsonrpc":"2.0","id":id,"result":{"success":true,"contentItems":[{"type":"inputText","text":"{\"path\":\"probe.txt\"}"}]}});
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start","params":{"input":[{"type":"text","text":"scripted turn"}]}},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"first"}}},
                tool_request("tool-first", "call-first")
            ]
        },
        {
            "receiveExact":true,
            "receive":tool_response("tool-first"),
            "send":[
                {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"not json"}},
                {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"first","status":"completed"}}}
            ]
        },
        {
            "receive":{"method":"turn/start","params":{"threadId":"fake-thread"}},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"second"}}},
                tool_request("tool-second", "call-second")
            ]
        },
        {
            "receiveExact":true,
            "receive":tool_response("tool-second"),
            "send":[
                {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":r#"{"result":true}"#}},
                {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"second","status":"completed"}}}
            ]
        }
    ]});
    let config = AgentConfig::new("gateway")
        .with_workspace("/work", vec!["/work".into()])
        .with_output_schema(json!({"type":"object","required":["result"]}), 1);

    let (result, _, storage, _) =
        Box::pin(run_scripted_turn_with_config(scenario, dispatcher, config)).await;

    result.expect("a valid retry completes the turn");
    let calls = storage.db.lock().await.tool_calls.clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        calls
            .iter()
            .map(|call| (call.call_id.as_str(), call.provider_round))
            .collect::<Vec<_>>(),
        vec![("call-first", 1), ("call-second", 2)]
    );
}

#[tokio::test]
async fn scripted_approvals_enforce_grants_network_and_unknown_deny() {
    let final_notifications = successful_turn_notifications();
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                called_with("in-grant", "use_default"),
                {"jsonrpc":"2.0","id":"in-grant","method":"item/commandExecution/requestApproval","params":{"itemId":"item-in-grant","cwd":"/work"}}
            ]
        },
        {
            "receiveExact":true,
            "receive":{"jsonrpc":"2.0","id":"in-grant","result":{"decision":"accept"}},
            "send":[
                {"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"outside-edit","type":"fileChange","changes":[{"path":"/outside/file"}]}}},
                {"jsonrpc":"2.0","id":"out-of-grant","method":"item/fileChange/requestApproval","params":{"itemId":"outside-edit"}}
            ]
        },
        told(),
        {
            "receiveExact":true,
            "receive":{"jsonrpc":"2.0","id":"out-of-grant","result":{"decision":"decline"}},
            "send":[{"jsonrpc":"2.0","id":"network","method":"item/commandExecution/requestApproval","params":{"cwd":"/work","networkApprovalContext":{"host":"example.test"}}}]
        },
        told(),
        {
            "receiveExact":true,
            "receive":{"jsonrpc":"2.0","id":"network","result":{"decision":"decline"}},
            "send":[{"jsonrpc":"2.0","id":"unknown","method":"item/unknown/requestApproval","params":{}}]
        },
        {
            "receiveExact":true,
            "receive":{"jsonrpc":"2.0","id":"unknown","error":{"code":-32601,"message":"request kind is outside the granted envelope"}},
            "send":final_notifications
        }
    ]});
    let ran = Scripted {
        dispatcher: dispatcher_for(
            own_action_tools(),
            permissions(&["*"], &[]),
            PermissionPreset::Workspace,
            TurnAttendance::Unattended,
        ),
        config: AgentConfig {
            approval_prompts_enabled: false,
            ..workspace_config()
        },
        ..Scripted::new(scenario)
    }
    .run()
    .await;
    assert_eq!(
        ran.result.expect("approval scenario succeeds").response,
        "done"
    );
}

/// With nobody attending, a session that asks before changes declines
/// every command and file change Codex asks to make, inside the grants
/// or not.
#[tokio::test]
async fn nobody_to_ask_before_changes_declines_codex_mutation_approvals() {
    let final_notifications = successful_turn_notifications();
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","id":"command","method":"item/commandExecution/requestApproval","params":{"cwd":"/work"}}
            ]
        },
        {
            "receiveExact":true,
            "receive":{"jsonrpc":"2.0","id":"command","result":{"decision":"decline"}},
            "send":[
                {"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"inside-edit","type":"fileChange","changes":[{"path":"/work/file"}]}}},
                {"jsonrpc":"2.0","id":"edit","method":"item/fileChange/requestApproval","params":{"itemId":"inside-edit"}}
            ]
        },
        {
            "receiveExact":true,
            "receive":{"jsonrpc":"2.0","id":"edit","result":{"decision":"decline"}},
            "send":final_notifications
        }
    ]});
    let ran = Scripted {
        dispatcher: dispatcher_for(
            own_action_tools(),
            permissions(&["*"], &[]),
            ASKS_BEFORE_CHANGES,
            TurnAttendance::Unattended,
        ),
        config: AgentConfig {
            ask_before_changes: true,
            approval_prompts_enabled: false,
            ..workspace_config()
        },
        ..Scripted::new(scenario)
    }
    .run()
    .await;
    assert!(ran.questions().is_empty(), "nobody is asked");
    assert_eq!(
        ran.result.as_ref().expect("the turn succeeds").response,
        "done"
    );
    let events = ran.storage.list_audit_events().await.unwrap();
    let refused: Vec<_> = events
        .iter()
        .filter(|event| {
            event.event_kind == "resource_decided" && event.metadata["decision"] == "refused"
        })
        .map(|event| [&event.metadata["resource"], &event.metadata["because"]])
        .collect();
    assert_eq!(
        refused,
        [
            ["tool:shell", "nobody_to_ask"],
            ["tool:file_write", "nobody_to_ask"]
        ]
    );
}

#[tokio::test]
async fn scripted_approval_denies_when_the_audit_write_fails() {
    let final_notifications = successful_turn_notifications();
    let scenario = json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                called_with("approval", "use_default"),
                {"jsonrpc":"2.0","id":"approval","method":"item/commandExecution/requestApproval","params":{"itemId":"item-approval","cwd":"/work"}}
            ]
        },
        {
            "receiveExact":true,
            "receive":{"jsonrpc":"2.0","id":"approval","result":{"decision":"decline"}},
            "send":final_notifications
        }
    ]});
    let dispatcher = ToolDispatcher::allow_all(own_action_tools());

    let ran = Scripted {
        dispatcher,
        fail_audit_writes_of: Some("installed_program_action"),
        ..Scripted::new(scenario)
    }
    .run()
    .await;
    assert_eq!(
        ran.result
            .expect("audit failure must deny without breaking the turn")
            .response,
        "done"
    );
}

async fn hosted_turn(
    tools: impl IntoIterator<Item = Arc<dyn Tool>>,
    permissions: PermissionConfig,
    choice: impl Into<PermissionChoice>,
    attendance: TurnAttendance,
) -> HostedTurn {
    let choice = choice.into();
    let agent = swage_agent::AgentBuilder::new()
        .config(AgentConfig {
            permission_preset: choice.preset,
            ask_before_changes: choice.ask_before_changes,
            ..workspace_config()
        })
        .provider(Arc::new(swage_provider::UnsupportedLlmProvider::new(
            "Codex runs the model",
        )))
        .storage(Arc::new(crate::test_support::MockStorage::new()) as Arc<dyn Storage>)
        .tool_dispatcher(dispatcher_for(tools, permissions, choice, attendance))
        .build()
        .expect("the turn's agent");
    HostedTurn::new(
        agent,
        swage_agent::context::TurnExecutionContext {
            session_id: Uuid::new_v4(),
            thread_id: Uuid::new_v4(),
            turn_id: Uuid::new_v4(),
            topic_id: None,
        },
        Vec::new(),
        mpsc::unbounded_channel().0,
        CancellationToken::new(),
    )
}

/// Which of its own actions Codex has, whether it may write unasked and
/// what it asks about follow the grants, the preset and who can answer.
/// A grant for one of the actions is a grant for that one alone.
#[tokio::test]
async fn codex_is_confined_and_asks_as_the_session_does() {
    use PermissionPreset::{Unrestricted, Workspace};
    use TurnAttendance::{Attended, Unattended};
    const COMMANDS: (bool, &str, &str) = (true, "write", "on-request");
    const COMMANDS_THAT_ONLY_READ: (bool, &str, &str) = (true, "read", "on-request");
    const COMMANDS_ASKED_ABOUT: (bool, &str, &str) = (true, "write", "untrusted");
    const PATCHES_AT_MOST: (bool, &str, &str) = (false, "read", "on-request");
    let every = ["shell", "file_edit", "file_write"];
    for (granted, asked, choice, attendance, expected) in [
        (&["*"][..], &[][..], Workspace, Attended, COMMANDS),
        (&["*"], &[], Workspace, Unattended, COMMANDS),
        (&["*"], &every, Workspace, Attended, COMMANDS_ASKED_ABOUT),
        (
            &["*"],
            &["shell"],
            Workspace,
            Attended,
            COMMANDS_ASKED_ABOUT,
        ),
        (
            &["*"],
            &["file_edit"],
            Workspace,
            Attended,
            COMMANDS_ASKED_ABOUT,
        ),
        // Asked about with nobody there too: the question is left.
        (&["*"], &every, Workspace, Unattended, COMMANDS_ASKED_ABOUT),
        (&["*"], &every, Unrestricted, Attended, COMMANDS),
        // One action granted, the others not.
        (&["file_write"], &[], Workspace, Attended, PATCHES_AT_MOST),
        (&["file_write"], &[], Workspace, Unattended, PATCHES_AT_MOST),
        (&["file_edit"], &[], Workspace, Attended, PATCHES_AT_MOST),
        (
            &["file_edit"],
            &[],
            Unrestricted,
            Unattended,
            PATCHES_AT_MOST,
        ),
        (&["file_edit"], &every, Workspace, Attended, PATCHES_AT_MOST),
        (
            &["shell"],
            &[],
            Workspace,
            Attended,
            COMMANDS_THAT_ONLY_READ,
        ),
        (
            &["shell"],
            &[],
            Workspace,
            Unattended,
            COMMANDS_THAT_ONLY_READ,
        ),
        (
            &["shell"],
            &every,
            Workspace,
            Attended,
            COMMANDS_ASKED_ABOUT,
        ),
        (
            &["shell", "file_edit"],
            &[],
            Workspace,
            Attended,
            COMMANDS_THAT_ONLY_READ,
        ),
        // None of them.
        (&["file_read"], &[], Workspace, Attended, PATCHES_AT_MOST),
        (
            &["file_read"],
            &every,
            Unrestricted,
            Attended,
            PATCHES_AT_MOST,
        ),
    ]
    .map(|(granted, asked, preset, attendance, expected)| {
        (granted, asked, preset.into(), attendance, expected)
    })
    .into_iter()
    .chain([
        // Every change waits for a yes, and where nobody attends the question
        // is left with the person.
        (
            &["*"][..],
            &[][..],
            ASKS_BEFORE_CHANGES,
            Attended,
            COMMANDS_ASKED_ABOUT,
        ),
        (
            &["*"],
            &[],
            ASKS_BEFORE_CHANGES,
            Unattended,
            COMMANDS_ASKED_ABOUT,
        ),
    ]) {
        let case = format!("{granted:?} asking {asked:?} under {choice:?}, {attendance:?}");
        let turn = hosted_turn(
            own_action_tools(),
            permissions(granted, asked),
            choice,
            attendance,
        )
        .await;
        let confinement = Confinement::of(&turn, Some(&workspace_reach()), |_| false).unwrap();
        let settings = &confinement.config;
        let profile = &settings["permissions"][PROFILE];
        assert_eq!(
            (
                settings["features"]["shell_tool"].as_bool().unwrap(),
                profile["filesystem"]["/work"].as_str().unwrap(),
                confinement.approval_policy,
            ),
            expected,
            "{case}"
        );
        assert_eq!(settings["default_permissions"], PROFILE, "{case}");
        assert_eq!(profile["network"]["enabled"], false, "{case}");
    }
}

/// Codex works on this machine, so a session whose tools run on another
/// gives it nothing to do itself.
#[tokio::test]
async fn codex_has_no_actions_of_its_own_where_the_session_works_elsewhere() {
    let turn = hosted_turn(
        own_action_tools(),
        permissions(&["*"], &[]),
        PermissionPreset::Workspace,
        TurnAttendance::Attended,
    )
    .await;
    let confinement = Confinement::of(&turn, None, |_| false).unwrap();
    assert_eq!(confinement.config["features"]["shell_tool"], false);
    assert_eq!(confinement.config["features"]["view_image"], false);
    assert_eq!(
        confinement.config["permissions"][PROFILE]["filesystem"],
        json!({":root":"read"})
    );
}

/// Codex's sandbox opens and closes the places the session's own does:
/// the deepest place decides, and what is held read-only stays so
/// however it was also granted.
#[tokio::test]
async fn codex_s_sandbox_is_the_session_s_reach() {
    let reach = swage_sandbox::SandboxConfig::builder()
        .working_directory("/work")
        .write_path("/work")
        .write_path("/work/both")
        .write_path("/home/me/private/open")
        .read_only_path("/work/reference")
        .read_only_path("/work/both")
        .masked_path("/home/me/private")
        .build()
        .unwrap();
    let turn = hosted_turn(
        own_action_tools(),
        permissions(&["*"], &[]),
        PermissionPreset::Workspace,
        TurnAttendance::Attended,
    )
    .await;
    let confinement = Confinement::of(&turn, Some(&reach), |_| false).unwrap();
    assert_eq!(
        confinement.config["permissions"][PROFILE]["filesystem"],
        json!({
            ":root":"read",
            "/work":"write",
            "/work/reference":"read",
            "/work/both":"read",
            "/home/me/private":"deny",
            "/home/me/private/open":"write",
        })
    );
    for (path, writable) in [
        ("/work/a", true),
        ("/work/reference/a", false),
        ("/work/both/a", false),
        ("/home/me/private/a", false),
        ("/home/me/private/open/a", true),
        ("/elsewhere/a", false),
    ] {
        assert_eq!(
            super::super::reach::may_write(&reach, Path::new(path)),
            writable,
            "{path}"
        );
    }
}

/// Codex cannot start its sandbox where one hidden place is named inside
/// another, or a single file as writable, and opens nothing inside a hidden
/// place but for writing. What it is told leaves those out and hides all
/// that the session's commands are not shown.
#[tokio::test]
async fn codex_s_sandbox_starts_with_private_places_inside_one_another() {
    let home = tempfile::tempdir().unwrap();
    let login = home.path().join(".netrc");
    std::fs::write(&login, "machine").unwrap();
    let mut reach = swage_sandbox::SandboxConfig::builder()
        .working_directory("/home/me/data/work")
        .write_path("/home/me/data/work")
        .write_path(&login)
        .read_only_path("/home/me/.ssh/config")
        .read_only_path("/home/me/data/skills")
        .masked_path("/home/me/.aws")
        .masked_path("/home/me/.aws/credentials")
        .masked_path("/home/me/.ssh")
        .masked_path("/home/me/data")
        .masked_path("/home/me/data/skills/private")
        .masked_path("/home/me/data/work/private")
        .masked_path(&login)
        .build()
        .unwrap();
    reach.substituted_files = vec![swage_sandbox::SubstitutedFile {
        path: "/home/me/.ssh/included".into(),
        source: "/elsewhere".into(),
    }];
    let turn = hosted_turn(
        own_action_tools(),
        permissions(&["*"], &[]),
        PermissionPreset::Workspace,
        TurnAttendance::Attended,
    )
    .await;
    let confinement = Confinement::of(&turn, Some(&reach), |_| false).unwrap();
    let mut expected = json!({
        ":root":"read",
        "/home/me/.aws":"deny",
        "/home/me/.ssh":"deny",
        "/home/me/data":"deny",
        "/home/me/data/work":"write",
        "/home/me/data/work/private":"deny",
    });
    expected[login.to_str().unwrap()] = json!("read");
    assert_eq!(
        confinement.config["permissions"][PROFILE]["filesystem"],
        expected
    );
}

/// Codex's commands are given the variables the session's own are, not
/// the gateway's.
#[tokio::test]
async fn codex_s_commands_are_not_given_the_gateway_s_environment() {
    let turn = hosted_turn(
        own_action_tools(),
        permissions(&["*"], &[]),
        PermissionPreset::Workspace,
        TurnAttendance::Attended,
    )
    .await;
    let confinement = Confinement::of(&turn, Some(&workspace_reach()), |_| false).unwrap();
    let given = confinement.config["shell_environment_policy"]["include_only"]
        .as_array()
        .unwrap();
    assert!(given.contains(&json!("PATH")));
    assert!(
        !given.contains(&json!("CARGO_MANIFEST_DIR")),
        "a variable of this process that no command of the session is given"
    );
}

#[tokio::test]
async fn a_tool_that_asks_first_is_offered_to_codex() {
    let turn = hosted_turn(
        ["file_read", "authenticated_post", "ungranted"]
            .map(|name| Arc::new(NamedTool::new(name)) as Arc<dyn Tool>),
        permissions(
            &["file_read", "authenticated_post"],
            &["authenticated_post"],
        ),
        PermissionPreset::Workspace,
        TurnAttendance::Attended,
    )
    .await;
    let mut names = dynamic_tools(&turn.dispatcher().unwrap().tool_definitions())
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, ["authenticated_post", "file_read"]);
}

/// The grants of a session that asks about each of Codex's own actions.
fn asked_about() -> PermissionConfig {
    permissions(&["*"], &["shell", "file_write", "file_edit"])
}

fn attended_workspace(permissions: PermissionConfig) -> ToolDispatcher {
    dispatcher_for(
        own_action_tools(),
        permissions,
        PermissionPreset::Workspace,
        TurnAttendance::Attended,
    )
}

fn opening() -> Value {
    json!({
        "receive":{"method":"thread/start"},
        "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
    })
}

/// The turn starts, and Codex then sends `events`.
fn turn_sending(events: impl IntoIterator<Item = Value>) -> Value {
    let mut send =
        vec![json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}})];
    send.extend(events);
    json!({"receive":{"method":"turn/start","params":{"approvalsReviewer":"user"}},"send":send})
}

/// `turn`, started under the approval policy `policy`.
fn under(policy: &str, mut turn: Value) -> Value {
    turn["receive"]["params"]["approvalPolicy"] = policy.into();
    turn
}

fn command_request(id: &str, command: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"item/commandExecution/requestApproval","params":{
        "itemId":format!("item-{id}"),"command":command,"cwd":"/work","reason":"to finish the job"
    }})
}

/// Its model called for `command_request(id, _)`, asking for `sandbox`.
fn called_with(id: &str, sandbox: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"rawResponseItem/completed","params":{"item":{
        "type":"function_call","name":"exec_command","call_id":format!("item-{id}"),
        "arguments":json!({"cmd":"a","sandbox_permissions":sandbox}).to_string()
    }}})
}

/// Codex asks to run a command its sandbox goes on holding.
fn asks_to_run(id: &str, command: &str) -> Vec<Value> {
    vec![called_with(id, "use_default"), command_request(id, command)]
}

/// Codex asks to run a command outside its sandbox.
fn asks_to_run_outside(id: &str, command: &str) -> Vec<Value> {
    vec![
        called_with(id, "require_escalated"),
        command_request(id, command),
    ]
}

/// Codex is told what its model lacked, on the thread it lacked it.
fn told() -> Value {
    json!({
        "receive":{"method":"thread/inject_items","params":{"threadId":"fake-thread"}},
        "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
    })
}

fn answered(id: &str, decision: &str, then: Vec<Value>) -> Value {
    json!({
        "receiveExact":true,
        "receive":{"jsonrpc":"2.0","id":id,"result":{"decision":decision}},
        "send":then
    })
}

/// Codex stops the commands left running on `thread`.
fn commands_stopped(thread: &str) -> Value {
    json!({
        "receive":{"method":"thread/backgroundTerminals/clean","params":{"threadId":thread}},
        "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
    })
}

fn interrupted() -> Value {
    json!({
        "receive":{"method":"turn/interrupt","params":{"threadId":"fake-thread","turnId":"fake-turn"}},
        "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
    })
}

/// Where the session asks about them, Codex's own command and patch are
/// each put to the person, and Codex goes on by the answer.
#[tokio::test]
async fn codex_s_command_and_patch_go_on_by_the_person_s_answers() {
    for (answer, decision) in [
        (ApprovalDecisionValue::Approved, "accept"),
        (ApprovalDecisionValue::Rejected, "decline"),
    ] {
        let changes = json!([{"path":"/work/notes.md","kind":{"type":"update","move_path":null},"diff":"@@"}]);
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            answers: vec![(answer, AnswerScope::Once); 2],
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                {
                    "receive":{"method":"thread/start","params":{
                        "approvalPolicy":"untrusted","approvalsReviewer":"user","permissions":PROFILE,
                        "config":{"permissions":{PROFILE:{"filesystem":{"/work":"write"}}}}
                    }},
                    "send":opening()["send"]
                },
                under("untrusted", turn_sending(asks_to_run("command", "make"))),
                answered("command", decision, vec![
                    json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
                    json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
                ]),
                answered("change", decision, successful_turn_notifications()),
            ]}))
        }
        .run()
        .await;
        assert_eq!(
            ran.result.as_ref().expect("the turn completes").response,
            "done"
        );
        assert_eq!(
            ran.questions(),
            [
                (
                    "shell".to_owned(),
                    json!({"command":"make","cwd":"/work","justification":"to finish the job"})
                ),
                ("file_edit".to_owned(), json!({"changes":changes})),
            ]
        );
        let allowed: Vec<_> = ran
            .recorded("installed_program_action")
            .await
            .into_iter()
            .map(|answer| answer["allowed"].clone())
            .collect();
        assert_eq!(allowed, [decision == "accept", decision == "accept"]);
    }
}

/// Codex confirms a person's no by reporting the item as declined. The
/// next request is still the person's to decide, even on the third no.
#[tokio::test]
async fn declining_the_same_codex_command_and_patch_does_not_end_the_turn() {
    let changes =
        json!([{"path":"/work/notes.md","kind":{"type":"update","move_path":null},"diff":"@@"}]);
    let mut steps = vec![opening(), turn_sending(asks_to_run("1", "make"))];
    for n in 1..=3 {
        let command = json!({"id":format!("item-{n}"),"type":"commandExecution","command":"make","cwd":"/work","status":"declined"});
        let patch_id = format!("patch-{n}");
        let mut patch =
            json!({"id":patch_id,"type":"fileChange","changes":changes,"status":"inProgress"});
        steps.push(answered(&n.to_string(), "decline", vec![
            json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":command}}),
            json!({"jsonrpc":"2.0","method":"item/started","params":{"item":patch}}),
            json!({"jsonrpc":"2.0","id":patch_id,"method":"item/fileChange/requestApproval","params":{"itemId":patch_id}}),
        ]));
        patch["status"] = "declined".into();
        let mut then =
            vec![json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":patch}})];
        then.extend(if n == 3 {
            successful_turn_notifications()
        } else {
            asks_to_run(&(n + 1).to_string(), "make")
        });
        steps.push(answered(&patch_id, "decline", then));
    }
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        answers: vec![(ApprovalDecisionValue::Rejected, AnswerScope::Once); 6],
        ..Scripted::new(json!({"keepOpen":true,"steps":steps}))
    }
    .run()
    .await;
    assert_eq!(ran.result.as_ref().unwrap().response, "done");
    assert_eq!(ran.questions().len(), 6);
    let calls = ran
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 6);
    assert!(
        calls
            .iter()
            .all(|call| call.status.as_deref() == Some("rejected")
                && call
                    .execution
                    .is_some_and(|e| e.completion == ToolCompletion::NotRun)),
        "{calls:?}"
    );
    assert_eq!(
        ran.events
            .iter()
            .filter(|e| matches!(e, AgentEvent::ToolEnd { status, .. } if status == "rejected"))
            .count(),
        6
    );
}

/// An answer the person asked to be remembered covers the next command,
/// and is about the shell: a patch is still asked about.
#[tokio::test]
async fn a_remembered_answer_covers_codex_s_next_command_and_not_its_patch() {
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        answers: vec![
            (ApprovalDecisionValue::Approved, AnswerScope::Session),
            (ApprovalDecisionValue::Rejected, AnswerScope::Once),
        ],
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending(asks_to_run("first", "ls")),
            answered("first", "accept", asks_to_run("second", "make")),
            answered("second", "accept", vec![
                json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":[{"path":"/work/new","kind":{"type":"add"},"diff":""}]}}}),
                json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
            ]),
            answered("change", "decline", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    ran.result.as_ref().expect("the turn completes");
    let asked: Vec<_> = ran.questions().into_iter().map(|(tool, _)| tool).collect();
    assert_eq!(asked, ["shell", "file_write"]);
}

/// Commands that arrive together are asked about one after another, in
/// the order Codex asked, while its events go on being read.
#[tokio::test]
async fn questions_that_arrive_together_are_put_one_at_a_time() {
    let mut together = asks_to_run("first", "one");
    together.extend(asks_to_run("second", "two"));
    together.push(
        json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"working, "}}),
    );
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        answers: vec![
            (ApprovalDecisionValue::Approved, AnswerScope::Once),
            (ApprovalDecisionValue::Rejected, AnswerScope::Once),
        ],
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending(together),
            answered("first", "accept", vec![]),
            answered("second", "decline", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    assert_eq!(
        ran.result.expect("the turn completes").response,
        "working, done"
    );
}

/// What Codex asked for before a command that went well is no part of the
/// failures after it, though the command was over while the request still
/// waited behind a question.
#[tokio::test]
async fn codexs_calls_count_in_the_order_it_made_them() {
    let missing = |id: &str| json!({"jsonrpc":"2.0","id":id,"method":"item/tool/call","params":{"tool":"missing","callId":id,"arguments":{}}});
    let refused = |id: &str, then: Vec<Value>| json!({"receive":{"id":id,"result":{"success":false}},"send":then});
    let mut together = asks_to_run("make", "make");
    together.push(missing("1"));
    together.push(
        json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{
            "id":"ls","type":"commandExecution","command":"ls","status":"completed","exitCode":0}}}),
    );
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once)],
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending(together),
            answered("make", "accept", vec![]),
            refused("1", vec![missing("2")]),
            refused("2", vec![missing("3")]),
            refused("3", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    assert_eq!(ran.result.expect("the turn completes").response, "done");
}

/// Nobody answers while an unattended turn runs: Codex works inside its sandbox
/// on the session's grants, and has no leave to work outside it.
#[tokio::test]
async fn an_unattended_turn_refuses_codex_leave_to_work_outside_its_sandbox() {
    let ran = Scripted {
        dispatcher: dispatcher_for(
            own_action_tools(),
            permissions(&["*"], &[]),
            PermissionPreset::Workspace,
            TurnAttendance::Unattended,
        ),
        config: AgentConfig {
            approval_prompts_enabled: false,
            ..workspace_config()
        },
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            {
                "receive":{"method":"thread/start","params":{
                    "approvalPolicy":"on-request","permissions":PROFILE,
                    "config":{"permissions":{PROFILE:{"filesystem":{"/work":"write"}}}}
                }},
                "send":opening()["send"]
            },
            under("on-request", turn_sending(asks_to_run_outside("command", "make"))),
            told(),
            answered("command", "decline", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    assert!(ran.questions().is_empty());
    assert_eq!(ran.result.expect("the turn completes").response, "done");
}

/// A change is declined unasked where any path it touches, a moved
/// file's new place included, lies outside the workspace or somewhere
/// in it the session may only read, or where the paths are not known.
#[tokio::test]
async fn a_patch_reaching_where_the_session_may_not_write_is_declined_unasked() {
    let inside = json!({"path":"/work/a","kind":{"type":"update"}});
    let patch = |id: &str, change: Value| {
        vec![
            json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":id,"type":"fileChange","changes":[change]}}}),
            json!({"jsonrpc":"2.0","id":id,"method":"item/fileChange/requestApproval","params":{"itemId":id}}),
        ]
    };
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        reach: swage_sandbox::SandboxConfig {
            read_only_paths: vec!["/work/reference".into()],
            ..workspace_reach()
        },
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending(patch("outside", json!({"path":"/elsewhere/a","kind":{"type":"update"}}))),
            told(),
            answered("outside", "decline", patch("moved", json!({
                "path":"/work/a","kind":{"type":"update","move_path":"/elsewhere/a"}
            }))),
            told(),
            answered("moved", "decline", patch("reference", json!({
                "path":"/work/reference/a","kind":{"type":"update"}
            }))),
            told(),
            answered("reference", "decline", patch("into-reference", json!({
                "path":"/work/a","kind":{"type":"update","move_path":"/work/reference/a"}
            }))),
            // A patch is judged whole and as it was last told.
            told(),
            answered("into-reference", "decline", vec![
                json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"grown","type":"fileChange","changes":[inside]}}}),
                json!({"jsonrpc":"2.0","method":"item/fileChange/patchUpdated","params":{"itemId":"grown","changes":[inside, {"path":"/work/reference/a","kind":{"type":"update"}}]}}),
                json!({"jsonrpc":"2.0","id":"grown","method":"item/fileChange/requestApproval","params":{"itemId":"grown"}}),
            ]),
            told(),
            answered("grown", "decline", vec![
                json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"root","type":"fileChange","changes":[inside]}}}),
                json!({"jsonrpc":"2.0","id":"root","method":"item/fileChange/requestApproval","params":{"itemId":"root","grantRoot":"/work/reference"}}),
            ]),
            told(),
            answered("root", "decline", vec![
                json!({"jsonrpc":"2.0","id":"unknown","method":"item/fileChange/requestApproval","params":{"itemId":"never-announced"}}),
            ]),
            answered("unknown", "decline", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    assert!(ran.questions().is_empty());
    assert_eq!(ran.result.expect("the turn completes").response, "done");
}

/// Codex asks leave for `changes` in one request, and is answered
/// `decision`.
fn patch_answered(changes: &Value, decision: &str) -> Value {
    json!({"keepOpen":true,"steps":[
        opening(),
        turn_sending([
            json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
            json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
        ]),
        answered("change", decision, successful_turn_notifications()),
    ]})
}

/// Where the session asks before changes Codex's sandbox may write
/// nothing in the workspace, and its patch there is the person's to allow.
#[tokio::test]
async fn a_patch_waits_for_a_yes_where_the_session_asks_before_changes() {
    let folder = tempfile::tempdir().unwrap();
    let work = folder.path().canonicalize().unwrap();
    let work = work.to_str().unwrap();
    let edit = json!([{"path":format!("{work}/a"),"kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-old\n+new\n"}]);
    for (answer, decision) in [
        (ApprovalDecisionValue::Approved, "accept"),
        (ApprovalDecisionValue::Rejected, "decline"),
    ] {
        let ran = Scripted {
            dispatcher: dispatcher_for(
                own_action_tools(),
                permissions(&["*"], &[]),
                ASKS_BEFORE_CHANGES,
                TurnAttendance::Attended,
            ),
            config: AgentConfig {
                ask_before_changes: true,
                ..AgentConfig::new("gateway").with_workspace(work, vec![work.into()])
            },
            has_its_folders: true,
            reach: swage_sandbox::SandboxConfig::builder()
                .working_directory(work)
                .read_only_path(work)
                .build()
                .unwrap(),
            answers: vec![(answer, AnswerScope::Once)],
            ..Scripted::new(patch_answered(&edit, decision))
        }
        .run()
        .await;
        assert_eq!(ran.result.as_ref().expect(decision).response, "done");
        assert_eq!(
            ran.questions(),
            [("file_edit".to_owned(), json!({"changes": edit}))]
        );
    }
}

/// Codex applies a patch whole, so one that edits a file and also
/// creates, deletes or moves one needs the leave of both file tools, and
/// each is asked about its own part.
#[tokio::test]
async fn a_patch_needs_leave_for_everything_in_it() {
    const EDIT: &str = "file_edit";
    const WRITE: &str = "file_write";
    let edit = json!({"path":"/work/a","kind":{"type":"update","move_path":null},"diff":"@@ -1 +1 @@\n-old\n+new\n"});
    let add = json!({"path":"/work/n","kind":{"type":"add"},"diff":"hi\n"});
    let delete = json!({"path":"/work/b","kind":{"type":"delete"},"diff":"old\n"});
    let moved = json!({"path":"/work/b","kind":{"type":"update","move_path":"/work/c"},"diff":"\n\nMoved to: /work/c"});
    let moved_and_edited = json!({"path":"/work/b","kind":{"type":"update","move_path":"/work/c"},"diff":"@@ -1 +1 @@\n-old\n+new\n\n\nMoved to: /work/c"});
    let two_tools: Vec<(Value, Value, Value)> = [&add, &delete, &moved]
        .into_iter()
        .flat_map(|write| {
            [json!([edit, write]), json!([write, edit])]
                .map(|patch| (patch, json!([edit]), json!([write])))
        })
        .chain([(
            json!([moved_and_edited]),
            json!([moved_and_edited]),
            json!([moved_and_edited]),
        )])
        .collect();
    let approved = ApprovalDecisionValue::Approved;
    let rejected = ApprovalDecisionValue::Rejected;
    for (patch, edits, writes) in two_tools {
        for (granted, asked, answers, decision, questions) in [
            // One tool refused refuses the patch, and nobody is asked
            // about the other.
            (&[WRITE][..], &[][..], vec![], "decline", vec![]),
            (&[WRITE], &[WRITE], vec![], "decline", vec![]),
            (&[EDIT], &[], vec![], "decline", vec![]),
            (&[EDIT], &[EDIT], vec![], "decline", vec![]),
            (&[EDIT, WRITE], &[], vec![], "accept", vec![]),
            (
                &[EDIT, WRITE],
                &[EDIT],
                vec![approved],
                "accept",
                vec![(EDIT, &edits)],
            ),
            (
                &[EDIT, WRITE],
                &[EDIT],
                vec![rejected],
                "decline",
                vec![(EDIT, &edits)],
            ),
            (
                &[EDIT, WRITE],
                &[WRITE],
                vec![rejected],
                "decline",
                vec![(WRITE, &writes)],
            ),
            (
                &[EDIT, WRITE],
                &[EDIT, WRITE],
                vec![approved, approved],
                "accept",
                vec![(EDIT, &edits), (WRITE, &writes)],
            ),
            (
                &[EDIT, WRITE],
                &[EDIT, WRITE],
                vec![approved, rejected],
                "decline",
                vec![(EDIT, &edits), (WRITE, &writes)],
            ),
            (
                &[EDIT, WRITE],
                &[EDIT, WRITE],
                vec![rejected],
                "decline",
                vec![(EDIT, &edits)],
            ),
        ] {
            let case = format!("{patch} with {granted:?} asking {asked:?}, answered {answers:?}");
            let ran = Scripted {
                dispatcher: attended_workspace(permissions(granted, asked)),
                answers: answers
                    .into_iter()
                    .map(|answer| (answer, AnswerScope::Once))
                    .collect(),
                ..Scripted::new(patch_answered(&patch, decision))
            }
            .run()
            .await;
            assert_eq!(ran.result.as_ref().expect(&case).response, "done", "{case}");
            let questions: Vec<_> = questions
                .into_iter()
                .map(|(tool, changes)| (tool.to_owned(), json!({"changes":changes})))
                .collect();
            assert_eq!(ran.questions(), questions, "{case}");
            let answers = ran.recorded("installed_program_action").await;
            assert_eq!(answers.len(), 1, "{case}");
            assert_eq!(answers[0]["allowed"], decision == "accept", "{case}");
            assert_eq!(
                answers[0]["reviewed_as"],
                json!([
                    {"tool":EDIT,"arguments":{"changes":edits}},
                    {"tool":WRITE,"arguments":{"changes":writes}},
                ]),
                "{case}"
            );
        }
    }
    // A patch of one kind is one tool's.
    for (patch, tool) in [
        (json!([edit]), EDIT),
        (json!([add]), WRITE),
        (json!([delete]), WRITE),
        (json!([moved]), WRITE),
        (json!([add, delete, moved]), WRITE),
    ] {
        let other = if tool == EDIT { WRITE } else { EDIT };
        for (granted, decision) in [(tool, "accept"), (other, "decline")] {
            let ran = Scripted {
                dispatcher: attended_workspace(permissions(&[granted], &[])),
                ..Scripted::new(patch_answered(&patch, decision))
            }
            .run()
            .await;
            ran.result
                .unwrap_or_else(|error| panic!("{patch} with {granted}: {error}"));
        }
    }
}

/// Access to a folder that is withdrawn while the person considers a
/// change to it holds: their leave does not outlast it.
#[tokio::test]
async fn a_patch_allowed_after_its_folder_became_read_only_is_declined() {
    let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once)],
        reach_once_asked: Some(swage_sandbox::SandboxConfig {
            read_only_paths: vec!["/work".into()],
            ..workspace_reach()
        }),
        ..Scripted::new(patch_answered(&changes, "decline"))
    }
    .run()
    .await;
    assert_eq!(ran.questions().len(), 1);
    assert_eq!(ran.result.expect("the turn completes").response, "done");
}

/// A grant withdrawn while Codex works stops it, since its sandbox stays
/// as open as it started. One that leaves what it has goes unnoticed.
#[tokio::test]
async fn a_grant_withdrawn_mid_turn_stops_codex() {
    let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        grants_change_at_a_question: true,
        reach_once_asked: Some(swage_sandbox::SandboxConfig {
            read_only_paths: vec!["/work/kept".into()],
            ..workspace_reach()
        }),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([
                json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
                json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
            ]),
            interrupted(),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::AccessWithdrawn)));
    assert_eq!(ran.turn().await.state, TurnState::Failed);

    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        grants_change_at_a_question: true,
        answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once)],
        reach_once_asked: Some(swage_sandbox::SandboxConfig {
            write_paths: vec!["/work".into(), "/more".into()],
            ..workspace_reach()
        }),
        ..Scripted::new(patch_answered(&changes, "accept"))
    }
    .run()
    .await;
    assert_eq!(ran.result.expect("the turn completes").response, "done");
}

/// Codex carries out commands and patches with no request, so a turn that
/// began with leave for one is stopped once the person has it wait for their
/// yes. The next one asks.
#[tokio::test]
async fn a_tool_listed_while_codex_works_unasked_stops_it() {
    for tool in ["shell", "file_edit", "file_write"] {
        let ran = Scripted {
            dispatcher: attended_workspace(permissions(&["*"], &[])),
            lists: Some((tool, Listed::WhileCodexWorks)),
            ..Scripted::new(json!({"steps":[
                opening(),
                under("on-request", turn_sending([
                    json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"working"}}),
                ])),
                interrupted(),
            ]}))
        }
        .run()
        .await;
        assert!(
            matches!(ran.result, Err(AgentError::AccessWithdrawn)),
            "{tool}: {:?}",
            ran.result
        );
        assert!(ran.questions().is_empty(), "{tool}");
    }
}

/// One that asks about everything it does goes on, and the person is asked
/// about each request.
#[tokio::test]
async fn a_tool_listed_before_codex_starts_is_asked_about_once_for_each_action() {
    let changes = |kind| json!([{"path":"/work/a","kind":{"type":kind},"diff":"@@"}]);
    let command = json!({"keepOpen":true,"steps":[
        opening(),
        under("untrusted", turn_sending(asks_to_run("command", "make"))),
        answered("command", "accept", asks_to_run("again", "make")),
        answered("again", "accept", successful_turn_notifications()),
    ]});
    for (tool, scenario, questions) in [
        ("shell", command, 2),
        ("file_edit", patch_answered(&changes("update"), "accept"), 1),
        ("file_write", patch_answered(&changes("add"), "accept"), 1),
        // What was not listed goes on with nobody asked.
        (
            "file_write",
            patch_answered(&changes("update"), "accept"),
            0,
        ),
    ] {
        let ran = Scripted {
            dispatcher: attended_workspace(permissions(&["*"], &[])),
            lists: Some((tool, Listed::BeforeCodexStarts)),
            answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once); questions],
            ..Scripted::new(scenario)
        }
        .run()
        .await;
        assert_eq!(
            ran.result.as_ref().expect("completes").response,
            "done",
            "{tool}"
        );
        assert_eq!(ran.questions().len(), questions, "{tool}");
        assert!(ran.questions().iter().all(|(asked, _)| asked == tool));
    }
}

/// A grant withdrawn just as a reply that has to be asked for again ends
/// still stops the turn: the thread it would go on in is as open as it
/// started.
#[tokio::test]
async fn a_grant_withdrawn_as_a_round_ends_stops_the_next_one() {
    let mut refused = vec![
        json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"not json"}}),
    ];
    refused.push(json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"completed"}}}));
    let ran = Scripted {
        config: schema_config(),
        dispatcher: attended_workspace(asked_about()),
        grants_change_at_a_question: true,
        answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once)],
        reach_once_asked: Some(swage_sandbox::SandboxConfig {
            read_only_paths: vec!["/work/kept".into()],
            ..workspace_reach()
        }),
        reach_takes_once_asked: std::time::Duration::from_millis(200),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending(asks_to_run("command", "make")),
            answered("command", "accept", refused),
            commands_stopped("fake-thread"),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::AccessWithdrawn)));
}

/// Codex may be at work on a request it is slow to say it has taken, so a
/// kept conversation is not given up for a new one that is asked again. What
/// it says late that it began is stopped.
#[tokio::test]
async fn a_start_codex_answers_late_is_stopped_and_not_sent_again() {
    let probe =
        Scripted::new(json!({"steps":[opening(), turn_sending(successful_turn_notifications())]}))
            .run()
            .await;
    let db = probe.storage.db.lock().await;
    let kept = db.program_conversations.values().next().cloned().unwrap();
    drop(db);
    let ran = Scripted {
        kept_thread: Some((kept.id, kept.setup)),
        ..Scripted::new(json!({"steps":[
            {
                "receive":{"method":"thread/resume"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            {
                "receive":{"method":"turn/start"},
                "send":[
                    {"wait_ms":2500},
                    {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}}
                ]
            },
            interrupted(),
            commands_stopped("fake-thread"),
        ]}))
    }
    .run()
    .await;
    let error = ran.result.as_ref().expect_err("the turn fails").to_string();
    assert!(error.contains("did not say in time"), "{error}");
    let interrupts = ran
        .frames
        .iter()
        .filter(|frame| frame["method"] == "turn/interrupt");
    assert_eq!(interrupts.count(), 1, "{:?}", ran.frames);
}

/// An agent Codex starts while it is being stopped is stopped with the rest,
/// whether the person stopped the turn or it had finished. The commands of
/// both are asked for as each is stopped, and again once its turn is over.
#[tokio::test]
async fn an_agent_codex_starts_as_it_is_stopped_is_stopped_too() {
    let started = |thread: &str, turn: Value| json!({"jsonrpc":"2.0","method":"turn/started","params":{"threadId":thread,"turn":turn}});
    for finished in [true, false] {
        let mut events = vec![started("fake-thread", json!({"id":"fake-turn"}))];
        let mut first = if finished {
            events.extend(successful_turn_notifications());
            commands_stopped("fake-thread")
        } else {
            events.push(command_request("command", "make"));
            interrupted()
        };
        first["send"].as_array_mut().unwrap().insert(
            0,
            started(
                "agent-thread",
                json!({"id":"agent-turn","rootTurnId":"fake-turn"}),
            ),
        );
        let mut steps = vec![opening(), turn_sending(events), first];
        let mut rest = vec![
            json!({
                "receive":{"method":"turn/interrupt","params":{"threadId":"agent-thread","turnId":"agent-turn"}},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
            }),
            commands_stopped("agent-thread"),
            commands_stopped("agent-thread"),
        ];
        if !finished {
            steps.push(commands_stopped("fake-thread"));
            rest.push(commands_stopped("fake-thread"));
        }
        let steps_asked = steps.len() + rest.len();
        steps.push(json!({"anyOrder":rest}));
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            stops_at_an_open_question: true,
            ..Scripted::new(json!({"steps":steps}))
        }
        .run()
        .await;
        assert_eq!(ran.result.is_ok(), finished);
        assert_eq!(ran.frames.len(), steps_asked, "{:?}", ran.frames);
    }
}

/// A turn Codex did not stop when it was asked to is asked again as the
/// turn ends, until it does.
#[tokio::test]
async fn an_interrupt_codex_refuses_is_asked_again() {
    let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        grants_change_at_a_question: true,
        reach_once_asked: Some(swage_sandbox::SandboxConfig {
            read_only_paths: vec!["/work/kept".into()],
            ..workspace_reach()
        }),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([
                json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
                json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
            ]),
            {
                "receive":{"method":"turn/interrupt"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","error":{"code":-32603,"message":"busy"}}]
            },
            commands_stopped("fake-thread"),
            interrupted(),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::AccessWithdrawn)));
    let interrupts = ran
        .frames
        .iter()
        .filter(|frame| frame["method"] == "turn/interrupt");
    assert_eq!(interrupts.count(), 2, "{:?}", ran.frames);
}

/// A change that names no file is of files not known.
#[tokio::test]
async fn a_patch_with_a_change_that_names_no_file_is_declined_unasked() {
    let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"},{"kind":{"type":"add"},"diff":""}]);
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        ..Scripted::new(patch_answered(&changes, "decline"))
    }
    .run()
    .await;
    assert!(ran.questions().is_empty());
    assert_eq!(ran.result.expect("the turn completes").response, "done");
}

/// A Stop while a question is open ends the turn cancelled, withdraws the
/// question and gives Codex no answer to go on from.
#[tokio::test]
async fn a_stop_while_codex_waits_on_the_person_withdraws_the_question() {
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        stops_at_an_open_question: true,
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([command_request("command", "make")]),
            interrupted(),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    assert_eq!(ran.turn().await.state, TurnState::Cancelled);
    let approvals: Vec<_> = {
        let db = ran.storage.db.lock().await;
        db.approvals
            .values()
            .map(|approval| approval.state.clone())
            .collect()
    };
    assert_eq!(approvals, [swage_storage::model::ApprovalState::Expired]);
}

/// A Stop that comes while a change is being judged is not followed by
/// leave to make it, though nothing stood in the change's way.
#[tokio::test]
async fn a_stop_while_a_change_is_judged_gives_no_leave() {
    struct Stops(CancellationToken);
    #[async_trait::async_trait]
    impl swage_tool::dispatch::ToolCallHook for Stops {
        async fn before_dispatch(
            &self,
            _: &str,
            arguments: Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> swage_tool::dispatch::CallHookDecision {
            self.0.cancel();
            swage_tool::dispatch::CallHookDecision::Continue(arguments)
        }
    }
    let cancellation = CancellationToken::new();
    let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
    let ran = Scripted {
        dispatcher: attended_workspace(permissions(&["*"], &[]))
            .with_call_hook(Arc::new(Stops(cancellation.clone()))),
        cancellation,
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([
                json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{"id":"patch","type":"fileChange","changes":changes}}}),
                json!({"jsonrpc":"2.0","id":"change","method":"item/fileChange/requestApproval","params":{"itemId":"patch"}}),
            ]),
            interrupted(),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    assert_eq!(ran.frames.len(), 3, "{:?}", ran.frames);
    assert_eq!(ran.turn().await.state, TurnState::Cancelled);
}

/// A question nobody answers in time ends the turn where its timer says
/// so, and Codex is told to stop.
#[tokio::test]
async fn a_question_whose_timer_ends_the_turn_interrupts_codex() {
    let mut permissions = asked_about();
    permissions.require_approval[0].timeout_secs = Some(0);
    permissions.require_approval[0].timeout_policy =
        Some(swage_core::ApprovalTimeoutPolicy::Interrupt);
    let ran = Scripted {
        dispatcher: attended_workspace(permissions),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([command_request("command", "make")]),
            interrupted(),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::ApprovalTimedOut)));
    assert_eq!(ran.turn().await.state, TurnState::Interrupted);
}

/// A Stop the person is told was taken, while a turn whose question ran out
/// of time still waits for Codex to stop, is how the turn ends.
#[tokio::test]
async fn a_stop_taken_as_a_timed_out_question_ends_the_turn_ends_it_as_stopped() {
    let mut permissions = asked_about();
    permissions.require_approval[0].timeout_secs = Some(0);
    permissions.require_approval[0].timeout_policy =
        Some(swage_core::ApprovalTimeoutPolicy::Interrupt);
    let ran = Scripted {
        dispatcher: attended_workspace(permissions),
        person_stops_after: Some(std::time::Duration::from_millis(400)),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([command_request("command", "make")]),
            {"anyOrder":[
                saying_first([json!({"wait_ms":900})], interrupted()),
                commands_stopped("fake-thread"),
                commands_stopped("fake-thread"),
            ]},
        ]}))
    }
    .run()
    .await;
    assert!(
        matches!(ran.result, Err(AgentError::Cancelled)),
        "{:?}",
        ran.result
    );
    assert_eq!(ran.turn().await.state, TurnState::Cancelled);
}

/// What other turns send on the same server or the same thread is not
/// this turn's: not their text, nor their ending.
#[tokio::test]
async fn another_turn_s_text_and_ending_are_not_taken_for_this_turn_s() {
    let of = |thread: &str, turn: &str, method: &str, extra: Value| {
        let mut params = extra;
        params["threadId"] = thread.into();
        if method == "turn/completed" {
            params["turn"] = json!({"id":turn,"status":"completed"});
        } else {
            params["turnId"] = turn.into();
        }
        json!({"jsonrpc":"2.0","method":method,"params":params})
    };
    let mut events = Vec::new();
    for (thread, turn) in [
        ("other-thread", "other-turn"),
        ("fake-thread", "earlier-turn"),
    ] {
        events.extend([
            of(
                thread,
                turn,
                "item/agentMessage/delta",
                json!({"delta":"not this turn's"}),
            ),
            of(
                thread,
                turn,
                "item/completed",
                json!({"item":{"id":"x","type":"agentMessage","text":"nor this"}}),
            ),
            of(thread, turn, "turn/completed", json!({})),
        ]);
    }
    events.extend(successful_turn_notifications());
    let ran = Scripted::new(json!({"keepOpen":true,"steps":[opening(), turn_sending(events)]}))
        .run()
        .await;
    assert_eq!(ran.shown(), "done");
    assert_eq!(ran.result.expect("the turn completes").response, "done");
}

/// What another turn asks for on this turn's thread is refused: no
/// question is put for it, no tool runs, and nothing it said of its own
/// work is taken for what this turn asks about.
#[tokio::test]
async fn another_turn_s_requests_are_not_served_by_this_turn() {
    let changes = json!([{"path":"/work/a","kind":{"type":"update"},"diff":"@@"}]);
    let request = |id: &str, turn: Value, method: &str, extra: Value| {
        let mut params = extra;
        params["turnId"] = turn;
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
    };
    let refused = |id: &str| json!({"receive":{"id":id,"error":{"code":-32601}}});
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending([
                request("command", json!("earlier-turn"), "item/commandExecution/requestApproval",
                    json!({"itemId":"c","command":"make","cwd":"/work"})),
                json!({"jsonrpc":"2.0","method":"item/started","params":{
                    "turnId":"earlier-turn","item":{"id":"patch","type":"fileChange","changes":changes}
                }}),
                request("change", json!("earlier-turn"), "item/fileChange/requestApproval",
                    json!({"itemId":"patch"})),
                request("call", json!("earlier-turn"), "item/tool/call",
                    json!({"callId":"t","tool":"file_edit","arguments":{}})),
                request("no-turn", Value::Null, "item/commandExecution/requestApproval",
                    json!({"itemId":"n","command":"make","cwd":"/work"})),
                // This turn's, about an item only the earlier one showed.
                json!({"jsonrpc":"2.0","id":"unshown","method":"item/fileChange/requestApproval",
                    "params":{"itemId":"patch"}}),
            ]),
            refused("command"),
            refused("change"),
            refused("call"),
            refused("no-turn"),
            answered("unshown", "decline", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    assert!(ran.questions().is_empty());
    let done = ran.result.as_ref().expect("the turn completes");
    assert_eq!(done.tool_calls_count, 0);
    assert_eq!(
        ran.recorded("installed_program_action").await.len(),
        1,
        "only this turn's own request is in its record"
    );
}

/// An agent Codex starts for the turn works on a thread of its own: its
/// command is this turn's to ask about, its words are not the reply, and
/// what it still has going when the turn ends is stopped.
#[tokio::test]
async fn an_agent_codex_starts_asks_through_the_turn_and_ends_with_it() {
    let started = |thread: &str, turn: &str| {
        json!({"jsonrpc":"2.0","method":"turn/started","params":{
            "threadId":thread,"turn":{"id":turn,"rootTurnId":"fake-turn"}
        }})
    };
    let mut finishing = vec![
        json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{
            "threadId":"agent-thread","turnId":"agent-turn","delta":"to the lead"
        }}),
        json!({"jsonrpc":"2.0","method":"item/completed","params":{
            "threadId":"agent-thread","turnId":"agent-turn","item":{"id":"c","type":"commandExecution"}
        }}),
    ];
    finishing.extend(successful_turn_notifications());
    let asked_to = |method: &str, params: Value| {
        json!({
            "receive":{"method":method,"params":params},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
        })
    };
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once)],
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([
                started("fake-thread", "fake-turn"),
                started("agent-thread", "agent-turn"),
                json!({"jsonrpc":"2.0","method":"rawResponseItem/completed","params":{
                    "threadId":"agent-thread","turnId":"agent-turn","item":{
                        "type":"function_call","name":"exec_command","call_id":"c","arguments":"{\"cmd\":\"make\"}"
                    }
                }}),
                json!({"jsonrpc":"2.0","id":"command","method":"item/commandExecution/requestApproval","params":{
                    "threadId":"agent-thread","turnId":"agent-turn","itemId":"c","command":"make","cwd":"/work"
                }}),
            ]),
            answered("command", "accept", finishing),
            asked_to("turn/interrupt", json!({"threadId":"agent-thread","turnId":"agent-turn"})),
            asked_to("thread/backgroundTerminals/clean", json!({"threadId":"agent-thread"})),
            asked_to("thread/backgroundTerminals/clean", json!({"threadId":"fake-thread"})),
        ]}))
    }
    .run()
    .await;
    assert_eq!(
        ran.questions(),
        [("shell".to_owned(), json!({"command":"make","cwd":"/work"}))]
    );
    assert_eq!(
        ran.result.as_ref().expect("the turn completes").response,
        "done"
    );
    assert_eq!(ran.frames.len(), 6, "{:?}", ran.frames);
    let items = ran.recorded("installed_program_item").await;
    assert!(
        items
            .iter()
            .any(|kept| kept["item"]["codex_thread_id"] == "agent-thread"
                && kept["item"]["item"]["type"] == "commandExecution"),
        "{items:?}"
    );
}

/// A conversation goes on with its Codex thread while the thread's tools
/// and settings are what the session now gives. One started under other
/// grants is left for a new one, since Codex keeps what a loaded thread
/// started with.
#[tokio::test]
async fn a_thread_started_under_other_grants_is_not_resumed() {
    let run = |opening: Value, kept_thread, read_only_paths, same_server| {
        Scripted {
            same_server,
            dispatcher: attended_workspace(permissions(&["*"], &[])),
            reach: swage_sandbox::SandboxConfig {
                read_only_paths,
                ..workspace_reach()
            },
            kept_thread,
            ..Scripted::new(json!({"keepOpen":true,"steps":[
                opening,
                turn_sending(successful_turn_notifications()),
            ]}))
        }
        .run()
    };
    let first = run(opening(), None, Vec::new(), true).await;
    first.result.as_ref().expect("the first turn completes");
    let kept = {
        let db = first.storage.db.lock().await;
        let kept = db.program_conversations.values().next().cloned().unwrap();
        Some((kept.id, kept.setup))
    };

    let resumed = json!({
        "receive":{"method":"thread/resume","params":{
            "threadId":"fake-thread","permissions":PROFILE,
            "config":{"permissions":{PROFILE:{"filesystem":{"/work":"write"}}}}
        }},
        "send":opening()["send"]
    });
    let same = run(resumed, kept.clone(), Vec::new(), true).await;
    same.result.as_ref().expect("the thread is resumed");

    let narrowed = json!({
        "receive":{"method":"thread/start","params":{
            "config":{"permissions":{PROFILE:{"filesystem":{"/work":"write","/work/reference":"read"}}}}
        }},
        "send":opening()["send"]
    });
    let reference = vec!["/work/reference".into()];
    let changed = run(narrowed, kept.clone(), reference, true).await;
    changed.result.as_ref().expect("a new thread is started");

    // Nor is one gone on with that an app server which has since stopped had
    // started.
    let raw = json!({
        "receive":{"method":"thread/start","params":{"experimentalRawEvents":true}},
        "send":opening()["send"]
    });
    let restarted = run(raw, kept, Vec::new(), false).await;
    restarted.result.as_ref().expect("a new thread is started");
    assert_eq!(restarted.attempts().len(), 1, "it was not asked for first");
}

/// A Codex that does not say its thread runs under the session's
/// permissions is given nothing to do.
#[tokio::test]
async fn a_codex_that_does_not_take_the_session_s_permissions_is_given_no_turn() {
    let ran = Scripted::new(json!({"steps":[{
        "receive":{"method":"thread/start"},
        "send":[{"jsonrpc":"2.0","id":"$request_id","result":{
            "thread":{"id":"fake-thread"},"activePermissionProfile":null
        }}]
    }]}))
    .run()
    .await;
    let refused = ran.result.expect_err("no turn is started").to_string();
    assert!(
        refused.contains("did not take the session's permissions"),
        "{refused}"
    );
    assert_eq!(ran.frames.len(), 1);
}

/// The text a person was shown before Codex failed is kept with the
/// failure, and so is a message Codex sent whole after one it streamed.
#[tokio::test]
async fn a_failed_codex_turn_keeps_the_reply_it_showed() {
    let ran = Scripted::new(json!({"steps":[
        opening(),
        turn_sending([
            json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"itemId":"one","delta":"half "}}),
            json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"id":"one","type":"agentMessage","text":"half "}}}),
            json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{"id":"two","type":"agentMessage","text":"a reply"}}}),
            json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"failed","error":{"message":"overloaded"}}}}),
        ]),
    ]}))
    .run()
    .await;
    assert!(ran.result.is_err());
    assert_eq!(ran.shown(), "half \n\na reply");
    let turn = ran.turn().await;
    assert_eq!(turn.state, TurnState::Failed);
    assert_eq!(turn.assistant_response.as_deref(), Some("half \n\na reply"));
}

fn schema_config() -> AgentConfig {
    workspace_config().with_output_schema(json!({"type":"object","required":["result"]}), 1)
}

/// Views are shown each attempt as it is written, and told where the
/// reply starts again; the accepted attempt alone is kept. A turn stopped
/// in a retry keeps the text of the attempts it made.
#[tokio::test]
async fn a_reply_retried_against_its_schema_keeps_only_the_accepted_attempt() {
    let attempt = |turn: &str, text: &str| {
        vec![
            json!({"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":turn}}}),
            json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":text}}),
        ]
    };
    let ended = |turn: &str| json!({"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":turn,"status":"completed"}}});
    let refused = {
        let mut send = attempt("first", "not json");
        send.push(ended("first"));
        json!({"receive":{"method":"turn/start"},"send":send})
    };
    let accepted = {
        let mut send = attempt("second", r#"{"result":true}"#);
        send.push(ended("second"));
        json!({"receive":{"method":"turn/start"},"send":send})
    };
    let ran = Scripted {
        config: schema_config(),
        ..Scripted::new(json!({"keepOpen":true,"steps":[opening(), refused, accepted]}))
    }
    .run()
    .await;
    ran.result.as_ref().expect("the retry is accepted");
    let written: Vec<_> = ran
        .events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Token { content } => Some(content.as_str()),
            AgentEvent::OutputSchemaRetry { .. } => Some("retry"),
            _ => None,
        })
        .collect();
    assert_eq!(written, ["not json", "retry", r#"{"result":true}"#]);
    assert_eq!(
        ran.turn().await.assistant_response.as_deref(),
        Some(r#"{"result":true}"#)
    );

    let mut asking = attempt("second", "still ");
    asking.push(command_request("command", "make"));
    let ran = Scripted {
        config: schema_config(),
        dispatcher: attended_workspace(asked_about()),
        stops_at_an_open_question: true,
        ..Scripted::new(json!({"steps":[
            opening(),
            refused,
            {"receive":{"method":"turn/start"},"send":asking},
            {"receive":{"method":"turn/interrupt","params":{"turnId":"second"}},"send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]},
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    assert_eq!(
        ran.turn().await.assistant_response.as_deref(),
        Some("not jsonstill ")
    );
    assert_eq!(ran.shown(), "not jsonstill ");
}

/// Codex says what one call of the model took.
fn call_took(input: u32, output: u32) -> Value {
    json!({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{
        "tokenUsage":{
            "last":{"inputTokens":input,"outputTokens":output,
                "cachedInputTokens":input / 2,"cacheWriteInputTokens":input / 10},
            // Of the thread's whole life, and not the turn's: it grows with
            // every call.
            "total":{"inputTokens":9000 + input,"outputTokens":900 + output}
        }
    }})
}

/// Codex thread `fake-thread` resumed, which it holds as another model's.
fn resumed_as(model: &str) -> Value {
    json!({
        "receive":{"method":"thread/resume","params":{"threadId":"fake-thread"}},
        "send":[{"jsonrpc":"2.0","id":"$request_id","result":{
            "thread":{"id":"fake-thread"},"model":model,"modelProvider":"openai","reasoningEffort":"high"
        }}]
    })
}

/// A conversation goes on with its Codex thread when the person picks
/// another model for it, and the turn is answered by the one they picked,
/// under the instructions as they stand now.
#[tokio::test]
async fn a_model_changed_mid_conversation_answers_the_next_turn() {
    let context = || {
        vec![
            ChatMessage::new(Role::System, "Be brief."),
            ChatMessage::new(Role::User, "scripted turn"),
        ]
    };
    let first = Scripted {
        context: context(),
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending(successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    let kept = {
        let db = first.storage.db.lock().await;
        let kept = db.program_conversations.values().next().cloned().unwrap();
        Some((kept.id, kept.setup))
    };
    let mut turn = turn_sending(successful_turn_notifications());
    turn["receive"]["params"] = json!({
        "model":"fake-codex",
        "collaborationMode":{"mode":"default","settings":{
            "model":"fake-codex",
            // The thread's own is another model's.
            "reasoning_effort":null,
            "developer_instructions":"Be brief."
        }}
    });
    let ran = Scripted {
        context: context(),
        kept_thread: kept,
        ..Scripted::new(json!({"keepOpen":true,"steps":[resumed_as("another-model"), turn]}))
    }
    .run()
    .await;
    ran.result.as_ref().expect("the turn completes");
    assert!(ran.events.iter().any(|event| matches!(
        event,
        AgentEvent::RuntimeModelServed { model, .. } if model.model_id == "fake-codex"
    )));
}

/// Codex answers for a thread it goes on with with the effort of the turn
/// before, chosen for that turn alone. One that chooses none is run at the
/// level Codex is set up with, or at the model's own.
#[tokio::test]
async fn an_effort_chosen_for_one_turn_does_not_stay_for_the_next() {
    let first = Scripted::new(json!({"keepOpen":true,"steps":[
        opening(),
        turn_sending(successful_turn_notifications()),
    ]}))
    .run()
    .await;
    let kept = {
        let db = first.storage.db.lock().await;
        db.program_conversations.values().next().cloned().unwrap()
    };
    for set_up in [Value::Null, json!("low")] {
        let mut turn = turn_sending(successful_turn_notifications());
        turn["receive"]["params"] = json!({
            "collaborationMode":{"settings":{"reasoning_effort":set_up}}
        });
        let ran = Scripted {
            kept_thread: Some((kept.id.clone(), kept.setup.clone())),
            started_with: json!({"model":"fake-codex","reasoningEffort":set_up}),
            // The thread is answered for at "high".
            ..Scripted::new(json!({"keepOpen":true,"steps":[resumed_as("fake-codex"), turn]}))
        }
        .run()
        .await;
        ran.result.as_ref().expect("the turn completes");
    }
}

/// A Codex thread that starts part-way through a conversation is told what
/// was done in it, each tool with what it returned.
#[tokio::test]
async fn a_new_codex_thread_is_told_which_tools_ran_and_what_they_returned() {
    let mut context = vec![ChatMessage::new(Role::User, "Take a note.")];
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
    context.push(ChatMessage::new(Role::User, "scripted turn"));
    let ran = Scripted {
        context,
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending(successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    ran.result.as_ref().expect("the turn completes");
    let handed = prepared(&ran.events);
    let told = handed[0]["instructions"].as_str().unwrap();
    for part in ["Take a note.", "milk", "kept as note 7"] {
        assert!(told.contains(part), "{told}");
    }
}

/// Every call of the model a turn makes is counted, and a turn that failed
/// or was stopped took what its calls took all the same.
#[tokio::test]
async fn a_turn_s_tokens_are_those_of_all_its_model_calls_however_it_ends() {
    let calls = || vec![call_took(100, 10), call_took(150, 20)];
    let completed = calls()
        .into_iter()
        .chain(successful_turn_notifications())
        .collect::<Vec<_>>();
    let failed = calls()
        .into_iter()
        .chain([json!({"jsonrpc":"2.0","method":"turn/completed","params":{
            "turn":{"id":"fake-turn","status":"failed","error":{"message":"overloaded"}}
        }})])
        .collect::<Vec<_>>();
    let stopped = calls()
        .into_iter()
        .chain([command_request("command", "make")])
        .collect::<Vec<_>>();
    for (events, then, state) in [
        (completed, Vec::new(), TurnState::Completed),
        (failed, Vec::new(), TurnState::Failed),
        (stopped, vec![interrupted()], TurnState::Cancelled),
    ] {
        let mut steps = vec![opening(), turn_sending(events)];
        steps.extend(then);
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            stops_at_an_open_question: true,
            ..Scripted::new(json!({"keepOpen":state == TurnState::Completed,"steps":steps}))
        }
        .run()
        .await;
        let turn = ran.turn().await;
        assert_eq!(turn.state, state);
        assert_eq!(
            (turn.input_tokens, turn.output_tokens),
            (Some(250), Some(30)),
            "a turn that ended {state:?}"
        );
        let db = ran.storage.db.lock().await;
        let of_each: Vec<_> = db
            .prompt_cache_observations
            .iter()
            .map(|call| {
                (
                    call.input_tokens,
                    call.cache_read_tokens,
                    call.cache_write_tokens,
                )
            })
            .collect();
        assert_eq!(
            of_each,
            [
                (Some(100), Some(50), Some(10)),
                (Some(150), Some(75), Some(15))
            ]
        );
        // What the turn's cost is worked out from.
        let costed = ran.events.iter().find_map(|event| match event {
            AgentEvent::TurnCompleted {
                input_tokens,
                cached_input,
                ..
            } => Some((*input_tokens, *cached_input)),
            _ => None,
        });
        assert_eq!(
            costed,
            (state == TurnState::Completed).then_some((
                Some(250),
                CachedInput {
                    read: 125,
                    written: 25,
                    written_for_longer: 0
                }
            ))
        );
    }
}

/// A total that leaves a call out would read as the whole of what the request
/// took, so there is none.
#[tokio::test]
async fn a_request_with_a_call_that_left_its_tokens_out_shows_no_total() {
    let left_out = json!({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{}});
    for (then, total) in [(Vec::new(), true), (vec![left_out], false)] {
        let mut events = vec![call_took(100, 10)];
        events.extend(then);
        events.extend(successful_turn_notifications());
        let scenario = json!({"keepOpen":true,"steps":[opening(), turn_sending(events)]});
        let ran = Scripted::new(scenario).run().await;
        assert_eq!(ran.turn().await.input_tokens.is_some(), total);
        assert_eq!(ran.attempts()[0].usage.is_some(), total);
    }
}

/// Serves the person's message as `rewritten`, or takes it out.
struct RewritesTheMessage {
    rewritten: Option<&'static str>,
}

#[async_trait::async_trait]
impl ModelCallSteps for RewritesTheMessage {
    async fn before(&self, _: usize, mut messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        messages.retain(|message| message.role() != Role::User);
        messages.extend(
            self.rewritten
                .map(|text| ChatMessage::new(Role::User, text)),
        );
        messages
    }

    fn serves_after(&self) -> bool {
        false
    }

    async fn after(&self, _: usize, reply: ModelReply, _: ReplyCalls) -> ModelReply {
        reply
    }
}

/// What a step before the model call makes of the person's message is what
/// Codex is asked. One taken out is not put back.
#[tokio::test]
async fn codex_is_asked_what_the_steps_before_the_call_left_of_the_message() {
    let run = |rewritten, scenario| {
        Scripted {
            context: vec![ChatMessage::new(Role::User, "scripted turn")],
            model_call_steps: Some(Arc::new(RewritesTheMessage { rewritten })),
            ..Scripted::new(scenario)
        }
        .run()
    };
    let mut turn = turn_sending(successful_turn_notifications());
    turn["receive"]["params"]["input"] = json!([{"type":"text","text":"without the address"}]);
    let ran = run(
        Some("without the address"),
        json!({"keepOpen":true,"steps":[opening(), turn]}),
    )
    .await;
    assert_eq!(ran.result.expect("the turn completes").response, "done");

    let ran = run(None, json!({"steps":[]})).await;
    let refused = ran.result.expect_err("nothing is asked").to_string();
    assert!(refused.contains("left nothing for the model"), "{refused}");
    assert!(ran.frames.is_empty());
}

/// Fails after the model call, as a step the turn requires.
struct FailsAfter(Arc<crate::turn_graph::steps::StepFailurePolicy>);

#[async_trait::async_trait]
impl ModelCallSteps for FailsAfter {
    async fn before(&self, _: usize, messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        messages
    }

    fn serves_after(&self) -> bool {
        true
    }

    async fn after(&self, _: usize, reply: ModelReply, _: ReplyCalls) -> ModelReply {
        self.0.stop("the check failed".to_owned());
        reply
    }
}

#[tokio::test]
async fn a_codex_reply_a_required_step_failed_on_is_neither_shown_nor_kept() {
    let policy = Arc::new(crate::turn_graph::steps::StepFailurePolicy::default());
    let mut events = vec![
        json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"unchecked"}}),
    ];
    events.extend(successful_turn_notifications());
    let ran = Scripted {
        model_call_steps: Some(Arc::new(FailsAfter(Arc::clone(&policy)))),
        step_failures: Some(policy),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending(events),
            {
                "receive":{"method":"thread/backgroundTerminals/clean"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
            },
        ]}))
    }
    .run()
    .await;
    assert!(matches!(
        ran.result,
        Err(AgentError::RequiredStepFailed(ref why)) if why == "the check failed"
    ));
    assert_eq!(ran.shown(), "");
    let kept = ran.turn().await.assistant_response.unwrap_or_default();
    assert!(!kept.contains("unchecked"), "{kept}");
}

/// What Codex does itself is shown and recorded as the calls of the
/// session's tools it amounts to, and the request that led to it as sent.
#[tokio::test]
async fn what_codex_does_itself_is_shown_and_recorded_as_calls() {
    let item =
        |method: &str, item: Value| json!({"jsonrpc":"2.0","method":method,"params":{"item":item}});
    let events = [
        item(
            "item/started",
            json!({"id":"c","type":"commandExecution","command":"make","cwd":"/work","status":"inProgress"}),
        ),
        item(
            "item/completed",
            json!({"id":"c","type":"commandExecution","command":"make","cwd":"/work",
                "status":"failed","aggregatedOutput":"no rule","exitCode":2,"durationMs":40}),
        ),
        item(
            "item/completed",
            json!({"id":"s","type":"webSearch","query":"make","status":"completed"}),
        ),
        item("item/completed", json!({"id":"r","type":"reasoning"})),
    ]
    .into_iter()
    .chain(successful_turn_notifications());
    let ran = Scripted::new(json!({"keepOpen":true,"steps":[opening(), turn_sending(events)]}))
        .run()
        .await;
    assert_eq!(
        ran.result
            .as_ref()
            .expect("the turn completes")
            .tool_calls_count,
        2
    );
    let calls: Vec<_> = ran
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap()
        .into_iter()
        .map(|call| (call.tool, call.provider_round))
        .collect();
    assert_eq!(
        calls,
        [("shell".to_owned(), 1), ("web_search".to_owned(), 1)]
    );
    let ended: Vec<_> = ran
        .events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolEnd { call_id, .. } => Some(call_id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ended, ["c", "s"]);
    let attempts = ran.attempts();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].outcome, ProviderAttemptOutcome::Succeeded);
    assert_eq!(attempts[0].route_id, ATTEMPT_ROUTE);
}

fn raw(item: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"rawResponseItem/completed","params":{"item":item}})
}

/// Codex announces no item for a command its sandbox stopped, nor for a patch
/// it could not apply. Each is shown and recorded once, as a call that
/// failed, beside what Codex announces.
#[tokio::test]
async fn what_codex_s_sandbox_stopped_is_shown_and_recorded_as_a_call() {
    let call = |id: &str, cmd: &str| {
        raw(
            json!({"type":"function_call","name":"exec_command","call_id":id,
            "arguments":json!({"cmd":cmd,"workdir":"/work"}).to_string()}),
        )
    };
    let answer = |id: &str, output: &str| {
        raw(json!({"type":"function_call_output","call_id":id,"output":output}))
    };
    let item = |method: &str| {
        json!({"jsonrpc":"2.0","method":method,"params":{
            "item":{"id":"ran","type":"commandExecution","command":"ls","status":"completed"}
        }})
    };
    let mut events = vec![
        call("ran", "ls"),
        item("item/started"),
        item("item/completed"),
        answer("ran", "a"),
        call("stopped", "cat /home/me/.ssh/id"),
        answer("stopped", "Permission denied"),
        raw(
            json!({"type":"custom_tool_call","name":"apply_patch","call_id":"patch",
            "input":"*** Begin Patch\n*** Update File: a.rs\n*** Add File: b.rs\n*** End Patch"}),
        ),
        raw(json!({"type":"custom_tool_call_output","call_id":"patch","output":"no such lines"})),
        // Does nothing on the machine.
        raw(json!({"type":"function_call","name":"update_plan","call_id":"plan","arguments":"{}"})),
        answer("plan", "Plan updated"),
    ];
    events.extend(successful_turn_notifications());
    let ran = Scripted::new(json!({"steps":[opening(), turn_sending(events)]}))
        .run()
        .await;
    let sent = ran.result.as_ref().expect("the turn completes");
    assert_eq!(sent.tool_calls_count, 3);
    let calls = ran
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    let command_of = |arguments: &str| {
        let arguments: Value = serde_json::from_str(arguments).unwrap();
        arguments["command"].as_str().map(str::to_owned)
    };
    let calls: Vec<_> = calls
        .iter()
        .map(|call| {
            (
                call.tool.as_str(),
                command_of(&call.arguments),
                call.status.as_deref().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        calls,
        [
            ("shell", Some("ls".to_owned()), "success"),
            ("shell", Some("cat /home/me/.ssh/id".to_owned()), "error"),
            ("file_write", None, "error"),
        ]
    );
    let recorded = ran.recorded("installed_program_item").await;
    let named = |name: &str| {
        let mut items = recorded.iter().map(|kept| &kept["item"]["item"]);
        let found = items.find(|item| item["name"] == name);
        found.expect("it is in the record").clone()
    };
    assert_eq!(named("exec_command")["output"], "Permission denied");
    assert_eq!(named("update_plan")["output"], "Plan updated");
    assert!(ran.recorded("turn_record_degraded").await.is_empty());
}

/// A Codex that says nothing of what passes between it and its model leaves
/// the record without what its sandbox stopped, and the record says so.
#[tokio::test]
async fn a_codex_that_tells_less_than_it_did_leaves_a_record_that_says_so() {
    let mut events = vec![json!({"jsonrpc":"2.0","method":"item/completed","params":{
        "item":{"id":"ran","type":"commandExecution","command":"ls","status":"completed"}
    }})];
    events.extend(successful_turn_notifications());
    let ran = Scripted::new(json!({"steps":[opening(), turn_sending(events)]}))
        .run()
        .await;
    ran.result.as_ref().expect("the turn completes");
    let lacks = ran.recorded("turn_record_degraded").await;
    assert_eq!(lacks.len(), 1, "{lacks:?}");
    assert_eq!(lacks[0]["record"], "commands_codex_s_sandbox_stopped");
}

fn started_command(id: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"item/started","params":{
        "item":{"id":id,"type":"commandExecution","command":id,"status":"inProgress"}
    }})
}

/// The turn's one call, a command, by how it is recorded to have ended, and
/// the item it was recorded from.
async fn one_command(ran: &Ran) -> (swage_storage::model::ToolCallRecord, Value) {
    let mut calls = ran
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    let mut items: Vec<_> = ran
        .recorded("installed_program_item")
        .await
        .into_iter()
        .map(|kept| kept["item"]["item"].clone())
        .filter(|item| item["type"] == "commandExecution")
        .collect();
    assert_eq!((calls.len(), items.len()), (1, 1), "{calls:?} {items:?}");
    (calls.remove(0), items.remove(0))
}

/// Codex says no more of a command that is still running when its turn
/// completes, so the turn has it as it was left.
#[tokio::test]
async fn a_command_left_running_is_cancelled_with_a_completed_turn() {
    let mut events = vec![
        started_command("make serve"),
        raw(json!({"type":"function_call_output","call_id":"make serve","output":"still running"})),
    ];
    events.extend(successful_turn_notifications());
    let ran = Scripted::new(json!({"steps":[
        opening(),
        turn_sending(events),
        commands_stopped("fake-thread"),
    ]}))
    .run()
    .await;
    let sent = ran.result.as_ref().expect("the turn completes");
    assert_eq!(sent.tool_calls_count, 1);
    let (call, item) = one_command(&ran).await;
    assert_eq!(
        call.status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
    assert!(call.result.unwrap().contains("still running"));
    assert_eq!(item["status"], "inProgress");
    assert_eq!(item["output"], "still running");
}

/// A command that Codex does not say it stopped may still be running, and is
/// not shown as though it were not.
#[tokio::test]
async fn a_command_codex_would_not_stop_is_shown_as_one_that_may_go_on() {
    let mut events = vec![started_command("make serve")];
    events.extend(successful_turn_notifications());
    let mut steps = vec![opening(), turn_sending(events)];
    steps.extend(vec![
        json!({
            "receive":{"method":"thread/backgroundTerminals/clean"},
            "send":[{"jsonrpc":"2.0","id":"$request_id","error":{"code":-32603,"message":"busy"}}]
        });
        4
    ]);
    let ran = Scripted::new(json!({"steps":steps})).run().await;
    ran.result.as_ref().expect("the turn completes");
    let (call, _) = one_command(&ran).await;
    let execution = call.execution.unwrap();
    assert_eq!(
        call.status.as_deref(),
        Some(swage_storage::store::INTERRUPTED_TOOL_STATUS)
    );
    assert_eq!(execution.completion, ToolCompletion::Unknown);
    assert_eq!(
        swage_agent::repeated_failures::attempt(call.status.as_deref().unwrap(), call.execution),
        None,
        "nothing says that it failed"
    );
    let result = call.result.unwrap();
    assert!(result.contains("may still be running"), "{result}");
    let kept = ran.recorded("installed_program_not_stopped").await;
    assert_eq!(kept[0]["commands_on_threads"], json!(["fake-thread"]));
}

/// A gateway that is shutting down waits for nothing Codex says, so it does not
/// know that a command it cut off was stopped, and does not say so.
#[tokio::test]
async fn a_command_cut_off_as_the_gateway_stops_is_not_shown_as_stopped() {
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        stops_at_an_open_question: true,
        shuts_down: true,
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([started_command("make serve"), command_request("command", "ls")]),
            interrupted(),
        ]}))
    }
    .run()
    .await;
    assert_eq!(ran.turn().await.state, TurnState::Interrupted);
    let (call, _) = one_command(&ran).await;
    assert_eq!(call.execution.unwrap().completion, ToolCompletion::Unknown);
    assert!(call.result.unwrap().contains("may still be running"));
}

/// A command that failed as Codex was asked to stop it is shown as failed
/// where Codex does not say that it stopped anything.
#[tokio::test]
async fn a_command_that_fails_while_codex_refuses_to_stop_it_is_not_shown_as_cancelled() {
    let mut events = vec![started_command("make")];
    events.extend(successful_turn_notifications());
    let refuses = json!({
        "receive":{"method":"thread/backgroundTerminals/clean"},
        "send":[{"jsonrpc":"2.0","id":"$request_id","error":{"code":-32603,"message":"busy"}}]
    });
    let mut first = refuses.clone();
    first["send"].as_array_mut().unwrap().insert(
        0,
        json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{
            "id":"make","type":"commandExecution","command":"make","status":"failed","exitCode":2
        }}}),
    );
    let mut steps = vec![opening(), turn_sending(events), first];
    steps.extend(vec![refuses; 3]);
    let ran = Scripted::new(json!({"steps":steps})).run().await;
    ran.result.as_ref().expect("the turn completes");
    let (call, item) = one_command(&ran).await;
    assert_eq!(item["exitCode"], 2);
    assert_ne!(
        call.status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
    assert_eq!(call.execution.unwrap().outcome, ToolOutcome::Failed);
}

/// Codex tells how several commands failed only as its turn is being ended,
/// and an early one of them reaches the limit on a call that keeps failing.
/// The turn ends for that, with what Codex said of them all on its record.
#[tokio::test]
async fn what_codex_tells_past_the_limit_is_recorded_all_the_same() {
    let ids = ["1", "2", "3", "4", "5"];
    let command = |id: &str, status: &str, exit_code: Option<i32>| {
        json!({"id":id,"type":"commandExecution","command":"make","status":status,
            "exitCode":exit_code})
    };
    let mut events: Vec<_> = ids
        .iter()
        .map(|id| {
            json!({"jsonrpc":"2.0","method":"item/started","params":{
                "item":command(id, "inProgress", None)}})
        })
        .collect();
    events.extend(successful_turn_notifications());
    let refuses = json!({
        "receive":{"method":"thread/backgroundTerminals/clean"},
        "send":[{"jsonrpc":"2.0","id":"$request_id","error":{"code":-32603,"message":"busy"}}]
    });
    let mut first = refuses.clone();
    first["send"].as_array_mut().unwrap().splice(
        0..0,
        ids.iter().map(|id| {
            json!({"jsonrpc":"2.0","method":"item/completed","params":{
                "item":command(id, "failed", Some(2))}})
        }),
    );
    let mut steps = vec![opening(), turn_sending(events), first];
    steps.extend(vec![refuses; 3]);
    let scripted = Scripted::new(json!({"steps":steps}));
    let ran = Scripted {
        config: AgentConfig {
            approval_prompts_enabled: false,
            ..scripted.config.clone()
        },
        ..scripted
    }
    .run()
    .await;
    assert!(
        matches!(ran.result, Err(AgentError::RepeatedToolFailure(_))),
        "{:?}",
        ran.result
    );
    let calls = ran
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), ids.len());
    for call in calls {
        assert_eq!(call.status.as_deref(), Some("error"), "{call:?}");
        assert_eq!(call.execution.unwrap().outcome, ToolOutcome::Failed);
    }
}

/// The reply is whole, and the turn still waits for Codex to stop a command:
/// a Stop then is one the person was told of as taken, so the turn ends as
/// stopped and keeps the reply.
#[tokio::test]
async fn a_stop_in_the_last_moments_of_a_turn_ends_it_as_stopped() {
    let mut events = vec![started_command("make serve")];
    events.extend(successful_turn_notifications());
    let mut slow = commands_stopped("fake-thread");
    slow["send"]
        .as_array_mut()
        .unwrap()
        .insert(0, json!({"wait_ms":800}));
    let cancellation = CancellationToken::new();
    let stopping = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        stopping.cancel();
    });
    let ran = Scripted {
        cancellation,
        ..Scripted::new(json!({"steps":[opening(), turn_sending(events), slow]}))
    }
    .run()
    .await;
    assert!(
        matches!(ran.result, Err(AgentError::Cancelled)),
        "{:?}",
        ran.result
    );
    let turn = ran.turn().await;
    assert_eq!(turn.state, TurnState::Cancelled);
    assert_eq!(turn.assistant_response.as_deref(), Some("done"));
    let messages = ran.storage.db.lock().await.messages.clone();
    let replies = messages
        .iter()
        .filter(|message| message.role == Role::Assistant);
    assert_eq!(replies.count(), 1, "{messages:?}");
    let (call, _) = one_command(&ran).await;
    assert_eq!(
        call.status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
}

/// The session goes on from a turn whose reply could not be written, nor that
/// it had failed, once the store takes writes again. Nobody saw its answer
/// kept, so it is a turn that failed.
#[tokio::test]
async fn a_turn_whose_reply_could_not_be_written_is_not_settled_as_completed() {
    let ran = Scripted {
        refuses_writes: true,
        ..Scripted::new(json!({"steps":[opening(), turn_sending(successful_turn_notifications())]}))
    }
    .run()
    .await;
    let error = ran.result.as_ref().expect_err("the reply is not written");
    assert!(error.to_string().contains("reply write"), "{error}");
    assert!(!ran.turn().await.state.is_terminal());

    ran.storage.allow_failure_message_writes();
    let error = swage_core::GatewayError::ConfigError(error.to_string());
    crate::turn::turn_release::hand_off(&ran.state, ran.owner, Some(&error)).await;
    let turn = ran.storage.db.lock().await.turns[&ran.turn_id].clone();
    assert_eq!(turn.state, TurnState::Failed);
}

/// What Codex says between being asked to stop and having stopped is the
/// turn's too: the last of its reply, what its model took, and a command
/// nobody had heard of until then.
#[tokio::test]
async fn what_codex_tells_as_it_stops_is_kept() {
    let says = |delta: &str| json!({"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"itemId":"m","delta":delta}});
    let count = json!({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{
        "total":{"totalTokens":78},"last":{"inputTokens":70,"outputTokens":8}
    }}});
    let mut stopping = interrupted();
    stopping["send"].as_array_mut().unwrap().splice(
        0..0,
        [
            says(" a reply"),
            started_command("make"),
            count.clone(),
            count,
            json!({"jsonrpc":"2.0","method":"turn/completed","params":{
                "turn":{"id":"fake-turn","status":"interrupted","error":null}
            }}),
        ],
    );
    let ran = Scripted {
        stops_after: Some(std::time::Duration::from_millis(300)),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([says("half")]),
            {"anyOrder":[
                stopping,
                commands_stopped("fake-thread"),
                commands_stopped("fake-thread"),
            ]},
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    let turn = ran.turn().await;
    assert_eq!(turn.state, TurnState::Cancelled);
    assert_eq!(turn.assistant_response.as_deref(), Some("half a reply"));
    assert_eq!((turn.input_tokens, turn.output_tokens), (Some(70), Some(8)));
    let (call, _) = one_command(&ran).await;
    assert_eq!(
        call.status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
}

/// As it interrupts a turn, Codex gives the thread's last count again, under
/// that turn's name even where the count is an earlier turn's.
#[tokio::test]
async fn a_stopped_turn_is_not_given_the_tokens_of_the_turn_before() {
    let probe =
        Scripted::new(json!({"steps":[opening(), turn_sending(successful_turn_notifications())]}))
            .run()
            .await;
    let db = probe.storage.db.lock().await;
    let kept = db.program_conversations.values().next().cloned().unwrap();
    drop(db);
    let mut stopping = interrupted();
    stopping["send"].as_array_mut().unwrap().insert(
        0,
        json!({"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{"tokenUsage":{
            "total":{"totalTokens":1100},"last":{"inputTokens":1000,"outputTokens":100}
        }}}),
    );
    let ran = Scripted {
        kept_thread: Some((kept.id, kept.setup)),
        stops_after: Some(std::time::Duration::from_millis(300)),
        ..Scripted::new(json!({"steps":[
            {
                "receive":{"method":"thread/resume"},
                "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
            },
            turn_sending([]),
            {"anyOrder":[
                stopping,
                commands_stopped("fake-thread"),
                commands_stopped("fake-thread"),
            ]},
        ]}))
    }
    .run()
    .await;
    let turn = ran.turn().await;
    assert_eq!(turn.state, TurnState::Cancelled);
    assert_eq!((turn.input_tokens, turn.output_tokens), (None, None));
}

/// A gateway that shuts down may be gone before Codex answers for the turn it
/// was asked for. What it has told of one by then is that turn's, and the
/// record says that it may go on.
#[tokio::test]
async fn a_turn_codex_was_slow_to_say_it_began_is_on_the_record_of_a_shutdown() {
    let started =
        |method: &str, params: Value| json!({"jsonrpc":"2.0","method":method,"params":params});
    let on = |mut params: Value| {
        params["threadId"] = "fake-thread".into();
        params["turnId"] = "late-turn".into();
        params
    };
    let ran = Scripted {
        stops_after: Some(std::time::Duration::from_millis(300)),
        shuts_down: true,
        ..Scripted::new(json!({"steps":[
            opening(),
            {"receive":{"method":"turn/start"},"send":[
                started("turn/started", json!({"threadId":"fake-thread","turn":{"id":"late-turn"}})),
                started("item/agentMessage/delta", on(json!({"itemId":"m","delta":"so far"}))),
                started("item/started", on(json!({"item":{
                    "id":"make","type":"commandExecution","command":"make","status":"inProgress"
                }}))),
                {"wait_ms":700},
            ]},
        ]}))
    }
    .run()
    .await;
    let turn = ran.turn().await;
    assert_eq!(turn.state, TurnState::Interrupted);
    assert_eq!(turn.assistant_response.as_deref(), Some("so far"));
    let (call, _) = one_command(&ran).await;
    assert!(call.result.unwrap().contains("may still be running"));
    let kept = ran.recorded("installed_program_not_stopped").await;
    assert_eq!(kept[0]["turns"], json!(["late-turn"]), "{kept:?}");
}

/// Codex may say that it began a turn, and what that turn started, only once
/// the turn it was for has ended. It is all stopped then, and the record says
/// what was done.
#[tokio::test]
async fn what_a_turn_codex_began_late_started_is_stopped_and_recorded() {
    let storage = Arc::new(crate::test_support::MockStorage::new());
    let (state, session_id) =
        crate::test_support::make_state_with_storage(Vec::new(), Arc::clone(&storage)).await;
    let (client_side, server_side) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_side);
    let (server_read, server_write) = tokio::io::split(server_side);
    let client = AppServerClient::new(
        client_write,
        client_read,
        std::time::Duration::from_millis(300),
    );
    let started = |thread: &str, turn: Value| json!({"jsonrpc":"2.0","method":"turn/started","params":{"threadId":thread,"turn":turn}});
    let interrupt = |thread: &str, turn: &str| {
        json!({
            "receive":{"method":"turn/interrupt","params":{"threadId":thread,"turnId":turn}},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
        })
    };
    let scenario = json!({"steps":[
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"wait_ms":900},
                started("fake-thread", json!({"id":"late-turn"})),
                started("agent-thread", json!({"id":"agent-turn","rootTurnId":"late-turn"})),
                {"jsonrpc":"2.0","method":"item/completed","params":{
                    "threadId":"agent-thread","turnId":"agent-turn",
                    "item":{"id":"c","type":"commandExecution","command":"make","status":"completed"}
                }},
                {"jsonrpc":"2.0","method":"thread/tokenUsage/updated","params":{
                    "threadId":"agent-thread","turnId":"agent-turn",
                    "tokenUsage":{"last":{"inputTokens":20,"outputTokens":3}}
                }},
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"late-turn"}}}
            ]
        },
        {"anyOrder":[
            interrupt("fake-thread", "late-turn"),
            commands_stopped("fake-thread"),
            commands_stopped("fake-thread"),
            interrupt("agent-thread", "agent-turn"),
            commands_stopped("agent-thread"),
            commands_stopped("agent-thread"),
        ]}
    ]});
    let server = tokio::spawn(async move {
        swage_codex::fake::run_scenario(
            &scenario,
            tokio::io::BufReader::new(server_read),
            server_write,
        )
        .await
    });
    let turns = CodexTurns::default();
    let mut thread = Thread {
        client: client.clone(),
        id: "fake-thread".to_owned(),
        opened: Value::Null,
        events: client.subscribe_thread("fake-thread"),
        work: Work::default(),
        steering: super::steering::Steering::default(),
        held: Vec::new(),
        said: None,
        calls: ModelCalls::on("fake-thread", false),
        stop_asked: false,
        ended_since: Vec::new(),
        said_cut_off: false,
    };
    drop(turns.start(&client, "fake-thread", json!({})));
    // Codex is sent the request before the Stop, which would take it back.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let goes_on = stop_all(&turns, Some(&mut thread), &mut drop::<Heard>).await;
    assert!(goes_on.may_have_started);

    let calls = CallsOf {
        execution: TurnExecutionContext {
            session_id,
            thread_id: Uuid::new_v4(),
            turn_id: Uuid::new_v4(),
            topic_id: None,
        },
        provider_id: "test-codex".to_owned(),
        serving: "fake-codex".to_owned(),
    };
    let followed = follow_late_start(state, calls, turns.clone(), Some(thread), goes_on);
    tokio::time::timeout(std::time::Duration::from_secs(5), followed)
        .await
        .expect("the late turn is seen to");
    server.await.unwrap().expect("both turns are stopped");
    assert!(turns.goes_on().is_empty());
    let kept = storage.list_audit_events().await.unwrap();
    assert!(
        kept.iter()
            .any(|event| event.event_kind == "installed_program_item"
                && event.metadata["item"]["codex_thread_id"] == "agent-thread"),
        "{kept:?}"
    );
    let told = &storage.db.lock().await.prompt_cache_observations;
    let told: Vec<_> = told.iter().map(|call| call.input_tokens).collect();
    assert_eq!(told, [Some(20)]);
}

/// Codex is started for the turn that needs it, and one that hangs as it is
/// started keeps no turn from being stopped.
#[tokio::test]
async fn a_stop_while_codex_is_being_started_ends_the_turn_at_once() {
    let probe =
        Scripted::new(json!({"steps":[opening(), turn_sending(successful_turn_notifications())]}))
            .run()
            .await;
    let db = probe.storage.db.lock().await;
    let kept = db.program_conversations.values().next().cloned().unwrap();
    drop(db);
    let folder = tempfile::tempdir().unwrap();
    let program = folder.path().join("codex");
    swage_sandbox::fixtures::write_executable(&program, "#!/bin/sh\nexec sleep 60\n");
    let cancellation = CancellationToken::new();
    let stopping = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        stopping.cancel();
    });
    let ran = Scripted {
        cancellation,
        // Whether Codex still has it is asked of Codex before anything else.
        kept_thread: Some((kept.id, kept.setup)),
        starts: Some(program),
        ..Scripted::new(json!({"steps":[]}))
    }
    .run()
    .await;
    assert!(
        matches!(ran.result, Err(AgentError::Cancelled)),
        "{:?}",
        ran.result
    );
    assert_eq!(ran.turn().await.state, TurnState::Cancelled);
}

/// What Codex answers a request to stop a turn it has not begun yet, or that
/// is over.
fn nothing_to_interrupt() -> Value {
    json!({
        "receive":{"method":"turn/interrupt"},
        "send":[{"jsonrpc":"2.0","id":"$request_id","error":{
            "code":-32600,"message":"no active turn to interrupt"
        }}]
    })
}

/// `step`, with Codex saying `first` before it does what the step has it do.
fn saying_first(first: impl IntoIterator<Item = Value>, mut step: Value) -> Value {
    step["send"].as_array_mut().unwrap().splice(0..0, first);
    step
}

/// Codex begins a turn a moment after it has named it, and until then says
/// that there is none to stop. A Stop in that moment is asked for again until
/// Codex takes it.
#[tokio::test]
async fn a_stop_that_reaches_codex_before_its_turn_has_begun_is_asked_again() {
    let begun =
        json!({"jsonrpc":"2.0","method":"turn/started","params":{"turn":{"id":"fake-turn"}}});
    let mut asked = vec![nothing_to_interrupt(); 5];
    asked.push(saying_first([begun], nothing_to_interrupt()));
    asked.push(interrupted());
    asked.extend([
        commands_stopped("fake-thread"),
        commands_stopped("fake-thread"),
    ]);
    let ran = Scripted {
        stops_after: Some(std::time::Duration::from_millis(200)),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([]),
            {"anyOrder":asked},
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    assert_eq!(ran.turn().await.state, TurnState::Cancelled);
    let not_stopped = ran.recorded("installed_program_not_stopped").await;
    assert!(not_stopped.is_empty(), "{not_stopped:?}");
}

fn failed_command(id: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"item/completed","params":{"item":{
        "id":id,"type":"commandExecution","command":id,"status":"failed","exitCode":137
    }}})
}

fn turn_interrupted() -> Value {
    json!({"jsonrpc":"2.0","method":"turn/completed","params":{
        "turn":{"id":"fake-turn","status":"interrupted","error":null}
    }})
}

/// The requests to stop the turn and its commands, answered in whichever
/// order they come. Codex says `first` as it stops the turn.
fn stops_saying(first: impl IntoIterator<Item = Value>) -> Value {
    json!({"anyOrder":[
        saying_first(first, interrupted()),
        commands_stopped("fake-thread"),
        commands_stopped("fake-thread"),
    ]})
}

/// Codex tells of a command it ended for Swage as of one that failed. Where
/// access was taken away it is ended before the turn is, and is shown as
/// stopped all the same.
#[tokio::test]
async fn a_command_stopped_as_access_is_withdrawn_is_shown_as_cancelled() {
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        grants_change_at_a_question: true,
        reach_once_asked: Some(swage_sandbox::SandboxConfig {
            read_only_paths: vec!["/work/kept".into()],
            ..workspace_reach()
        }),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([started_command("make"), command_request("command", "ls")]),
            stops_saying([failed_command("make"), turn_interrupted()]),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::AccessWithdrawn)));
    let (call, item) = one_command(&ran).await;
    assert_eq!(item["exitCode"], 137);
    assert_eq!(
        call.status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
}

/// One that failed by itself before anybody stopped anything is still shown
/// as failed.
#[tokio::test]
async fn a_command_that_failed_before_the_stop_is_shown_as_failed() {
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        stops_at_an_open_question: true,
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([
                started_command("make"),
                failed_command("make"),
                command_request("command", "ls"),
            ]),
            stops_saying([turn_interrupted()]),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    let (call, _) = one_command(&ran).await;
    assert_eq!(call.execution.unwrap().outcome, ToolOutcome::Failed);
}

/// The turn may still be waiting for a call of its own to say how it stopped
/// when Codex says how its command ended.
#[tokio::test]
async fn a_command_stopped_while_the_turn_sees_a_call_out_is_shown_as_cancelled() {
    /// Has the turn stopped while it runs, and takes a while to say so.
    struct SlowToStop(CancellationToken);
    #[async_trait::async_trait]
    impl Tool for SlowToStop {
        fn name(&self) -> &str {
            "file_read"
        }

        fn description(&self) -> &str {
            "Test tool"
        }

        fn parameters(&self) -> Value {
            json!({ "type": "object" })
        }

        async fn execute(
            &self,
            _: Value,
            ctx: &dyn swage_tool::context::ToolContext,
        ) -> Result<Value, swage_core::ToolError> {
            let mut stop = ctx.call_stop().expect("the turn can stop it").attend();
            self.0.cancel();
            stop.raised().await;
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            stop.answered();
            Ok(json!("read"))
        }
    }
    let cancellation = CancellationToken::new();
    let ran = Scripted {
        dispatcher: ToolDispatcher::allow_all([
            Arc::new(SlowToStop(cancellation.clone())) as Arc<dyn Tool>
        ]),
        cancellation,
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([
                started_command("make"),
                json!({"jsonrpc":"2.0","id":"read","method":"item/tool/call","params":{
                    "tool":"file_read","callId":"read","arguments":{}
                }}),
            ]),
            stops_saying([failed_command("make"), turn_interrupted()]),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    let calls = ran
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    let command = calls.iter().find(|call| call.tool == "shell").unwrap();
    assert_eq!(
        command.status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
}

/// A command Codex shows no item for is known by the call its model made. The
/// answer to it, given while the turn is being stopped, is how it ended.
#[tokio::test]
async fn a_call_answered_as_the_turn_is_stopped_is_recorded_with_its_answer() {
    let call = json!({"type":"function_call","name":"exec_command","call_id":"c",
        "arguments":"{\"cmd\":\"touch /etc/x\"}"});
    let answer = json!({"type":"function_call_output","call_id":"c","output":"sandbox: denied"});
    let ran = Scripted {
        stops_after: Some(std::time::Duration::from_millis(300)),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([raw(call)]),
            stops_saying([raw(answer), turn_interrupted()]),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    let items = ran.recorded("installed_program_item").await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0]["item"]["item"]["output"], "sandbox: denied");
    let calls = ran
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1, "it was made, so it is a call of the turn");
    assert!(
        calls[0]
            .result
            .as_ref()
            .unwrap()
            .contains("sandbox: denied")
    );
}

/// Codex can count a call of the model before it has answered that the turn
/// began, and the count is that turn's.
#[tokio::test]
async fn tokens_counted_before_codex_says_it_began_the_turn_are_kept() {
    let on = |method: &str, mut params: Value| {
        params["threadId"] = "fake-thread".into();
        params["turnId"] = "fake-turn".into();
        json!({"jsonrpc":"2.0","method":method,"params":params})
    };
    let ran = Scripted {
        stops_after: Some(std::time::Duration::from_millis(200)),
        ..Scripted::new(json!({"steps":[
            opening(),
            {"receive":{"method":"turn/start"},"send":[
                {"jsonrpc":"2.0","method":"turn/started","params":{"turn":{"id":"fake-turn"}}},
                on("thread/tokenUsage/updated", json!({"tokenUsage":{
                    "total":{"totalTokens":78},"last":{"inputTokens":70,"outputTokens":8}
                }})),
                {"wait_ms":600},
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
            ]},
            stops_saying([turn_interrupted()]),
        ]}))
    }
    .run()
    .await;
    let turn = ran.turn().await;
    assert_eq!(turn.state, TurnState::Cancelled);
    assert_eq!((turn.input_tokens, turn.output_tokens), (Some(70), Some(8)));
}

/// Codex says that it began a turn before it answers the request for it, and
/// may never answer. A Stop reaches the turn, the agent it started and their
/// commands by what Codex has said.
#[tokio::test]
async fn a_stop_reaches_a_turn_codex_announced_and_never_answered_for() {
    let started = |thread: &str, turn: Value| json!({"jsonrpc":"2.0","method":"turn/started","params":{"threadId":thread,"turn":turn}});
    let mut command = started_command("make");
    command["params"]["turnId"] = "fake-turn".into();
    let interrupt = |thread: &str, turn: &str| {
        json!({
            "receive":{"method":"turn/interrupt","params":{"threadId":thread,"turnId":turn}},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
        })
    };
    let asked_to_stop = std::time::Duration::from_millis(200);
    let began = std::time::Instant::now();
    let ran = Scripted {
        stops_after: Some(asked_to_stop),
        ..Scripted::new(json!({"steps":[
            opening(),
            {"receive":{"method":"turn/start"},"send":[
                started("fake-thread", json!({"id":"fake-turn"})),
                command,
                started("agent-thread", json!({"id":"agent-turn","rootTurnId":"fake-turn"})),
            ]},
            {"anyOrder":[
                interrupt("fake-thread", "fake-turn"),
                interrupt("agent-thread", "agent-turn"),
                commands_stopped("fake-thread"),
                commands_stopped("fake-thread"),
                commands_stopped("agent-thread"),
                commands_stopped("agent-thread"),
            ]},
        ]}))
    }
    .run()
    .await;
    // An answer is waited on for two seconds.
    let took = began.elapsed();
    assert!(took < std::time::Duration::from_millis(1500), "{took:?}");
    assert_eq!(ran.turn().await.state, TurnState::Cancelled);
    let (call, _) = one_command(&ran).await;
    assert_eq!(
        call.status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
    let not_stopped = ran.recorded("installed_program_not_stopped").await;
    assert!(not_stopped.is_empty(), "{not_stopped:?}");
}

/// Where Codex goes before it has said that it stopped, or whether it began,
/// nothing says that its work ended, and the record says it may go on.
#[tokio::test]
async fn work_codex_had_not_confirmed_as_it_went_is_on_the_record() {
    let ran = Scripted {
        stops_after: Some(std::time::Duration::from_millis(200)),
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([started_command("make")]),
            {"receive":{"method":"turn/interrupt"},"close":true},
        ]}))
    }
    .run()
    .await;
    assert_eq!(ran.turn().await.state, TurnState::Cancelled);
    let kept = ran.recorded("installed_program_not_stopped").await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["turns"], json!(["fake-turn"]));
    assert_eq!(kept[0]["commands_on_threads"], json!(["fake-thread"]));

    let ran = Scripted::new(json!({"steps":[
        opening(),
        {"receive":{"method":"turn/start"},"close":true},
    ]}))
    .run()
    .await;
    assert_eq!(ran.turn().await.state, TurnState::Failed);
    let kept = ran.recorded("installed_program_not_stopped").await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["may_have_started_a_turn"], true);
}

/// Codex can say that a turn began, do some of it and go without answering for
/// it. What it did is the turn's, and the record names what may go on.
#[tokio::test]
async fn what_codex_did_of_a_turn_it_never_answered_for_is_kept_as_it_goes() {
    let on_turn = |method: &str, mut params: Value| {
        params["threadId"] = "fake-thread".into();
        params["turnId"] = "fake-turn".into();
        json!({"jsonrpc":"2.0","method":method,"params":params})
    };
    let ran = Scripted::new(json!({"steps":[
        opening(),
        {"receive":{"method":"turn/start"},"send":[
            {"jsonrpc":"2.0","method":"turn/started","params":{
                "threadId":"fake-thread","turn":{"id":"fake-turn"}
            }},
            on_turn("item/agentMessage/delta", json!({"itemId":"m","delta":"so far"})),
            on_turn("item/started", json!({"item":{
                "id":"make","type":"commandExecution","command":"make","status":"inProgress"
            }})),
        ],"close":true},
    ]}))
    .run()
    .await;
    let turn = ran.turn().await;
    assert_eq!(turn.state, TurnState::Failed);
    assert_eq!(turn.assistant_response.as_deref(), Some("so far"));
    let (call, _) = one_command(&ran).await;
    assert!(call.result.unwrap().contains("may still be running"));
    let kept = ran.recorded("installed_program_not_stopped").await;
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(kept[0]["turns"], json!(["fake-turn"]));
}

/// Codex numbers the work of each thread by itself, so an agent's command can
/// have the id of one of the turn's own. Each is shown and recorded.
#[tokio::test]
async fn commands_of_two_threads_under_one_id_are_each_recorded() {
    let on = |thread: &str, turn: &str, method: &str, command: &str, status: &str| {
        json!({"jsonrpc":"2.0","method":method,"params":{
            "threadId":thread,"turnId":turn,
            "item":{"id":"item-1","type":"commandExecution","command":command,"status":status}
        }})
    };
    let mut events = vec![
        json!({"jsonrpc":"2.0","method":"turn/started","params":{
            "threadId":"fake-thread","turn":{"id":"fake-turn","rootTurnId":"fake-turn"}
        }}),
        on(
            "fake-thread",
            "fake-turn",
            "item/started",
            "make",
            "inProgress",
        ),
        json!({"jsonrpc":"2.0","method":"turn/started","params":{
            "threadId":"agent-thread","turn":{"id":"agent-turn","rootTurnId":"fake-turn"}
        }}),
        on(
            "agent-thread",
            "agent-turn",
            "item/started",
            "ls",
            "inProgress",
        ),
        on(
            "agent-thread",
            "agent-turn",
            "item/completed",
            "ls",
            "completed",
        ),
        on(
            "fake-thread",
            "fake-turn",
            "item/completed",
            "make",
            "failed",
        ),
    ];
    events.extend(successful_turn_notifications());
    let ran = Scripted::new(json!({"keepOpen":true,"steps":[opening(), turn_sending(events)]}))
        .run()
        .await;
    let done = ran.result.as_ref().expect("the turn completes");
    assert_eq!(done.tool_calls_count, 2);
    let calls = ran.storage.list_tool_calls_by_turn(ran.turn_id).await;
    let mut calls: Vec<_> = calls
        .unwrap()
        .into_iter()
        .map(|call| {
            let arguments: Value = serde_json::from_str(&call.arguments).unwrap();
            (
                arguments["command"].as_str().unwrap().to_owned(),
                call.execution.unwrap().outcome,
            )
        })
        .collect();
    calls.sort_by(|one, other| one.0.cmp(&other.0));
    assert_eq!(
        calls,
        [
            ("ls".to_owned(), ToolOutcome::Succeeded),
            ("make".to_owned(), ToolOutcome::Failed),
        ]
    );
}

/// A gateway that shuts down may be gone before Codex answers that it stopped
/// the turn it was at work on. The record says by then that it may go on, and
/// has what Codex told meanwhile.
#[tokio::test]
async fn a_turn_codex_has_yet_to_stop_is_on_the_record_of_a_shutdown() {
    let began = chrono::Utc::now();
    let ran = Scripted {
        stops_after: Some(std::time::Duration::from_millis(200)),
        shuts_down: true,
        // It never answers for the turn, which is given up after two seconds.
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([]),
            {"anyOrder":[
                {"receive":{"method":"turn/interrupt"},"send":[{"wait_ms":50}, failed_command("make")]},
                {"receive":{"method":"thread/backgroundTerminals/clean"}},
            ]},
            {"receive":{"method":"thread/backgroundTerminals/clean"}},
        ]}))
    }
    .run()
    .await;
    assert_eq!(ran.turn().await.state, TurnState::Interrupted);
    let in_time: Vec<_> = ran
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .filter(|event| event.created_at - began < chrono::Duration::milliseconds(1500))
        .collect();
    let of = |kind: &str| {
        let event = in_time.iter().find(|event| event.event_kind == kind);
        &event
            .unwrap_or_else(|| panic!("no {kind} in {in_time:?}"))
            .metadata
    };
    assert_eq!(
        of("installed_program_not_stopped")["turns"],
        json!(["fake-turn"])
    );
    assert_eq!(of("installed_program_item")["item"]["item"]["id"], "make");
}

/// Work cut off with its turn was not done, whatever kind it is: Codex gives
/// some of it no status to say so.
#[tokio::test]
async fn a_search_cut_off_with_its_turn_is_not_shown_as_done() {
    let mut events = vec![json!({"jsonrpc":"2.0","method":"item/started","params":{
        "item":{"id":"s","type":"webSearch","query":"make"}
    }})];
    events.extend(successful_turn_notifications());
    let ran = Scripted::new(json!({"steps":[
        opening(),
        turn_sending(events),
        commands_stopped("fake-thread"),
    ]}))
    .run()
    .await;
    ran.result.as_ref().expect("the turn completes");
    let calls = ran
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
}

/// Codex tells of a patch while its model still adds to it, and the record
/// has all that it changed.
#[tokio::test]
async fn a_patch_that_grew_is_recorded_as_it_ended() {
    let change = |path: &str| json!({"path":path,"kind":{"type":"update"},"diff":"@@"});
    let patch = |method: &str, changes: Value| {
        json!({"jsonrpc":"2.0","method":method,"params":{"item":{
            "id":"patch","type":"fileChange","status":"completed","changes":changes
        }}})
    };
    let mut events = vec![
        patch("item/started", json!([change("/work/a")])),
        patch(
            "item/completed",
            json!([change("/work/a"), change("/work/b")]),
        ),
    ];
    events.extend(successful_turn_notifications());
    let ran = Scripted::new(json!({"keepOpen":true,"steps":[opening(), turn_sending(events)]}))
        .run()
        .await;
    ran.result.as_ref().expect("the turn completes");
    let calls = ran
        .storage
        .list_tool_calls_by_turn(ran.turn_id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    let recorded: Value = serde_json::from_str(&calls[0].arguments).unwrap();
    assert_eq!(
        recorded["changes"],
        json!([change("/work/a"), change("/work/b")])
    );
}

/// However a turn ends short, the command it cut off is in its record.
#[tokio::test]
async fn a_command_cut_off_with_its_turn_is_in_the_turn_s_record() {
    let failed = json!({"jsonrpc":"2.0","method":"turn/completed","params":{
        "turn":{"id":"fake-turn","status":"failed","error":{"message":"overloaded"}}
    }});
    let ran = Scripted::new(json!({"steps":[
        opening(),
        turn_sending([started_command("make"), failed]),
    ]}))
    .run()
    .await;
    ran.result.as_ref().expect_err("the turn fails");
    one_command(&ran).await;

    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        stops_at_an_open_question: true,
        ..Scripted::new(json!({"steps":[
            opening(),
            turn_sending([started_command("make"), command_request("command", "ls")]),
            interrupted(),
        ]}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    one_command(&ran).await;
}

/// A folder the person gives the session while Codex works is one its next
/// patch may change.
#[tokio::test]
async fn a_folder_granted_mid_turn_is_open_to_codex_s_next_patch() {
    let patch = |id: &str, path: &str| {
        vec![
            json!({"jsonrpc":"2.0","method":"item/started","params":{"item":{
                "id":id,"type":"fileChange","changes":[{"path":path,"kind":{"type":"update"},"diff":"@@"}]
            }}}),
            json!({"jsonrpc":"2.0","id":id,"method":"item/fileChange/requestApproval","params":{"itemId":id}}),
        ]
    };
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        grants_change_at_a_question: true,
        answers: vec![(ApprovalDecisionValue::Approved, AnswerScope::Once); 2],
        reach_once_asked: Some(swage_sandbox::SandboxConfig {
            write_paths: vec!["/work".into(), "/more".into()],
            ..workspace_reach()
        }),
        ..Scripted::new(json!({"keepOpen":true,"steps":[
            opening(),
            turn_sending(patch("before", "/more/a")),
            told(),
            answered("before", "decline", patch("first", "/work/a")),
            answered("first", "accept", patch("second", "/more/a")),
            answered("second", "accept", successful_turn_notifications()),
        ]}))
    }
    .run()
    .await;
    ran.result.as_ref().expect("the turn completes");
    assert_eq!(ran.questions().len(), 2);
}

/// An agent Codex started may still be waiting when the turn's own model is
/// done, for leave to do something itself or for a session tool that asks
/// first. Nobody needs to give it by then, so the turn ends.
#[tokio::test]
async fn an_agent_waiting_for_leave_does_not_hold_a_finished_turn_open() {
    let asked_to = |method: &str, thread: &str| {
        json!({
            "receive":{"method":method,"params":{"threadId":thread}},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{}}]
        })
    };
    for (method, params) in [
        (
            "item/commandExecution/requestApproval",
            json!({"itemId":"c","command":"make","cwd":"/work"}),
        ),
        (
            "item/tool/call",
            json!({"callId":"c","tool":"shell","arguments":{"command":"make"}}),
        ),
    ] {
        let mut request = json!({"jsonrpc":"2.0","id":"asks","method":method,"params":params});
        request["params"]["threadId"] = "agent-thread".into();
        request["params"]["turnId"] = "agent-turn".into();
        let started = |thread: &str, turn: Value| {
            json!({"jsonrpc":"2.0","method":"turn/started","params":{
                "threadId":thread,"turn":turn
            }})
        };
        let mut events = vec![
            started("fake-thread", json!({"id":"fake-turn"})),
            started(
                "agent-thread",
                json!({"id":"agent-turn","rootTurnId":"fake-turn"}),
            ),
            request,
        ];
        events.extend(successful_turn_notifications());
        let ran = Scripted {
            dispatcher: attended_workspace(asked_about()),
            ..Scripted::new(json!({"steps":[
                opening(),
                turn_sending(events),
                asked_to("turn/interrupt", "agent-thread"),
                asked_to("thread/backgroundTerminals/clean", "agent-thread"),
                asked_to("thread/backgroundTerminals/clean", "fake-thread"),
            ]}))
        }
        .run()
        .await;
        assert_eq!(
            ran.result.as_ref().expect("the turn completes").response,
            "done",
            "{method}"
        );
        assert_eq!(ran.turn().await.state, TurnState::Completed);
        let db = ran.storage.db.lock().await;
        assert!(
            db.approvals
                .values()
                .all(|approval| approval.state == swage_storage::model::ApprovalState::Expired),
            "no question is left open: {method}"
        );
        drop(db);
        let calls = ran
            .storage
            .list_tool_calls_by_turn(ran.turn_id)
            .await
            .unwrap();
        assert!(calls.iter().all(|call| call.status.is_some()), "{calls:?}");
    }
}

/// A turn Codex will not stop is still the person's to know of.
#[tokio::test]
async fn work_codex_would_not_stop_is_on_the_record() {
    let refuses = json!({
        "receive":{"method":"turn/interrupt"},
        "send":[{"jsonrpc":"2.0","id":"$request_id","error":{"code":-32603,"message":"busy"}}]
    });
    let mut steps = vec![
        opening(),
        turn_sending([command_request("command", "make")]),
    ];
    steps.extend([refuses.clone(), commands_stopped("fake-thread")]);
    steps.extend(vec![refuses; 3]);
    let ran = Scripted {
        dispatcher: attended_workspace(asked_about()),
        stops_at_an_open_question: true,
        ..Scripted::new(json!({"steps":steps}))
    }
    .run()
    .await;
    assert!(matches!(ran.result, Err(AgentError::Cancelled)));
    let kept = ran.recorded("installed_program_not_stopped").await;
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0]["turns"], json!(["fake-turn"]));
}

/// The kind of account is what a person needs to tell a plan from a key they
/// pay for by use.
#[test]
fn the_account_says_what_codex_s_turns_are_billed_to() {
    for (said, kind, plan) in [
        (
            json!({"type":"chatgpt","email":"someone@example.com","planType":"plus"}),
            ProviderAccountKind::Subscription,
            Some("plus"),
        ),
        (json!({"type":"apiKey"}), ProviderAccountKind::ApiKey, None),
        (
            json!({"type":"amazonBedrock"}),
            ProviderAccountKind::AmazonBedrock,
            None,
        ),
        (
            json!({"type":"gcp"}),
            ProviderAccountKind::GoogleCloud,
            None,
        ),
    ] {
        let account = account_billed(&said);
        assert_eq!(account.kind, kind, "{said}");
        assert_eq!(account.plan.as_deref(), plan, "{said}");
    }
    let other = account_billed(&json!({"type":"somethingNew"}));
    assert_eq!(other.kind, ProviderAccountKind::OwnSetup);
    assert_eq!(other.named.as_deref(), Some("somethingNew"));
}
