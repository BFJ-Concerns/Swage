//! A folder outside the conversation's own, from its name beside a shell
//! command to the file the command writes there, and the refusals. Each
//! command runs under the mounts of the turn's own policy.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::json;
use swage_protocol::client::permission::{PermissionChoice, PermissionPreset};
use swage_protocol::client::question::{RememberedAnswer, RememberedFor};
use swage_protocol::hosting::LoginDetails;
use swage_storage::store::{SessionStore, TopicStore};
use swage_tool::context::MockToolContext;
use swage_tool::dispatch::ToolDispatcher;
use swage_tool::question::AskQuestion;

use super::*;
use crate::test_support::{ASKS_BEFORE_CHANGES, MockProvider, sandboxed_turn_config};
use crate::tool::shell::{ShellEnvironment, ShellTool};
use crate::turn::{GatewayDispatcherRequest, SandboxGuard, build_gateway_dispatcher};

mod handed_on;
mod kept_work;
mod listed;
mod one_question;
mod taken_back;

/// A person who gives every question the same answer, or nobody.
struct Person {
    answer: fn() -> Result<AnswerScope, QuestionError>,
    asked: Mutex<Vec<String>>,
    timers: Mutex<Vec<(Option<u64>, Option<swage_core::ApprovalTimeoutPolicy>)>>,
    state: AppState,
    session_id: Uuid,
}

#[async_trait::async_trait]
impl AskQuestion for Person {
    async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
        self.asked.lock().unwrap().push(question.prompt);
        self.timers
            .lock()
            .unwrap()
            .push((question.timeout_secs, question.timeout_policy));
        let scope = (self.answer)()?;
        if !scope.is_once() {
            let place = crate::question::question_place(&self.state, self.session_id)
                .await
                .unwrap();
            let answer = swage_protocol::client::question::RememberedAnswer::given(
                question.subject,
                scope,
                &place,
            )
            .unwrap();
            self.state
                .storage
                .remember_answer(answer, None)
                .await
                .unwrap();
            self.state.sandbox_grants.changed();
        }
        Ok(scope)
    }
}

#[derive(Clone)]
struct CallContext {
    base: MockToolContext,
    person: Option<Arc<Person>>,
}

impl ToolContext for CallContext {
    fn questions(&self) -> Option<Arc<dyn AskQuestion>> {
        self.person.clone().map(|person| person as _)
    }
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
    fn agent_id(&self) -> &str {
        self.base.agent_id()
    }
    fn session_id(&self) -> &str {
        self.base.session_id()
    }
    fn working_directory(&self) -> &Path {
        self.base.working_directory()
    }
    fn allowed_paths(&self) -> &[PathBuf] {
        self.base.allowed_paths()
    }
    fn user_info(&self) -> Option<&swage_tool::context::UserInfo> {
        None
    }
    fn call_id(&self) -> Option<&str> {
        Some("call-1")
    }
    fn turn_id(&self) -> Option<Uuid> {
        self.base.turn_id()
    }
}

/// A turn with a folder of its own, and `notes`, a folder outside it.
struct Turn {
    state: AppState,
    config: swage_config::ResolvedConfig,
    dispatcher: ToolDispatcher,
    ctx: CallContext,
    own: PathBuf,
    notes: PathBuf,
    turn_id: Uuid,
    reach: Option<Arc<dyn crate::turn::GrantedReach>>,
    guard: Option<SandboxGuard>,
    handed_on: Option<HandedOn>,
    directories: [tempfile::TempDir; 2],
}

/// `None` where this machine cannot run a sandbox at all.
async fn turn(
    choice: impl Into<PermissionChoice>,
    answer: Option<fn() -> Result<AnswerScope, QuestionError>>,
) -> Option<Turn> {
    turn_with(choice, answer, None, |_| {}).await
}

/// Whose turn it is.
#[derive(Clone, Copy, PartialEq)]
enum Whose {
    TheConversations,
    /// One delegated to a helper, built before it is told which conversation
    /// it is in, which its first call says.
    AHelpers,
    /// One of a worker placed in a directory of its own, which has none of
    /// the conversation's folders.
    APlacedWorkers,
}

/// As [`turn`], of a helper.
async fn delegated_turn(
    choice: impl Into<PermissionChoice>,
    answer: Option<fn() -> Result<AnswerScope, QuestionError>>,
) -> Option<Turn> {
    Box::pin(turn_built(
        Limits::NONE,
        Whose::AHelpers,
        choice,
        answer,
        None,
        |_| {},
    ))
    .await
}

/// As [`turn`], of a gateway serving `port`, with the configuration `adjust`
/// leaves.
async fn turn_with(
    choice: impl Into<PermissionChoice>,
    answer: Option<fn() -> Result<AnswerScope, QuestionError>>,
    port: Option<u16>,
    adjust: impl FnOnce(&mut swage_config::ResolvedConfig),
) -> Option<Turn> {
    turn_under(Limits::NONE, choice, answer, port, adjust).await
}

/// As [`turn_with`], doing work that came with `limits`.
async fn turn_under(
    limits: Limits,
    choice: impl Into<PermissionChoice>,
    answer: Option<fn() -> Result<AnswerScope, QuestionError>>,
    port: Option<u16>,
    adjust: impl FnOnce(&mut swage_config::ResolvedConfig),
) -> Option<Turn> {
    Box::pin(turn_built(
        limits,
        Whose::TheConversations,
        choice,
        answer,
        port,
        adjust,
    ))
    .await
}

async fn turn_built(
    limits: Limits,
    whose: Whose,
    choice: impl Into<PermissionChoice>,
    answer: Option<fn() -> Result<AnswerScope, QuestionError>>,
    port: Option<u16>,
    adjust: impl FnOnce(&mut swage_config::ResolvedConfig),
) -> Option<Turn> {
    if let Err(problem) = swage_sandbox::probe_host() {
        eprintln!("not run: this machine has no sandbox: {problem}");
        return None;
    }
    // The second is where no policy opens it as the person's temporary
    // directory or a shared cache, which the build may be in. A socket's path
    // has to be short, so it is no deeper in the checkout than it needs to be.
    let directories = [
        tempfile::tempdir().unwrap(),
        tempfile::tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/../..")).unwrap(),
    ];
    let data_root = directories[0].path().join("swage-home");
    let own = directories[0].path().join("own");
    std::fs::create_dir(&data_root).unwrap();
    std::fs::create_dir(&own).unwrap();
    let notes = directories[1].path().canonicalize().unwrap();

    let mut config = sandboxed_turn_config();
    config.set_permission_choice(choice.into());
    adjust(&mut config);
    let handed_on = limits.hold(&mut config);
    let storage = Arc::new(
        swage_storage::SqliteStorage::open(&data_root.join(crate::startup::STORE_FILE)).unwrap(),
    );
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let shell = ShellTool::new(&config.runtime.tools, ShellEnvironment::Constructed);
    let read_shell = crate::tool::looking_shell::LookingShellTool::new(
        crate::tool::looking_shell::Sees::Contents,
        &config.runtime.tools,
    );
    let list_shell = crate::tool::looking_shell::LookingShellTool::new(
        crate::tool::looking_shell::Sees::Names,
        &config.runtime.tools,
    );
    let mut state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(Vec::new())),
        config.clone(),
        ToolDispatcher::allow_all([
            Arc::new(shell) as Arc<dyn Tool>,
            Arc::new(read_shell),
            Arc::new(list_shell),
            Arc::new(crate::tool::file_write::FileWriteTool),
            Arc::new(crate::tool::file_read::FileReadTool {
                max_output_bytes: 10_000,
            }),
            Arc::new(crate::tool::url_fetch::UrlFetchTool::default()),
            Arc::new(handed_on::Named("mail")),
            Arc::new(handed_on::Named("settings")),
            Arc::new(crate::turn::test_support::SecretEchoTool),
            Arc::new(crate::tool::plugin_package::PluginPackageTool),
            Arc::new(crate::tool::agent_definition::AgentDefinitionTool),
            Arc::new(crate::tool::task_definition::TaskDefinitionTool),
            Arc::new(crate::tool::surface::SurfaceReadTool),
            Arc::new(crate::tool::surface::SurfaceWriteTool),
            Arc::new(crate::tool::surface::SurfaceLibraryTool),
            Arc::new(crate::tool::workflow_run::WorkflowRunTool),
            Arc::new(crate::tool::workflows::INSPECT),
            Arc::new(crate::tool::workflows::CONTROL),
            Arc::new(crate::tool::workflows::SCRIPTS),
            Arc::new(listed::CallFromProgram),
            Arc::new(crate::tool::reference_read::ReferenceReadTool {
                max_output_bytes: 512,
            }),
            Arc::new(crate::tool::knowledge::KnowledgeSearchTool),
        ]),
        None,
        data_root,
    )
    .with_test_sandbox();
    if let Some(port) = port {
        state.serve_on_port(port);
    }
    let person = answer.map(|answer| {
        Arc::new(Person {
            answer,
            asked: Mutex::default(),
            timers: Mutex::default(),
            state: state.clone(),
            session_id: session.id,
        })
    });
    let of = (session.id, whose, handed_on);
    Some(Box::pin(started(state, config, of, own, notes, person, directories)).await)
}

/// A turn of a session, with what the person has allowed for it so far, held
/// to what its work came with.
async fn started(
    state: AppState,
    config: swage_config::ResolvedConfig,
    (session_id, whose, handed_on): (Uuid, Whose, Option<HandedOn>),
    own: PathBuf,
    notes: PathBuf,
    person: Option<Arc<Person>>,
    directories: [tempfile::TempDir; 2],
) -> Turn {
    let topic = state.topic_store.general_scope().await.unwrap();
    let answers = crate::question::SessionAnswers::load(&state, session_id).await;
    let mut allowed_paths = vec![own.clone()];
    crate::turn::configuration::append_remembered_write_locations(
        &mut allowed_paths,
        &answers,
        None,
    );
    let mut agent_config = AgentConfig::new("gateway").with_tool_root(
        &own,
        allowed_paths.clone(),
        ToolRootSource::ManagedScratch,
    );
    allowed_paths.retain(|path| *path != own);
    agent_config.withdrawable_paths = allowed_paths;
    agent_config.approval_prompts_enabled = person.is_some();
    let turn_id = Uuid::new_v4();
    let placement = (whose == Whose::APlacedWorkers)
        .then(|| json!({ "worker_placement_cwd": own, "worker_placement_can_write": true }));
    let build = build_gateway_dispatcher(
        &state,
        GatewayDispatcherRequest {
            place: None,
            admission: None,
            tool_surface: None,
            browser: None,
            config: &config,
            agent_config: &agent_config,
            session_metadata: placement.as_ref(),
            topic_id: Some(topic.id),
            active_workspace_attachment_id: None,
            ws_tx: tokio::sync::mpsc::unbounded_channel().0,
            session_id: (whose != Whose::AHelpers).then_some(session_id),
            turn_id: Some(turn_id),
            call_hook: None,
            conversation_position: None,
            handed_on: handed_on.clone(),
        },
    )
    .await
    .unwrap();
    let mut base = MockToolContext::new("gateway", session_id.to_string());
    base.working_directory = own.clone();
    base.allowed_paths = agent_config.standing_paths();
    base.turn_id = Some(turn_id);
    Turn {
        state,
        config,
        dispatcher: build.dispatcher,
        ctx: CallContext { base, person },
        own,
        notes,
        turn_id,
        reach: build.reach,
        guard: build.sandbox_guard,
        handed_on,
        directories,
    }
}

impl Turn {
    async fn call(&self, tool: &str, params: Value) -> Result<Value, ToolError> {
        self.dispatcher
            .dispatch(tool, params, &self.ctx, "gateway")
            .await
            .map(|output| output.result)
    }

    /// What was decided about what, in order.
    async fn decisions(&self) -> Vec<(String, String)> {
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        self.decided()
            .await
            .iter()
            .map(|event| (text(&event["resource"]), text(&event["decision"])))
            .collect()
    }

    /// Write `name` in `notes` with a shell command that names `needs`.
    async fn write(&self, name: &str, needs: Option<&[String]>) -> Result<Value, ToolError> {
        let mut params = json!({
            "command": format!("echo written > '{}'", self.notes.join(name).display()),
        });
        if let Some(needs) = needs {
            params[NEEDS] = json!(needs);
        }
        self.dispatcher
            .dispatch("shell", params, &self.ctx, "gateway")
            .await
            .map(|output| output.result)
    }

    fn notes_name(&self) -> String {
        format!("folder:{}", self.notes.display())
    }

    /// The refusal of a call that did not run, as the model reads it.
    fn refusal(error: ToolError) -> Value {
        let text = swage_agent::agent::format_tool_error_for_model(&error);
        let mut read: Value = serde_json::from_str(&text).unwrap();
        let words = read[ABOUT_REFUSED].as_str().unwrap();
        assert!(words.starts_with("Swage did not run this call"), "{text}");
        read[REFUSED].take()
    }

    /// What the record says was decided, in order.
    async fn decided(&self) -> Vec<Value> {
        let events = self.state.storage.list_audit_events().await.unwrap();
        events
            .into_iter()
            .rev()
            .filter(|event| event.event_kind == "resource_decided")
            .map(|event| {
                assert_eq!(event.entity_id, self.turn_id.to_string());
                event.metadata
            })
            .collect()
    }

    async fn end(self) {
        // Nothing of a run with no limits is confined.
        if let Some(guard) = self.guard {
            guard.shutdown().await.unwrap();
        }
    }

    /// The next turn of the same session, begun after the person's yes to
    /// `resource` was kept for the session.
    async fn next_remembering(self, resource: &Resource) -> Self {
        use swage_protocol::client::question::{RememberedAnswer, RememberedFor};
        let session_id = self.ctx.base.session_id().parse().unwrap();
        let answer = RememberedAnswer {
            subject: QuestionSubject::for_resource(resource),
            remembered_for: RememberedFor::Session { session_id },
            leaves_out: Vec::new(),
        };
        let storage = &self.state.storage;
        storage.remember_answer(answer, None).await.unwrap();
        self.next().await
    }

    /// The next turn of the same session.
    async fn next(mut self) -> Self {
        if let Some(guard) = self.guard.take() {
            guard.shutdown().await.unwrap();
        }
        let session_id = self.ctx.base.session_id().parse().unwrap();
        Box::pin(started(
            self.state,
            self.config,
            (session_id, Whose::TheConversations, self.handed_on),
            self.own,
            self.notes,
            self.ctx.person,
            self.directories,
        ))
        .await
    }

    /// A service listening where the sandbox does not show it, and the
    /// command that connects to it. The machine's older kernels cover each
    /// socket that a sandbox shows as it starts, so one in the checkout that
    /// goes meanwhile would stop the command of another test.
    fn service(&self) -> (std::os::unix::net::UnixListener, String, Value) {
        let socket = self.directories[0].path().canonicalize().unwrap();
        let socket = socket.join("engine.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let connect = format!(
            "python3 -c \"import socket; socket.socket(socket.AF_UNIX).connect('{}')\"",
            socket.display()
        );
        let name = format!("service:{}", socket.display());
        (listener, name, json!({ "command": connect }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_has_the_folder_it_names_with_nobody_asked() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let name = turn.notes_name();

    // Not named, it is not open, and the result says what would open it.
    let result = turn.write("a", None).await.unwrap();
    assert_eq!(result["success"], false, "{result}");
    assert_eq!(
        result[REFUSED],
        json!({
            "lacks": [{ "name": name, "standing": "can_take" }],
            "open": [format!("folder:{}", turn.own.canonicalize().unwrap().display())],
            "name_in": "needs",
        })
    );
    let words = result[ABOUT_REFUSED].as_str().unwrap();
    assert!(words.starts_with("Swage kept this command from"), "{words}");
    let decided = turn.decided().await;
    assert_eq!(decided.len(), 1, "{decided:?}");
    assert_eq!(decided[0]["resource"], json!(name));
    assert_eq!(decided[0]["decision"], "refused");

    // Named as the refusal names it, it is open to that same command.
    let result = turn
        .write("b", Some(std::slice::from_ref(&name)))
        .await
        .unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert!(result.get(REFUSED).is_none());
    assert!(turn.notes.join("b").exists() && !turn.notes.join("a").exists());

    // It stays open for the run, and the record says so once.
    let result = turn
        .write("c", Some(std::slice::from_ref(&name)))
        .await
        .unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(turn.write("d", None).await.unwrap()["success"], true);
    let decided = turn.decided().await;
    assert_eq!(decided.len(), 2, "{decided:?}");
    assert_eq!(decided[1]["resource"], json!(name));
    assert_eq!(decided[1]["decision"], "taken");
    assert_eq!(decided[1]["call_id"], "call-1");
    turn.end().await;
}

/// Attach `notes` to the turn's topic, to read and write in.
async fn attach_notes(turn: &Turn) {
    let topic = turn.state.topic_store.general_scope().await.unwrap();
    turn.state
        .storage
        .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "notes".to_owned(),
            path: turn.notes.to_str().unwrap().to_owned(),
            permissions: vec!["read".to_owned(), "write".to_owned()],
            is_trusted: true,
        })
        .await
        .unwrap();
    turn.state.sandbox_grants.changed();
}

/// A command the person said yes to may read a folder attached for writing
/// and write in the turn's own. It writes in the attached one only where it
/// named it, on a yes that was asked for that.
#[tokio::test(flavor = "multi_thread")]
async fn asking_before_changes_opens_an_attached_folder_only_on_a_yes() {
    let Some(turn) = turn(ASKS_BEFORE_CHANGES, Some(|| Ok(AnswerScope::Once))).await else {
        return;
    };
    attach_notes(&turn).await;

    assert!(matches!(
        turn.write("a", None).await,
        Err(ToolError::RequiresApproval { .. })
    ));
    let allowed = async |params: Value| {
        turn.dispatcher
            .dispatch_approved("shell", params, &turn.ctx, "gateway")
            .await
            .unwrap()
            .result
    };
    let notes = turn.notes.display();
    let mine = turn.own.join("mine");
    let read = format!("ls '{notes}' && echo own > '{}'", mine.display());
    let result = allowed(json!({ "command": read })).await;
    assert_eq!(result["success"], true, "{result}");
    assert!(mine.exists());
    let write = format!("echo written > '{notes}/a'");
    let result = allowed(json!({ "command": write })).await;
    assert_eq!(result["success"], false, "{result}");
    assert_eq!(result[REFUSED]["lacks"][0]["standing"], "must_ask");
    let result = allowed(json!({ "command": write, NEEDS: [turn.notes_name()] })).await;
    assert_eq!(result["success"], true, "{result}");
    let person = turn.ctx.person.clone().unwrap();
    assert_eq!(person.asked.lock().unwrap().len(), 1);
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_place_waits_for_a_yes_and_a_no_runs_none_of_the_call() {
    let Some(turn) = turn(
        PermissionPreset::TakesWhatItNeeds,
        Some(|| Err(QuestionError::Rejected)),
    )
    .await
    else {
        return;
    };
    let data_root = turn.state.config_root.canonicalize().unwrap();
    let private = format!("folder:{}", data_root.display());
    let refusal = Turn::refusal(
        turn.write("a", Some(&[turn.notes_name(), private.clone()]))
            .await
            .unwrap_err(),
    );
    assert_eq!(
        refusal["lacks"],
        json!([{ "name": private, "standing": "must_ask", "because": "declined" }])
    );
    assert!(!turn.notes.join("a").exists(), "none of the call ran");
    let person = turn.ctx.person.clone().unwrap();
    let asked = person.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].contains("Swage's own data root"), "{asked:?}");
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_strict_run_has_a_folder_it_names_only_on_the_persons_yes() {
    let once: fn() -> _ = || Ok(AnswerScope::Once);
    let Some(allowed) = turn(PermissionPreset::Workspace, Some(once)).await else {
        return;
    };
    let name = allowed.notes_name();
    let result = allowed
        .write("a", Some(std::slice::from_ref(&name)))
        .await
        .unwrap();
    assert_eq!(result["success"], true, "{result}");
    // The yes was for the run, so its next call is not asked about.
    let result = allowed
        .write("b", Some(std::slice::from_ref(&name)))
        .await
        .unwrap();
    assert_eq!(result["success"], true, "{result}");
    let person = allowed.ctx.person.clone().unwrap();
    let asked = person.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "{asked:?}");
    let decided = allowed.decided().await;
    assert_eq!(decided.len(), 2, "{decided:?}");
    assert_eq!(decided[0]["decision"], "asked");
    assert_eq!(decided[1]["decision"], "allowed");
    assert_eq!(decided[1]["scope"], "once");
    allowed.end().await;

    let alone = turn(PermissionPreset::Workspace, None).await.unwrap();
    let name = alone.notes_name();
    let refusal = Turn::refusal(
        alone
            .write("a", Some(std::slice::from_ref(&name)))
            .await
            .unwrap_err(),
    );
    assert_eq!(
        refusal["lacks"],
        json!([{ "name": name, "standing": "must_ask", "because": "nobody_to_ask" }])
    );
    let decided = alone.decided().await;
    assert_eq!(decided.last().unwrap()["because"], "nobody_to_ask");
    alone.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn forgetting_an_answer_closes_its_folder_to_the_turn_that_asked() {
    let kept: fn() -> _ = || Ok(AnswerScope::Session);
    let Some(turn) = turn(PermissionPreset::Workspace, Some(kept)).await else {
        return;
    };
    let name = turn.notes_name();
    let needs = Some(std::slice::from_ref(&name));
    for file in ["a", "b"] {
        let result = turn.write(file, needs).await.unwrap();
        assert_eq!(result["success"], true, "{result}");
    }
    let person = turn.ctx.person.clone().unwrap();
    assert_eq!(person.asked.lock().unwrap().len(), 1);

    let storage = &turn.state.storage;
    let [answer] = storage
        .every_remembered_answer()
        .await
        .unwrap()
        .try_into()
        .unwrap();
    storage
        .forget_answer(answer.id, "test", None)
        .await
        .unwrap();
    turn.state.sandbox_grants.changed();
    let unnamed = turn.write("c", None).await.unwrap();
    assert_eq!(unnamed["success"], false, "{unnamed}");
    turn.write("d", needs).await.unwrap();
    assert_eq!(person.asked.lock().unwrap().len(), 2);
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn forgetting_a_folder_closes_it_to_the_next_command_in_the_same_turn() {
    let Some(turn) = turn(
        PermissionPreset::Workspace,
        Some(|| Ok(AnswerScope::Session)),
    )
    .await
    else {
        return;
    };
    let first = turn
        .write("first", Some(&[turn.notes_name()]))
        .await
        .unwrap();
    assert_eq!(first["success"], true, "{first}");
    let answers = turn.state.storage.every_remembered_answer().await.unwrap();
    assert_eq!(answers.len(), 1);
    crate::question::forget_remembered_answer(
        axum::extract::State(turn.state.clone()),
        crate::config_change::RouteCaller::default(),
        axum::extract::Path(answers[0].id),
    )
    .await
    .unwrap();
    let next = turn.write("next", None).await.unwrap();
    assert_eq!(next["success"], false, "{next}");
    assert!(!turn.notes.join("next").exists());
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn replacing_a_taken_folder_with_a_link_never_opens_its_destination() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let taken = turn.notes.join("taken");
    let other = turn.notes.join("other");
    std::fs::create_dir(&taken).unwrap();
    std::fs::create_dir(&other).unwrap();
    let name = format!("folder:{}", taken.display());
    let first = turn.write("taken/first", Some(&[name])).await.unwrap();
    assert_eq!(first["success"], true, "{first}");
    std::fs::rename(&taken, turn.notes.join("original")).unwrap();
    std::os::unix::fs::symlink(&other, &taken).unwrap();
    turn.state.sandbox_grants.changed();
    let next = turn.write("other/next", None).await.unwrap();
    assert_eq!(next["success"], false, "{next}");
    assert!(!other.join("next").exists());
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_named_here_is_refused_and_nothing_beside_it_is_taken() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    for (name, because) in [
        ("folder:/", "not_offered"),
        ("folder:/no/such/folder", "not_found"),
        ("desktop::folder:/srv/notes", "not_offered"),
        ("administrator", "not_offered"),
    ] {
        let refusal = Turn::refusal(
            turn.write("a", Some(&[turn.notes_name(), name.to_owned()]))
                .await
                .unwrap_err(),
        );
        assert_eq!(
            refusal["lacks"],
            json!([{ "name": name, "standing": "cannot_have", "because": because }])
        );
    }
    assert_eq!(turn.write("a", None).await.unwrap()["success"], false);
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_the_handing_run_lacked_is_not_open_for_writing() {
    let Some(turn) = turn(PermissionPreset::Unrestricted, None).await else {
        return;
    };
    let topic_id = turn.state.topic_store.general_scope().await.unwrap().id;
    crate::service::WorkspaceAttachmentService::from_state(turn.state.clone())
        .attach_workspace(
            topic_id,
            crate::service::CreateWorkspaceAttachmentRequest {
                path: turn.notes.display().to_string(),
                label: None,
                set_as_default: true,
                active_session_id: None,
                permissions: vec!["read".into(), "write".into()],
            },
        )
        .await
        .unwrap();
    let held = HandedOn {
        access: RunAccess::default(),
        own_preset: PermissionPreset::Unrestricted,
    };
    for (handed_on, writes) in [(None, true), (Some(held), false)] {
        let mut config = sandboxed_turn_config();
        config.permission_preset = PermissionPreset::Unrestricted;
        let access = TurnAccess {
            place: None,
            delegated_session: Default::default(),
            state: turn.state.clone(),
            config,
            agent_config: AgentConfig::new("gateway")
                .with_workspace(&turn.notes, vec![turn.notes.clone()]),
            session_metadata: None,
            topic_id: Some(topic_id),
            active_workspace_attachment_id: None,
            session_id: None,
            handed_on,
            taken: Default::default(),
            logins: Default::default(),
        };
        let folder = access.folders().await.0.active_workspace.unwrap();
        assert!(folder.can_read);
        assert_eq!(folder.is_trusted && folder.can_write, writes);
        let standing = access
            .now()
            .await
            .standing(&turn.notes_name().parse().unwrap());
        assert_eq!(standing == Standing::Has, writes, "{standing:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_yes_given_after_work_was_handed_on_reaches_it() {
    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    let session_id: Uuid = turn.ctx.session_id().parse().unwrap();
    let access = TurnAccess {
        place: None,
        state: turn.state.clone(),
        config: sandboxed_turn_config(),
        agent_config: AgentConfig::new("gateway").with_workspace(&turn.own, vec![turn.own.clone()]),
        session_metadata: None,
        topic_id: None,
        active_workspace_attachment_id: None,
        session_id: Some(session_id),
        handed_on: Some(HandedOn {
            access: RunAccess::default().hand_on(),
            own_preset: PermissionPreset::Workspace,
        }),
        delegated_session: Default::default(),
        taken: Default::default(),
        logins: Default::default(),
    };
    let notes: Resource = turn.notes_name().parse().unwrap();
    assert_ne!(access.now().await.standing(&notes), Standing::Has);
    turn.state
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::Location {
                    path: turn.notes.display().to_string(),
                    access: LocationAccess::Write,
                },
                remembered_for: RememberedFor::Everywhere,
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    assert_eq!(access.now().await.standing(&notes), Standing::Has);
}

/// The person's yes to a schedule is for its runs. It reaches one whose limits
/// are newer than it, and not what an agent has sent into the conversation the
/// schedule works in.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_for_a_schedule_reaches_its_runs_and_no_other_work_beside_them() {
    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    let session_id: Uuid = turn.ctx.session_id().parse().unwrap();
    let schedule_id = turn
        .state
        .storage
        .create_schedule(swage_storage::NewSchedule {
            id: Uuid::new_v4(),
            message: "Keep the notes".into(),
            status: swage_storage::ScheduleStatus::Active,
            kind: swage_storage::ScheduleKind::Interval,
            expression: "3600".into(),
            session_policy: swage_protocol::client::schedule::SessionPolicy::Continuation {
                session_id,
            },
            creator: swage_storage::ScheduleCreator::User,
            delivery_routing: json!({"deliver_to_origin": false, "explicit_targets": []}),
            gate: None,
            script: None,
            next_run_at: None,
            last_run_at: None,
            limits_handed_on: None,
        })
        .await
        .unwrap()
        .id;
    turn.state
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::Location {
                    path: turn.notes.display().to_string(),
                    access: LocationAccess::Write,
                },
                remembered_for: RememberedFor::Schedule { schedule_id },
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    let from_an_agent = Limits::of(
        RunAccess {
            asks_before_changes: true,
            ..RunAccess::default()
        }
        .hand_on(),
    );
    let notes: Resource = turn.notes_name().parse().unwrap();
    for (limits, has) in [
        (from_an_agent.clone().for_schedule(schedule_id), true),
        (from_an_agent.clone().for_schedule(Uuid::new_v4()), false),
        (from_an_agent, false),
    ] {
        // As it is kept with a run that waits its turn.
        let limits = Limits::from_stored(limits.stored().as_ref()).unwrap();
        let mut config = sandboxed_turn_config();
        let handed_on = limits.hold(&mut config);
        let access = TurnAccess {
            place: Some(swage_protocol::client::question::QuestionPlace {
                session_id,
                schedule_id: Some(schedule_id),
                ..Default::default()
            }),
            state: turn.state.clone(),
            config,
            agent_config: AgentConfig::new("gateway")
                .with_workspace(&turn.own, vec![turn.own.clone()]),
            session_metadata: None,
            topic_id: None,
            active_workspace_attachment_id: None,
            session_id: Some(session_id),
            handed_on,
            delegated_session: Default::default(),
            taken: Default::default(),
            logins: Default::default(),
        };
        let now = access.now().await;
        assert_eq!(now.standing(&notes) == Standing::Has, has);
        // Work the run hands on has what the run had, and no more.
        let theirs = access.hand_on().await;
        let theirs = theirs.hold(&mut sandboxed_turn_config()).unwrap();
        assert_eq!(theirs.access.schedule, None);
    }
}

/// A worktree made for a worker is the worker's whatever the limits of its
/// work, to read alone where the folder it was made from is.
#[tokio::test(flavor = "multi_thread")]
async fn a_worktree_is_the_workers_own_as_far_as_the_folder_it_is_of_is_open() {
    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    for can_write in [true, false] {
        let access = TurnAccess {
            place: None,
            state: turn.state.clone(),
            config: turn.config.clone(),
            agent_config: AgentConfig::new("worker").with_tool_root(
                &turn.notes,
                vec![turn.notes.clone()],
                ToolRootSource::WorkerPlacement,
            ),
            session_metadata: Some(json!({
                crate::turn::WORKER_PLACEMENT_CWD_METADATA_KEY: turn.notes,
                crate::turn::WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: can_write,
                crate::turn::WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: "/srv/repository",
                crate::turn::WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: Uuid::new_v4(),
            })),
            topic_id: None,
            active_workspace_attachment_id: None,
            session_id: None,
            handed_on: Some(HandedOn {
                access: RunAccess::default(),
                own_preset: PermissionPreset::Workspace,
            }),
            delegated_session: Default::default(),
            taken: Default::default(),
            logins: Default::default(),
        };
        let folder = access.folders().await.0.active_workspace.unwrap();
        assert!(folder.is_trusted && folder.can_read);
        assert_eq!(folder.can_write, can_write);
        let now = access.now().await;
        assert!(readable(&now, &turn.notes));
        assert_eq!(writable(&now, &turn.notes), can_write);
    }
    turn.end().await;
}

fn decided(expected: &[(&str, &str)]) -> Vec<(String, String)> {
    expected
        .iter()
        .map(|(name, decision)| (name.to_string(), decision.to_string()))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_tool_names_a_folder_to_write_in_and_reads_without_naming() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let name = turn.notes_name();
    let file = turn.notes.join("a");
    let write = |needs: Value| json!({ "path": file, "content": "written", "needs": needs });

    // A path alone may be a slip, so nothing is written and the refusal gives
    // the name that opens it, as a command's does.
    let refusal = Turn::refusal(turn.call("file_write", write(json!([]))).await.unwrap_err());
    assert_eq!(
        refusal["lacks"],
        json!([{ "name": name, "standing": "can_take" }])
    );
    assert_eq!(refusal["name_in"], "needs");
    assert!(!file.exists());

    turn.call("file_write", write(json!([name]))).await.unwrap();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "written");
    // The command after it has the folder too.
    assert_eq!(turn.write("b", None).await.unwrap()["success"], true);

    // A folder not there yet is named as the file's own is.
    let below = turn.notes.join("new/deep");
    let name_below = format!("folder:{}", below.display());
    let elsewhere = json!({ "path": below.join("c"), "content": "c", "needs": [name_below] });
    turn.call("file_write", elsewhere).await.unwrap();
    assert!(below.join("c").exists());

    let beside = turn.notes.parent().unwrap().join(format!(
        "{}-beside",
        turn.notes.file_name().unwrap().to_string_lossy()
    ));
    std::fs::create_dir(&beside).unwrap();
    std::fs::write(beside.join("d"), "to read").unwrap();
    let read = turn
        .call("file_read", json!({ "path": beside.join("d") }))
        .await;
    std::fs::remove_dir_all(&beside).unwrap();
    assert!(read.unwrap().to_string().contains("to read"));
    let read_name = format!("folder.read:{}", beside.display());
    assert_eq!(
        turn.decisions().await,
        decided(&[(&name, "refused"), (&name, "taken"), (&read_name, "had")])
    );
    turn.end().await;
}

/// The sandbox can open only what is there, so it opens a folder a file tool
/// makes once the tool has made it.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_a_file_tool_made_is_open_to_the_commands_after_it() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let outside = tempfile::tempdir_in(turn.notes.parent().unwrap()).unwrap();
    let made = outside.path().canonicalize().unwrap().join("made");
    let write = json!({
        "path": made.join("a"),
        "content": "written",
        "needs": [format!("folder:{}", made.display())],
    });
    turn.call("file_write", write).await.unwrap();

    let after = |folder: &std::path::Path| {
        let file = folder.join("b");
        json!({ "command": format!("echo written > '{}'", file.display()) })
    };
    let ran = turn.call("shell", after(&made)).await.unwrap();
    assert_eq!(ran["success"], true, "{ran}");
    assert!(made.join("b").exists());
    // The folder it is in was not given.
    let ran = turn.call("shell", after(outside.path())).await.unwrap();
    assert_eq!(ran["success"], false, "{ran}");
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_strict_run_s_file_tools_ask_in_the_call() {
    let once: fn() -> _ = || Ok(AnswerScope::Once);
    let Some(turn) = turn(PermissionPreset::Workspace, Some(once)).await else {
        return;
    };
    std::fs::write(turn.notes.join("a"), "to read").unwrap();
    let read = json!({ "path": turn.notes.join("a") });
    for _ in 0..2 {
        let result = turn.call("file_read", read.clone()).await.unwrap();
        assert!(result.to_string().contains("to read"));
    }
    // Reading was allowed, so writing is asked about by itself.
    let write = json!({ "path": turn.notes.join("b"), "content": "b" });
    turn.call("file_write", write).await.unwrap();
    let (reading, writing) = (
        format!("folder.read:{}", turn.notes.display()),
        turn.notes_name(),
    );
    assert_eq!(
        turn.decisions().await,
        decided(&[
            (&reading, "asked"),
            (&reading, "allowed"),
            (&writing, "asked"),
            (&writing, "allowed"),
        ])
    );
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_only_asks_about_the_list_has_the_machine_but_the_list() {
    let Some(turn) = turn(PermissionPreset::UnrestrictedButAsks, None).await else {
        return;
    };
    assert_eq!(turn.write("a", None).await.unwrap()["success"], true);
    assert!(turn.notes.join("a").exists());
    let write = json!({ "path": turn.notes.join("b"), "content": "b" });
    turn.call("file_write", write).await.unwrap();

    let private = turn.state.config_root.canonicalize().unwrap();
    std::fs::write(private.join("kept"), "secret").unwrap();
    let listed = json!({ "command": format!("ls -A '{}'; echo $$", private.display()) });
    let result = turn.call("shell", listed).await.unwrap();
    assert!(!result.to_string().contains("kept"), "{result}");
    let result = turn
        .call("file_read", json!({ "path": private.join("kept") }))
        .await;
    let refusal = Turn::refusal(result.unwrap_err());
    assert_eq!(refusal["lacks"][0]["standing"], "must_ask");
    // What a command would write there fails and says so. It is not lost.
    let lost = json!({ "command": format!("echo b > '{}'", private.join("lost").display()) });
    let result = turn.call("shell", lost).await.unwrap();
    assert_eq!(result["success"], false, "{result}");
    assert_eq!(
        result[REFUSED]["lacks"],
        json!([{ "name": format!("folder:{}", private.display()), "standing": "must_ask" }]),
        "{result}"
    );
    // The person's own temporary folder is part of the machine.
    let shared = tempfile::NamedTempFile::new().unwrap();
    let seen = json!({ "command": format!("ls '{}'", shared.path().display()) });
    assert_eq!(turn.call("shell", seen).await.unwrap()["success"], true);
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_reaches_a_local_service_it_names() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let (listener, name, mut connect) = turn.service();
    let result = turn.call("shell", connect.clone()).await.unwrap();
    let lacks = &result[REFUSED]["lacks"];
    assert_eq!(
        lacks,
        &json!([{ "name": name, "standing": "can_take" }]),
        "{result}"
    );
    connect[NEEDS] = json!([name]);
    let result = turn.call("shell", connect).await.unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert!(listener.accept().is_ok(), "the command connected");
    assert_eq!(
        turn.decisions().await,
        decided(&[(&name, "refused"), (&name, "taken")])
    );
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_the_person_allowed_for_the_session_is_open_to_its_later_turns() {
    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    let (listener, name, connect) = turn.service();
    let result = turn.call("shell", connect.clone()).await.unwrap();
    assert_eq!(result[REFUSED]["lacks"][0]["name"], name, "{result}");

    let turn = turn.next_remembering(&name.parse().unwrap()).await;
    let result = turn.call("shell", connect.clone()).await.unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert!(listener.accept().is_ok(), "the command connected");
    let mut named = connect.clone();
    named[NEEDS] = json!([name]);
    let result = turn.call("shell", named).await.unwrap();
    assert_eq!(result["success"], true, "{result}");

    // Forgotten while the turn runs, it is shut to the turn's next command.
    forget_what_is_remembered(&turn.state).await;
    let result = turn.call("shell", connect).await.unwrap();
    assert_eq!(result["success"], false, "{result}");
    assert_eq!(result[REFUSED]["lacks"][0]["name"], name, "{result}");
    turn.end().await;
}

/// Forget each answer the install remembers, as the person does in Settings.
async fn forget_what_is_remembered(state: &AppState) {
    for kept in state.storage.every_remembered_answer().await.unwrap() {
        crate::question::forget_remembered_answer(
            axum::extract::State(state.clone()),
            crate::config_change::RouteCaller::default(),
            axum::extract::Path(kept.id),
        )
        .await
        .unwrap();
    }
}

/// The agent can still see the tool it obtained during this turn.
/// Once the answer goes, that is no authority for a later schedule.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_tool_answer_cannot_be_saved_with_a_new_schedule() {
    let Some(turn) = turn_with(
        PermissionPreset::Workspace,
        Some(|| Ok(AnswerScope::Agent)),
        None,
        |config| {
            config.runtime.tools.permissions.allow = vec!["file_read".into()];
        },
    )
    .await
    else {
        return;
    };
    turn.call("mail", json!({})).await.unwrap();
    assert_eq!(
        turn.state
            .storage
            .every_remembered_answer()
            .await
            .unwrap()
            .len(),
        1
    );
    forget_what_is_remembered(&turn.state).await;
    let access = turn.reach.as_ref().unwrap().access();
    let stored = access.hand_on().await.stored_for_later();
    let limits = Limits::from_stored(stored.as_ref()).unwrap();
    let sender = limits.hold(&mut sandboxed_turn_config()).unwrap();
    assert_eq!(sender.standing(&tool_named("mail")), Standing::MustAsk);
    turn.end().await;
}

/// A yes given while the turn runs and remembered for the session is the
/// remembered one, and goes when that does. One given for the turn stays.
#[tokio::test(flavor = "multi_thread")]
async fn a_yes_remembered_during_a_turn_is_the_turns_until_it_is_forgotten() {
    use swage_protocol::client::question::{RememberedAnswer, RememberedFor};
    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    let session_id = turn.ctx.base.session_id().parse().unwrap();
    let access = TurnAccess::for_tests(&turn.state, session_id, PermissionPreset::Workspace);
    let notes = turn.notes.to_str().unwrap();
    for remembered in [
        Resource::folder(notes, LocationAccess::Write),
        "site:intranet.test".parse().unwrap(),
        "service:/run/engine.sock".parse().unwrap(),
    ] {
        let answer = RememberedAnswer {
            subject: QuestionSubject::for_resource(&remembered),
            remembered_for: RememberedFor::Session { session_id },
            leaves_out: Vec::new(),
        };
        let storage = &turn.state.storage;
        storage.remember_answer(answer, None).await.unwrap();
        access
            .keep(remembered.clone(), &Decision::Allowed(AnswerScope::Session))
            .await;
        assert_eq!(access.now().await.standing(&remembered), Standing::Has);
        forget_what_is_remembered(&turn.state).await;
        let standing = access.now().await.standing(&remembered);
        assert_eq!(standing, Standing::MustAsk, "{remembered}");

        access
            .keep(remembered.clone(), &Decision::Allowed(AnswerScope::Once))
            .await;
        assert_eq!(access.now().await.standing(&remembered), Standing::Has);
    }
    turn.end().await;
}

/// The person's own folders in the home folder are each asked for by name,
/// however long ago the yes for the home was given. Attaching it is what
/// opens it whole. A private place in it stays hidden from commands either way.
#[tokio::test(flavor = "multi_thread")]
async fn a_remembered_yes_for_the_home_folder_opens_what_programs_keep_there() {
    let mut env = crate::fixtures::ProcessEnvGuard::lock().await;
    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    env.set_var("HOME", &turn.notes);
    let home = turn.notes.clone();
    for folder in ["Documents", ".config", ".ssh"] {
        std::fs::create_dir(home.join(folder)).unwrap();
    }
    std::fs::write(home.join(".ssh/id_work"), "a private key").unwrap();
    let yes = Resource::folder(home.to_str().unwrap(), LocationAccess::Write);
    let turn = turn.next_remembering(&yes).await;
    let (letter, settings) = (home.join("Documents/letter"), home.join(".config/settings"));

    let write = |path: &Path| json!({ "path": path, "content": "written" });
    for kept in [&settings, &home.join(".profile")] {
        turn.call("file_write", write(kept)).await.unwrap();
        assert!(kept.exists());
    }
    let edit = |path: &Path| json!({ "path": path, "content": "written over" });
    std::fs::write(&letter, "mine").unwrap();
    for attempt in [write(&home.join("Documents/new")), edit(&letter)] {
        let refusal = Turn::refusal(turn.call("file_write", attempt).await.unwrap_err());
        assert_eq!(
            refusal["lacks"][0]["name"],
            format!("folder:{}", home.join("Documents").display())
        );
    }
    let command = json!({ "command": format!("echo over > '{}'", letter.display()) });
    let result = turn.call("shell", command).await.unwrap();
    assert_eq!(result["success"], false, "{result}");
    assert_eq!(std::fs::read_to_string(&letter).unwrap(), "mine");
    let read_the_key = json!({ "command": format!("cat '{}'/.ssh/*", home.display()) });
    let result = turn.call("shell", read_the_key.clone()).await.unwrap();
    assert_eq!(result["success"], false, "{result}");
    assert!(!result.to_string().contains("a private key"), "{result}");

    let topic = turn.state.topic_store.general_scope().await.unwrap();
    turn.state
        .storage
        .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "home".to_owned(),
            path: home.to_str().unwrap().to_owned(),
            permissions: vec!["read".to_owned(), "write".to_owned()],
            is_trusted: true,
        })
        .await
        .unwrap();
    turn.call("file_write", edit(&letter)).await.unwrap();
    assert_eq!(std::fs::read_to_string(&letter).unwrap(), "written over");
    let result = turn.call("shell", read_the_key).await.unwrap();
    assert!(!result.to_string().contains("a private key"), "{result}");
    turn.end().await;
}

/// The sandbox of these tests has no proxy in it, so what the proxy records is
/// written while the command runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_the_proxy_turned_away_from_a_site_is_told_how_to_have_it() {
    use swage_sandbox::EgressRecorder;
    let Some(turn) = turn_with(PermissionPreset::TakesWhatItNeeds, None, None, |config| {
        config.sandbox.network = swage_config::SandboxNetwork::Proxy;
    })
    .await
    else {
        return;
    };
    let proxy = crate::egress::AuditEgressRecorder::new(
        turn.state.storage.clone(),
        None,
        Some(turn.turn_id),
    );
    let turned_away = swage_sandbox::EgressConnection {
        host: "Files.example".into(),
        port: 443,
        method: "CONNECT".into(),
        verdict: swage_sandbox::EgressVerdict::Refused {
            reason: "nobody answers for it".into(),
        },
    };
    let fetch = json!({ "command": "sleep 1; false # get https://files.example/a" });
    let other = json!({ "command": "sleep 1; false" });
    let ((), fetched, other) = tokio::join!(
        async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            proxy.record(turned_away).await.unwrap();
        },
        turn.call("shell", fetch.clone()),
        turn.call("shell", other),
    );
    let fetched = fetched.unwrap();
    assert_eq!(
        fetched[REFUSED]["lacks"],
        json!([{ "name": "site:files.example", "standing": "can_take" }]),
        "{fetched}"
    );
    let words = fetched["sandbox_refused"].as_str().unwrap();
    assert!(words.contains("nobody answers for it"), "{words}");
    let other = other.unwrap();
    assert!(other.get(REFUSED).is_none(), "it names no site: {other}");

    // Named, the site is the run's.
    let mut named = fetch;
    named[NEEDS] = json!(["site:files.example"]);
    turn.call("shell", named).await.unwrap();
    assert_eq!(
        turn.decisions().await,
        decided(&[
            ("site:files.example", "refused"),
            ("site:files.example", "taken")
        ])
    );
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_has_a_tool_by_calling_it_and_is_offered_it_from_then_on() {
    let narrow = |config: &mut swage_config::ResolvedConfig| {
        config.runtime.tools.permissions.allow = vec!["shell".into()];
        config.runtime.tools.permissions.deny = vec!["url_*".into()];
    };
    let Some(mut turn) = turn_with(PermissionPreset::TakesWhatItNeeds, None, None, narrow).await
    else {
        return;
    };
    assert!(!turn.dispatcher.offered_tools().contains("file_write"));
    // As in a conversation that goes on sending the list it opened with.
    let opened_with = turn.dispatcher.tool_definitions();
    turn.dispatcher = turn.dispatcher.with_sent_definitions(opened_with.clone());
    let write = json!({ "path": turn.own.join("a"), "content": "a" });
    turn.call("file_write", write).await.unwrap();
    assert!(turn.dispatcher.offered_tools().contains("file_write"));
    let listed = turn.dispatcher.tool_definitions();
    assert_eq!(listed[..opened_with.len()], opened_with);
    let added: Vec<_> = listed[opened_with.len()..]
        .iter()
        .map(|definition| &definition["name"])
        .collect();
    assert_eq!(added, ["file_write"]);
    // What the person ruled out is refused in the same form, and recorded.
    let fetch = json!({ "url": "https://example.org/" });
    let refusal = Turn::refusal(turn.call("url_fetch", fetch).await.unwrap_err());
    assert_eq!(
        refusal["lacks"],
        json!([{ "name": "tool:url_fetch", "standing": "cannot_have" }])
    );
    assert_eq!(
        turn.decisions().await,
        decided(&[("tool:file_write", "taken"), ("tool:url_fetch", "refused")])
    );
    turn.end().await;
}

/// A direct caller with no way to ask cannot use a tool marked for
/// review, even when the preset would otherwise let it take the tool.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_outside_the_starting_list_cannot_run_without_its_review() {
    let narrow = |config: &mut swage_config::ResolvedConfig| {
        let permissions = &mut config.runtime.tools.permissions;
        permissions.allow = vec!["shell".into()];
        permissions.require_approval = vec![serde_json::from_value(json!("file_write")).unwrap()];
    };
    for preset in [
        PermissionPreset::TakesWhatItNeeds,
        PermissionPreset::UnrestrictedButAsks,
        PermissionPreset::Workspace,
    ] {
        let Some(turn) = turn_with(preset, None, None, narrow).await else {
            return;
        };
        let path = turn.own.join("a");
        let error = turn
            .call("file_write", json!({"path": path, "content":"a"}))
            .await;
        let refusal = Turn::refusal(error.unwrap_err());
        assert_eq!(refusal["lacks"][0]["because"], "nobody_to_ask", "{refusal}");
        assert!(!path.exists());
        turn.end().await;
    }
}

/// Where changes wait for a yes and nobody attends, the change goes to the
/// question that is left with the person, and none of it is made.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_waits_for_a_yes_where_nobody_attends() {
    let asking = PermissionChoice {
        preset: PermissionPreset::TakesWhatItNeeds,
        ask_before_changes: true,
    };
    let Some(turn) = turn(asking, None).await else {
        return;
    };
    let waits = turn.write("a", None).await.unwrap_err();
    assert!(
        matches!(waits, ToolError::RequiresApproval { .. }),
        "{waits:?}"
    );
    assert!(!turn.notes.join("a").exists());
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_command_leaves_the_sandbox_only_on_a_yes_and_only_for_itself() {
    let once: fn() -> _ = || Ok(AnswerScope::Once);
    let Some(allowed) = turn(PermissionPreset::TakesWhatItNeeds, Some(once)).await else {
        return;
    };
    let write = |name: &str, needs: Value| {
        let command = format!("echo x > '{}'", allowed.notes.join(name).display());
        json!({ "command": command, "needs": needs })
    };
    let result = allowed.call("shell", write("a", json!(["unconfined"])));
    assert_eq!(result.await.unwrap()["success"], true);
    assert!(allowed.notes.join("a").exists());
    let result = allowed.call("shell", write("b", json!([])));
    assert_eq!(result.await.unwrap()["success"], false);
    // A second command that names it is a second question, and one that names
    // it twice is no more than that.
    let twice = json!(["unconfined", "unconfined"]);
    let result = allowed.call("shell", write("c", twice));
    assert_eq!(result.await.unwrap()["success"], true);
    let person = allowed.ctx.person.as_ref().unwrap();
    assert_eq!(person.asked.lock().unwrap().len(), 2);
    allowed.end().await;

    let alone = turn(PermissionPreset::TakesWhatItNeeds, None)
        .await
        .unwrap();
    let refused = alone.write("a", Some(&["unconfined".to_owned()])).await;
    let refusal = Turn::refusal(refused.unwrap_err());
    assert_eq!(refusal["lacks"][0]["because"], "nobody_to_ask");
    assert!(!alone.notes.join("a").exists());
    alone.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_site_on_this_machine_opens_to_a_run_that_can_take_it_but_never_swage_itself() {
    use axum::routing::get;
    let site = axum::Router::new().route("/", get(|| async { "a site of the person's own" }));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });
    let fetch = json!({ "url": format!("http://127.0.0.1:{port}/") });

    let Some(free) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let result = free.call("url_fetch", fetch.clone()).await.unwrap();
    assert!(result.to_string().contains("the person's own"), "{result}");
    assert_eq!(
        free.decisions().await,
        decided(&[("site:127.0.0.1", "taken")])
    );
    let strict = turn(PermissionPreset::Workspace, None).await.unwrap();
    let refusal = Turn::refusal(strict.call("url_fetch", fetch.clone()).await.unwrap_err());
    assert_eq!(
        refusal["lacks"],
        json!([{ "name": "site:127.0.0.1", "standing": "must_ask", "because": "nobody_to_ask" }])
    );
    strict.end().await;

    free.end().await;

    let own = turn_with(PermissionPreset::TakesWhatItNeeds, None, Some(port), |_| {})
        .await
        .unwrap();
    let error = own.call("url_fetch", fetch).await.unwrap_err();
    assert!(error.to_string().contains("Swage's own address"), "{error}");
    server.abort();
    own.end().await;
}

#[test]
fn a_complaint_is_read_for_the_path_it_names() {
    for (line, path) in [
        (
            "touch: cannot touch '/srv/a b': Read-only file system",
            "/srv/a b",
        ),
        (
            "sh: 1: cannot create /srv/a: Read-only file system",
            "/srv/a",
        ),
        (
            "mkdir: cannot create directory ‘/srv/a’: Permission denied",
            "/srv/a",
        ),
        (
            "OSError: [Errno 30] Read-only file system: '/srv/a'",
            "/srv/a",
        ),
        ("bash: /srv/a: Read-only file system", "/srv/a"),
    ] {
        let complaint = Complaint::in_output(line).unwrap();
        assert_eq!(complaint.paths, [PathBuf::from(path)], "{line}");
    }
    let nameless = Complaint::in_output("touch: cannot touch 'a': Read-only file system").unwrap();
    assert!(nameless.paths.is_empty() && nameless.of_a_read_only_mount);
    assert!(Complaint::in_output("all well\n/srv/a").is_none());
}

/// A folder covers what is inside it, so a call that names both asks for the
/// one, whichever it names first.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_and_one_inside_it_are_asked_about_once() {
    for inner_first in [false, true] {
        let once: fn() -> _ = || Ok(AnswerScope::Once);
        let Some(turn) = turn(PermissionPreset::Workspace, Some(once)).await else {
            return;
        };
        let inner = turn.notes.join("inner");
        std::fs::create_dir(&inner).unwrap();
        let mut needs = vec![turn.notes_name(), format!("folder:{}", inner.display())];
        if inner_first {
            needs.reverse();
        }
        let result = turn.write("a", Some(&needs)).await.unwrap();
        assert_eq!(result["success"], true, "{result}");
        let person = turn.ctx.person.clone().unwrap();
        let asked = person.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "{asked:?}");
        turn.end().await;
    }
}

/// A program that confines itself is told of the machine as each way of
/// running gives it: the whole of it but the private places where a short
/// list asks, all of it and the network without limits, and otherwise only
/// what the run has, which grows with what it takes.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_is_told_to_hold_what_each_way_of_running_holds() {
    use PermissionPreset::{TakesWhatItNeeds, Unrestricted, UnrestrictedButAsks, Workspace};
    let root = PathBuf::from("/");
    for (preset, whole_machine, private_hidden, network) in [
        (Unrestricted, true, false, true),
        (UnrestrictedButAsks, true, true, false),
        (TakesWhatItNeeds, false, true, false),
        (Workspace, false, true, false),
    ] {
        let Some(turn) = turn_with(preset, None, Some(4180), |_| {}).await else {
            return;
        };
        let granted = turn.reach.clone().unwrap();
        let reach = granted.reach().await.unwrap();
        let private = turn.state.config_root.canonicalize().unwrap();
        assert_eq!(
            reach.write_paths.contains(&root),
            whole_machine,
            "{preset:?}"
        );
        assert_eq!(
            reach.masked_paths.contains(&private),
            private_hidden,
            "{preset:?}"
        );
        assert_eq!(
            reach.host_network && reach.refused_ports.is_empty(),
            network,
            "{preset:?}"
        );

        assert!(!reach.write_paths.contains(&turn.notes));
        if preset == TakesWhatItNeeds {
            let name = turn.notes_name();
            turn.write("a", Some(std::slice::from_ref(&name)))
                .await
                .unwrap();
            let reach = granted.reach().await.unwrap();
            assert!(reach.write_paths.contains(&turn.notes));
        }
        if let Some(guard) = turn.guard {
            guard.shutdown().await.unwrap();
        }
    }
}

/// With the sandbox switched off nothing of the run's is confined, so a
/// command of a program's own that would leave its sandbox has no yes to wait
/// for, however the agent runs.
#[tokio::test]
async fn with_the_sandbox_off_a_run_is_already_unconfined() {
    let (mut state, _) = crate::test_support::make_state_with_session(Vec::new()).await;
    let agent_config = AgentConfig {
        permission_preset: PermissionPreset::Workspace,
        ..AgentConfig::new("gateway")
    };
    for (enabled, standing) in [(true, Standing::MustAsk), (false, Standing::Has)] {
        state.config.sandbox.enabled = enabled;
        let access = TurnAccess::of_test_turn(&state, &agent_config);
        let unconfined = Resource::here(ResourceItem::Unconfined);
        assert_eq!(access.now().await.standing(&unconfined), standing);
    }
}

/// A record that could not be written is written by the next call, and the
/// run has nothing until then.
#[tokio::test]
async fn what_a_run_has_is_on_the_record_before_any_call_uses_it() {
    let storage = Arc::new(crate::test_support::MockStorage::new());
    let (state, session_id) =
        crate::test_support::make_state_with_storage(Vec::new(), Arc::clone(&storage)).await;
    let access = TurnAccess::for_tests(&state, session_id, PermissionPreset::Unrestricted);
    let account = access.now().await;
    let site = Resource::here(ResourceItem::Site {
        host: "files.example".into(),
    });
    let call = RecordedCall {
        tool: "shell".into(),
        session_id: session_id.to_string(),
        owner: QuestionOwner::Turn(Uuid::new_v4()).into(),
        call_id: None,
    };
    let note = || access.note_had(&account, &site, &call);

    storage.fail_audit_writes.store(true, Ordering::SeqCst);
    assert!(note().await.is_err());
    assert!(note().await.is_err());
    storage.fail_audit_writes.store(false, Ordering::SeqCst);
    let (first, second) = tokio::join!(note(), note());
    first.unwrap();
    second.unwrap();
    let events = state.storage.list_audit_events().await.unwrap();
    let noted = events
        .iter()
        .filter(|event| event.event_kind == "resource_decided");
    assert_eq!(noted.count(), 1);
}

/// Ask for the login `$1` as `swage-login` does and print what comes back.
const ASK_FOR_LOGIN: &str = r#"python3 -c '
import json, os, socket, sys
asked = socket.socket(socket.AF_UNIX)
asked.connect(os.environ["SWAGE_LOGIN_SOCKET"])
request = {"name": sys.argv[1], "part": sys.argv[2], "call": os.environ.get("SWAGE_LOGIN_CALL")}
asked.sendall(json.dumps(request).encode() + b"\n")
answer = json.loads(asked.makefile().readline())
print(answer.get("given") or answer["refused"])
sys.exit("given" not in answer)
'"#;

impl Turn {
    async fn store_login(
        &self,
        name: &str,
        value: &str,
        agents: Option<&[&str]>,
        waits_for_yes: bool,
    ) -> Uuid {
        self.state
            .secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: name.into(),
                material_kind: "password".into(),
                owner_kind: "operator".into(),
                backend_kind: "managed".into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: Some(value.into()),
                external_reference: None,
                details: swage_protocol::hosting::LoginDetails {
                    username: Some("ada@example.org".into()),
                    agents: agents
                        .map(|agents| agents.iter().map(|agent| (*agent).to_owned()).collect()),
                    waits_for_yes,
                    ..Default::default()
                },
            })
            .await
            .unwrap()
            .id
    }

    async fn shell(&self, command: &str, needs: &[&str]) -> Result<Value, ToolError> {
        let mut params = json!({ "command": command });
        if !needs.is_empty() {
            params[NEEDS] = json!(needs);
        }
        self.dispatcher
            .dispatch("shell", params, &self.ctx, "gateway")
            .await
            .map(|output| output.result)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_fetches_a_login_under_the_sandbox_and_out_of_it() {
    let _env = crate::secret::tests::with_secret_env().await;
    for (preset, decision) in [
        (PermissionPreset::TakesWhatItNeeds, "taken"),
        (PermissionPreset::Unrestricted, "had"),
    ] {
        // Nobody attends the turn, as nobody attends a schedule's.
        let Some(turn) = turn(preset, None).await else {
            return;
        };
        let id = turn
            .store_login("Mail", "a-stored-password", None, false)
            .await;
        let result = turn
            .shell(
                &format!(
                    "test -L \"${{PATH%%:*}}/swage-login\" && echo on-the-path\n\
                     [ \"$({ASK_FOR_LOGIN} mail value)\" = a-stored-password ] && echo same\n\
                     {ASK_FOR_LOGIN} mail username\n\
                     echo \"at $SWAGE_LOGIN_SOCKET\""
                ),
                &[],
            )
            .await
            .unwrap();
        let output = result["output"].as_str().unwrap();
        for said in ["on-the-path", "same", "ada@example.org"] {
            assert!(output.contains(said), "{preset:?}: {result}");
        }
        assert!(result.get(REFUSED).is_none(), "{result}");

        let kept = turn.state.storage.get_secret(id).await.unwrap().unwrap();
        assert!(kept.last_used_at.is_some(), "the fetch is its last use");
        let events = turn.state.storage.list_audit_events().await.unwrap();
        let fetched: Vec<_> = events
            .iter()
            .filter(|event| event.event_kind == "accessed" && event.entity_id == id.to_string())
            .collect();
        assert_eq!(fetched.len(), 2, "each fetch is on the record");
        for event in fetched {
            assert_eq!(event.metadata["detail"]["by"], "swage-login");
            assert_eq!(event.metadata["detail"]["agent_id"], "gateway");
            assert_eq!(event.metadata["detail"]["turn_id"], json!(turn.turn_id));
            assert!(event.session_id.is_some());
        }
        let decided = turn.decided().await;
        assert_eq!(decided.len(), 1, "{decided:?}");
        assert_eq!(decided[0]["resource"], "login:Mail");
        assert_eq!(decided[0]["tool"], "swage-login");
        assert_eq!(decided[0]["decision"], decision);

        let socket = output
            .lines()
            .find_map(|line| line.strip_prefix("at "))
            .map(PathBuf::from)
            .unwrap();
        assert!(socket.exists());
        let Turn {
            dispatcher,
            reach,
            guard,
            ..
        } = turn;
        if let Some(guard) = guard {
            guard.shutdown().await.unwrap();
        }
        drop((dispatcher, reach));
        assert!(!socket.exists(), "nothing is given once the run has ended");
        assert!(!socket.with_extension("bin").exists());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_is_refused_a_login_its_agent_may_not_use() {
    let _env = crate::secret::tests::with_secret_env().await;
    for preset in [
        PermissionPreset::TakesWhatItNeeds,
        PermissionPreset::Unrestricted,
    ] {
        let Some(turn) = turn(preset, None).await else {
            return;
        };
        let bank = turn
            .store_login("bank", "the-bank-password", Some(&["accounts"]), false)
            .await;
        turn.store_login("mail", "a-stored-password", None, false)
            .await;
        let result = turn
            .shell(&format!("{ASK_FOR_LOGIN} bank value"), &[])
            .await
            .unwrap();
        assert_eq!(result["success"], false, "{result}");
        assert!(!result.to_string().contains("the-bank-password"));
        assert_eq!(
            result[REFUSED],
            json!({
                "lacks": [{ "name": "login:bank", "standing": "cannot_have" }],
                "open": ["login:mail"],
                "name_in": "needs",
            })
        );
        assert_eq!(turn.decided().await[0]["decision"], "refused");
        let kept = turn.state.storage.get_secret(bank).await.unwrap().unwrap();
        assert!(kept.last_used_at.is_none());

        // A login there is none of is told apart from one that is withheld.
        let result = turn
            .shell(&format!("{ASK_FOR_LOGIN} post value"), &[])
            .await
            .unwrap();
        assert_eq!(
            result[REFUSED]["lacks"],
            json!([{ "name": "login:post", "standing": "cannot_have", "because": "not_found" }])
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_strict_run_has_the_logins_that_name_its_agent() {
    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    turn.store_login("mail", "a-stored-password", Some(&["gateway"]), false)
        .await;
    turn.store_login("backup", "another-password", None, false)
        .await;
    let given = turn
        .shell(&format!("{ASK_FOR_LOGIN} mail value > /dev/null"), &[])
        .await
        .unwrap();
    assert_eq!(given["success"], true, "{given}");
    let withheld = turn
        .shell(&format!("{ASK_FOR_LOGIN} backup value"), &[])
        .await
        .unwrap();
    assert_eq!(withheld["success"], false, "{withheld}");
    assert_eq!(
        withheld[REFUSED]["lacks"],
        json!([{ "name": "login:backup", "standing": "must_ask" }])
    );
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_yes_names_the_page_and_opens_only_that_login_on_that_site() {
    let _env = crate::secret::tests::with_secret_env().await;
    for (preset, marked) in [
        (PermissionPreset::Workspace, false),
        (PermissionPreset::TakesWhatItNeeds, true),
    ] {
        let Some(turn) = turn(preset, Some(|| Ok(AnswerScope::Session))).await else {
            return;
        };
        let id = turn
            .store_login("mail", "a-mail-password", None, marked)
            .await;
        let login = turn.state.storage.get_secret(id).await.unwrap().unwrap();
        for _ in 0..2 {
            turn.dispatcher
                .dispatch(
                    "secret_echo",
                    json!({"secret": login.reference}),
                    &turn.ctx,
                    "gateway",
                )
                .await
                .unwrap();
        }
        let person = turn.ctx.person.as_ref().unwrap();
        let asked = person.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].contains("https://example.org/") && asked[0].contains("mail"));
        let kept = turn.state.storage.every_remembered_answer().await.unwrap();
        let entry = |site: &str| QuestionSubject::Secret {
            secret_id: id,
            name: "mail".into(),
            site: site.into(),
        };
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].answer.subject, entry("https://example.org"));
        assert!(
            !kept[0]
                .answer
                .subject
                .covers(&entry("https://elsewhere.org"))
        );
        let program = turn
            .shell(&format!("{ASK_FOR_LOGIN} mail value"), &[])
            .await
            .unwrap();
        assert_eq!(lacks(&program)[0]["standing"], "must_ask", "{program}");
        turn.end().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_revoked_marked_or_ended_during_unlock_is_never_entered_on_the_page() {
    for change in ["revoke", "mark", "expire"] {
        Box::pin(check_entry_after_unlock(change)).await;
    }
}

async fn check_entry_after_unlock(change: &str) {
    use tokio::io::AsyncWriteExt;

    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let (store, listener) = swage_sandbox::SocketManager::create("store").unwrap();
    let login = turn
        .state
        .secret_manager
        .store_secret(swage_storage::NewSecretRecord {
            id: Uuid::new_v4(),
            name: "mail".into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: crate::secret::COMMAND_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            external_reference: Some(format!(
                "exec python3 -c 'import socket, sys; s = socket.socket(socket.AF_UNIX); \
                 s.connect(sys.argv[1]); print(s.recv(128).decode())' '{}'",
                store.path().display()
            )),
            metadata: json!({}),
            value: None,
            details: LoginDetails {
                kept_until: Some(swage_storage::KeptUntil::Date {
                    at: chrono::Utc::now() + chrono::Duration::hours(1),
                }),
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let enter = turn.dispatcher.dispatch(
        "secret_echo",
        json!({"secret": login.reference}),
        &turn.ctx,
        "gateway",
    );
    let changed = async {
        let (mut unlock, _) = listener.accept().await.unwrap();
        if change == "revoke" {
            turn.state
                .secret_manager
                .revoke_secret(login.id)
                .await
                .unwrap();
        } else if change == "mark" {
            turn.state
                .secret_manager
                .change_secret(
                    login.id,
                    crate::secret::ChangeSecretRequest {
                        name: "mail".into(),
                        details: LoginDetails {
                            waits_for_yes: true,
                            ..Default::default()
                        },
                    },
                )
                .await
                .unwrap();
        } else {
            // Its date comes, with nothing about the login edited.
            let past = chrono::Utc::now() - chrono::Duration::seconds(1);
            let store = turn.state.config_root.join(crate::startup::STORE_FILE);
            rusqlite::Connection::open(store)
                .unwrap()
                .execute("UPDATE secrets SET kept_until = ?1", [past.to_rfc3339()])
                .unwrap();
        }
        unlock.write_all(b"mail-password").await.unwrap();
    };
    let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(enter, changed)
    })
    .await
    .unwrap();
    let refused = result.expect_err(&format!("{change}: the page received the login"));
    let ToolError::ResourceRefused { refusal, .. } = &refused else {
        panic!("{change}: {refused}");
    };
    let standing = if change == "mark" {
        Standing::MustAsk
    } else {
        Standing::CannotHave
    };
    assert_eq!(refusal.lacks[0].standing, standing, "{change}");
    let events = turn.state.storage.list_audit_events().await.unwrap();
    assert!(
        !events.iter().any(|event| event.event_kind == "accessed"),
        "{change}: the record says the page was given what it was refused"
    );
    turn.end().await;
}

/// A helper is built with no conversation of its own, and learns with its
/// first command which one it works in. What the person remembered there is
/// open to that command, and asked about by none.
#[tokio::test(flavor = "multi_thread")]
async fn a_helpers_first_command_has_what_was_remembered_in_its_conversation() {
    use swage_protocol::client::question::{RememberedAnswer, RememberedFor};

    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) =
        delegated_turn(PermissionPreset::Workspace, Some(|| Ok(AnswerScope::Once))).await
    else {
        return;
    };
    let person = turn.ctx.person.clone().unwrap();
    let id = turn
        .store_login("bank", "a-bank-password", None, true)
        .await;
    let folder = QuestionSubject::Location {
        path: turn.notes.display().to_string(),
        access: swage_protocol::client::question::LocationAccess::Write,
    };
    let login = QuestionSubject::Resource {
        resource: turn.login(id).await,
    };
    for subject in [folder, login] {
        turn.state
            .storage
            .remember_answer(
                RememberedAnswer {
                    subject,
                    remembered_for: RememberedFor::Session {
                        session_id: person.session_id,
                    },
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
    }
    let command = format!(
        "echo written > '{}' && {ASK_FOR_LOGIN} bank username",
        turn.notes.join("first").display()
    );
    let result = turn
        .shell(&command, &[&turn.notes_name(), "login:bank"])
        .await
        .unwrap();
    assert_eq!(result["success"], true, "{result}");
    assert!(turn.notes.join("first").exists());
    assert!(
        person.asked.lock().unwrap().is_empty(),
        "the person had answered already"
    );
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mark_during_the_command_decision_ends_its_one_off_yes() {
    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn(PermissionPreset::Workspace, Some(|| Ok(AnswerScope::Once))).await else {
        return;
    };
    turn.store_login("mail", "a-mail-password", None, false)
        .await;
    let store = turn.state.config_root.join(crate::startup::STORE_FILE);
    rusqlite::Connection::open(store)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER mark_during_answer AFTER INSERT ON audit_events
             WHEN NEW.event_kind = 'resource_decided'
                  AND json_extract(NEW.metadata_json, '$.decision') = 'allowed'
             BEGIN
                 UPDATE secrets SET waits_for_yes = 1, times_marked = times_marked + 1
                 WHERE name = 'mail';
             END;",
        )
        .unwrap();
    let command = format!("{ASK_FOR_LOGIN} mail value");
    let refusal = Turn::refusal(turn.shell(&command, &["login:mail"]).await.unwrap_err());
    assert_eq!(refusal["lacks"][0]["standing"], "must_ask", "{refusal}");
    let decided = turn.decisions().await;
    assert_eq!(
        decided,
        [("login:mail", "asked"), ("login:mail", "allowed")]
            .map(|(login, decision)| (login.to_owned(), decision.to_owned()))
    );
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_marked_login_waits_for_a_yes_given_to_the_call_that_runs_the_program() {
    let _env = crate::secret::tests::with_secret_env().await;
    let once: fn() -> _ = || Ok(AnswerScope::Once);
    let Some(attended) = turn(PermissionPreset::TakesWhatItNeeds, Some(once)).await else {
        return;
    };
    attended
        .store_login("bank", "the-bank-password", None, true)
        .await;
    let fetch = format!("{ASK_FOR_LOGIN} bank value > /dev/null");
    let printed = format!("{ASK_FOR_LOGIN} bank value");
    let refused = attended.shell(&printed, &[]).await.unwrap();
    assert_eq!(
        refused[REFUSED]["lacks"],
        json!([{ "name": "login:bank", "standing": "must_ask" }])
    );
    let person = attended.ctx.person.clone().unwrap();
    assert!(person.asked.lock().unwrap().is_empty());
    let given = attended.shell(&fetch, &["login:bank"]).await.unwrap();
    assert_eq!(given["success"], true, "{given}");
    let asked = person.asked.lock().unwrap().clone();
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].contains("this command only"), "{asked:?}");
    // The yes was for that command.
    let refused = attended.shell(&printed, &[]).await.unwrap();
    assert_eq!(
        refused[REFUSED]["lacks"],
        json!([{ "name": "login:bank", "standing": "must_ask" }])
    );
    let given = attended.shell(&fetch, &["login:bank"]).await.unwrap();
    assert_eq!(given["success"], true, "{given}");
    assert_eq!(person.asked.lock().unwrap().len(), 2);
    attended.end().await;

    let alone = turn(PermissionPreset::TakesWhatItNeeds, None)
        .await
        .unwrap();
    alone
        .store_login("bank", "the-bank-password", None, true)
        .await;
    let refusal = Turn::refusal(alone.shell(&fetch, &["login:bank"]).await.unwrap_err());
    assert_eq!(
        refusal["lacks"],
        json!([{ "name": "login:bank", "standing": "must_ask", "because": "nobody_to_ask" }])
    );
    alone.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_yes_given_to_one_command_is_no_other_programs() {
    let _env = crate::secret::tests::with_secret_env().await;
    let once: fn() -> _ = || Ok(AnswerScope::Once);
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, Some(once)).await else {
        return;
    };
    turn.store_login("bank", "the-bank-password", None, true)
        .await;
    let own = turn.own.display();
    // A program nobody allowed the login to asks while the command that was
    // allowed it runs.
    let other = format!(
        "cd '{own}'; until [ -e allowed ]; do sleep 0.05; done\n\
         {ASK_FOR_LOGIN} bank value; touch asked"
    );
    let allowed = format!(
        "cd '{own}'; touch allowed; until [ -e asked ]; do sleep 0.05; done\n\
         {ASK_FOR_LOGIN} bank value > /dev/null"
    );
    let (other, allowed) = tokio::time::timeout(std::time::Duration::from_secs(60), async {
        tokio::join!(
            turn.shell(&other, &[]),
            turn.shell(&allowed, &["login:bank"])
        )
    })
    .await
    .expect("each command waits for the other alone");
    let allowed = allowed.unwrap();
    assert_eq!(allowed["success"], true, "{allowed}");
    assert_eq!(
        other.unwrap()[REFUSED]["lacks"],
        json!([{ "name": "login:bank", "standing": "must_ask" }])
    );
    turn.end().await;
}

/// What the program at the other end of `ask` is refused, by name.
fn lacks(result: &Value) -> Value {
    result[REFUSED]["lacks"].clone()
}

impl Turn {
    /// What the person keeps with the login `id` now, changed by `change`.
    async fn person_changes(&self, id: Uuid, change: impl FnOnce(&mut LoginDetails)) {
        let kept = self.state.storage.get_secret(id).await.unwrap().unwrap();
        let mut details = kept.details;
        change(&mut details);
        self.state
            .secret_manager
            .change_secret(
                id,
                crate::secret::ChangeSecretRequest {
                    name: kept.name,
                    details,
                },
            )
            .await
            .unwrap();
    }

    /// Keep the person's yes to `subject` for every conversation.
    async fn allowed_for_good(&self, subject: QuestionSubject) {
        self.state
            .storage
            .remember_answer(
                swage_protocol::client::question::RememberedAnswer {
                    subject,
                    remembered_for: swage_protocol::client::question::RememberedFor::Everywhere,
                    leaves_out: Vec::new(),
                },
                None,
            )
            .await
            .unwrap();
    }

    async fn login(&self, id: Uuid) -> Resource {
        crate::login::resource(&self.state.storage.get_secret(id).await.unwrap().unwrap())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn recording_a_yes_after_a_mark_cannot_restore_it_for_a_program_or_site() {
    use swage_protocol::client::question::{RememberedAnswer, RememberedFor};

    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    let id = turn
        .store_login("bank", "a-bank-password", None, false)
        .await;
    let login = turn.login(id).await;
    turn.person_changes(id, |details| details.waits_for_yes = true)
        .await;
    for subject in [
        QuestionSubject::for_resource(&login),
        QuestionSubject::Secret {
            secret_id: id,
            name: "bank".into(),
            site: "https://bank.example".into(),
        },
    ] {
        let answer = RememberedAnswer {
            subject,
            remembered_for: RememberedFor::Everywhere,
            leaves_out: Vec::new(),
        };
        let storage = &turn.state.storage;
        let stale = storage
            .remember_answer_if_current(answer.clone(), None, Some((id, 0)))
            .await;
        assert!(matches!(
            stale,
            Err(swage_core::StorageError::ConstraintViolation(_))
        ));
        assert!(storage.every_remembered_answer().await.unwrap().is_empty());
        let kept = storage
            .remember_answer_if_current(answer, None, Some((id, 1)))
            .await
            .unwrap();
        storage
            .forget_answer(kept.id, "operator_http", None)
            .await
            .unwrap();
    }
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mark_ends_each_yes_given_before_it_and_none_given_after() {
    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let must_ask = json!([{ "name": "login:bank", "standing": "must_ask" }]);
    let fetch = format!("{ASK_FOR_LOGIN} bank value > /dev/null");
    let printed = format!("{ASK_FOR_LOGIN} bank value");
    let bank = turn
        .store_login("bank", "the-bank-password", None, false)
        .await;

    // Taken by the turn, with nobody asked, and allowed for good.
    assert_eq!(turn.shell(&fetch, &[]).await.unwrap()["success"], true);
    let allowed = QuestionSubject::for_resource(&turn.login(bank).await);
    turn.allowed_for_good(allowed.clone()).await;
    turn.allowed_for_good(QuestionSubject::Secret {
        secret_id: bank,
        name: "bank".into(),
        site: "https://bank.example".into(),
    })
    .await;
    turn.person_changes(bank, |details| details.waits_for_yes = true)
        .await;
    let refused = turn.shell(&printed, &[]).await.unwrap();
    assert_eq!(lacks(&refused), must_ask, "{refused}");
    let kept = turn.state.storage.every_remembered_answer().await.unwrap();
    assert!(kept.is_empty(), "{kept:?}");

    // A yes given since the mark counts as it was given, and a change to
    // something else ends nothing.
    turn.allowed_for_good(allowed).await;
    turn.person_changes(bank, |details| details.purpose = Some("money".into()))
        .await;
    assert_eq!(turn.shell(&fetch, &[]).await.unwrap()["success"], true);
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_takes_nothing_over_from_another_of_its_name() {
    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let bank = turn
        .store_login("bank", "the-bank-password", None, false)
        .await;
    let fetch = format!("{ASK_FOR_LOGIN} bank value > /dev/null");
    assert_eq!(turn.shell(&fetch, &[]).await.unwrap()["success"], true);
    turn.state.secret_manager.remove_secret(bank).await.unwrap();

    turn.store_login("bank", "another-password", None, true)
        .await;
    let refused = turn
        .shell(&format!("{ASK_FOR_LOGIN} bank value"), &[])
        .await
        .unwrap();
    assert_eq!(
        lacks(&refused),
        json!([{ "name": "login:bank", "standing": "must_ask" }]),
        "{refused}"
    );
    turn.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_of_logins_that_cannot_be_read_gives_none() {
    let _env = crate::secret::tests::with_secret_env().await;
    for preset in [
        PermissionPreset::Unrestricted,
        PermissionPreset::UnrestrictedButAsks,
        PermissionPreset::TakesWhatItNeeds,
        PermissionPreset::Workspace,
    ] {
        let Some(turn) = turn(preset, None).await else {
            return;
        };
        let bank = turn
            .store_login("bank", "the-bank-password", Some(&["accounts"]), true)
            .await;
        let bank = turn.login(bank).await;
        let access = TurnAccess {
            place: None,
            delegated_session: Default::default(),
            state: turn.state.clone(),
            config: {
                let mut config = sandboxed_turn_config();
                config.permission_preset = preset;
                config
            },
            agent_config: AgentConfig::new("gateway"),
            session_metadata: None,
            topic_id: None,
            active_workspace_attachment_id: None,
            session_id: None,
            handed_on: None,
            taken: Default::default(),
            logins: Default::default(),
        };
        let store = turn.state.config_root.join(crate::startup::STORE_FILE);
        rusqlite::Connection::open(store)
            .unwrap()
            .execute("UPDATE secrets SET created_at = 'unreadable'", [])
            .unwrap();
        assert!(turn.state.secret_manager.usable_logins().await.is_err());
        assert_eq!(
            access.now().await.standing(&bank),
            Standing::CannotHave,
            "{preset:?}"
        );
        assert!(
            access.offered_logins().await.is_err(),
            "an agent that asks is not told that there are none"
        );
        turn.end().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_a_program_was_given_stays_blanked_while_the_program_can_print_it() {
    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let own = turn.own.display();
    for how in ["revoked", "removed", "replaced", "ended"] {
        let value = format!("the-{how}-password");
        let id = turn.store_login(how, &value, None, false).await;
        let holds = format!(
            "cd '{own}'; held=\"$({ASK_FOR_LOGIN} {how} value)\"; touch {how}-held\n\
             until [ -e {how}-gone ]; do sleep 0.05; done; echo \"holds $held\""
        );
        let goes = async {
            while !turn.own.join(format!("{how}-held")).exists() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            let secrets = &turn.state.secret_manager;
            match how {
                "revoked" => drop(secrets.revoke_secret(id).await.unwrap()),
                "removed" => drop(secrets.remove_secret(id).await.unwrap()),
                "replaced" => drop(
                    secrets
                        .rotate_secret(
                            id,
                            crate::secret::RotateSecretRequest {
                                value: Some("a-newer-password".into()),
                                external_reference: None,
                                metadata: None,
                            },
                        )
                        .await
                        .unwrap(),
                ),
                _ => {
                    let store = turn.state.config_root.join(crate::startup::STORE_FILE);
                    rusqlite::Connection::open(store)
                        .unwrap()
                        .execute(
                            "UPDATE secrets SET kept_until_kind = 'date', kept_until = ?2
                             WHERE id = ?1",
                            [id.to_string(), "2026-01-01T00:00:00+00:00".into()],
                        )
                        .unwrap();
                    secrets.remove_ended().await.unwrap();
                }
            }
            std::fs::write(turn.own.join(format!("{how}-gone")), "").unwrap();
        };
        let (result, ()) = tokio::join!(turn.shell(&holds, &[]), goes);
        let mut result = result.unwrap().to_string();
        assert!(result.contains("holds"), "{result}");
        let masked = turn.state.storage.registered_secret_values();
        masked.mask(&mut result);
        assert!(!result.contains(&value), "{how}: {result}");
    }
    turn.end().await;
}

/// An agent is shown a login as `login:` and its name, and a login can be
/// called `login:` and another's name.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_is_fetched_under_the_name_an_agent_is_shown_for_it() {
    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    turn.store_login("login:mail", "the-other-password", None, false)
        .await;
    turn.store_login("mail", "the-mail-password", None, false)
        .await;
    let result = turn
        .shell(
            &format!(
                "[ \"$({ASK_FOR_LOGIN} login:mail value)\" = the-mail-password ] && echo mails\n\
                 [ \"$({ASK_FOR_LOGIN} login:login:mail value)\" = the-other-password ] && echo others"
            ),
            &[],
        )
        .await
        .unwrap();
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("mails"), "{result}");
    assert!(output.contains("others"), "{result}");
    turn.end().await;
}

/// The person's password store can take a minute to be unlocked. The turn is
/// over when it is over, and nothing is given after that.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetch_that_still_waits_does_not_keep_the_turns_logins_open() {
    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn(PermissionPreset::Unrestricted, None).await else {
        return;
    };
    let asked = turn.own.join("asked");
    turn.state
        .secret_manager
        .store_secret(swage_storage::NewSecretRecord {
            id: Uuid::new_v4(),
            name: "mail".into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: crate::secret::COMMAND_BACKEND.into(),
            scope_kind: "global".into(),
            scope_id: None,
            external_reference: Some(format!("touch '{}'; sleep 20", asked.display())),
            metadata: json!({}),
            value: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    let result = turn
        .shell("echo \"at $SWAGE_LOGIN_SOCKET\"", &[])
        .await
        .unwrap();
    let output = result["output"].as_str().unwrap();
    let socket = PathBuf::from(output.trim().strip_prefix("at ").unwrap());
    let mut program = tokio::net::UnixStream::connect(&socket).await.unwrap();
    tokio::io::AsyncWriteExt::write_all(&mut program, b"{\"name\":\"mail\",\"part\":\"value\"}\n")
        .await
        .unwrap();
    for _ in 0..250 {
        if asked.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(asked.exists(), "the store is being asked");
    let Turn {
        dispatcher,
        reach,
        guard,
        ..
    } = turn;
    if let Some(guard) = guard {
        guard.shutdown().await.unwrap();
    }
    drop((dispatcher, reach));
    assert!(!socket.exists(), "nothing is given once the run has ended");
}

/// A folder the person opens to a worker with a directory of its own is open
/// to the command that asked, for however long they said.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_allowed_to_a_placed_worker_is_open_to_its_command() {
    let answers: [fn() -> Result<AnswerScope, QuestionError>; 2] =
        [|| Ok(AnswerScope::Once), || Ok(AnswerScope::Session)];
    for answer in answers {
        let Some(turn) = Box::pin(turn_built(
            Limits::NONE,
            Whose::APlacedWorkers,
            PermissionPreset::Workspace,
            Some(answer),
            None,
            |_| {},
        ))
        .await
        else {
            return;
        };
        let name = turn.notes_name();
        let result = turn
            .write("a", Some(std::slice::from_ref(&name)))
            .await
            .unwrap();
        assert_eq!(result["success"], true, "{result}");
        assert!(turn.notes.join("a").exists());
        turn.end().await;
    }
}

/// Each command hears of the logins it was refused and of no other's,
/// whatever its output holds.
#[tokio::test(flavor = "multi_thread")]
async fn a_refused_login_is_told_to_the_command_that_asked_for_it() {
    let _env = crate::secret::tests::with_secret_env().await;
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    turn.store_login("mail", "a-stored-password", Some(&["accounts"]), false)
        .await;
    let quiet = turn
        .shell(
            &format!("{ASK_FOR_LOGIN} mail value > /dev/null 2>&1; true"),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        lacks(&quiet),
        json!([{ "name": "login:mail", "standing": "cannot_have" }])
    );
    for mentioned in ["login:mail2", "login:mail"] {
        let other = turn.shell(&format!("echo {mentioned}"), &[]).await.unwrap();
        assert!(other.get(REFUSED).is_none(), "{other}");
    }
    turn.end().await;
}

/// Switching off questions (`dangerously_skip_permissions`) skips folder and
/// site read prompts in a session without Ask before changes. In a session
/// with Ask before changes on, already-allowed reads still run unasked, while
/// otherwise required folder and site read questions are not skipped.
#[tokio::test(flavor = "multi_thread")]
async fn switching_off_questions_skips_read_prompts_unless_ask_before_changes_is_on() {
    use axum::routing::get;
    let site = axum::Router::new().route("/", get(|| async { "local read" }));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move { axum::serve(listener, site).await.unwrap() });
    let fetch = json!({ "url": format!("http://127.0.0.1:{port}/") });
    let once: fn() -> _ = || Ok(AnswerScope::Once);

    // 1. Session without Ask before changes: switching off questions skips
    //    folder and site read prompts.
    let without_ask = PermissionChoice {
        preset: PermissionPreset::Workspace,
        ask_before_changes: false,
    };
    let Some(skipped) = turn_with(without_ask, Some(once), None, |config| {
        config.dangerously_skip_permissions = true;
    })
    .await
    else {
        server.abort();
        return;
    };
    let allowed_file = skipped.own.join("allowed.txt");
    let outside_file = skipped.notes.join("outside.txt");
    std::fs::write(&allowed_file, "inside").unwrap();
    std::fs::write(&outside_file, "outside").unwrap();

    let read_allowed = skipped
        .call("file_read", json!({ "path": allowed_file }))
        .await
        .unwrap();
    assert!(
        read_allowed.to_string().contains("inside"),
        "{read_allowed}"
    );
    let read_outside = skipped
        .call("file_read", json!({ "path": outside_file }))
        .await
        .unwrap();
    assert!(
        read_outside.to_string().contains("outside"),
        "{read_outside}"
    );
    let read_site = skipped.call("url_fetch", fetch.clone()).await.unwrap();
    assert!(read_site.to_string().contains("local read"), "{read_site}");
    assert_eq!(
        skipped
            .ctx
            .person
            .as_ref()
            .unwrap()
            .asked
            .lock()
            .unwrap()
            .len(),
        0,
        "without Ask before changes, switching off questions skips folder and site read prompts"
    );
    skipped.end().await;

    // 2. Session with Ask before changes: already-allowed reads still run
    //    unasked, while otherwise required folder and site read prompts are
    //    not skipped.
    let with_ask = PermissionChoice {
        preset: PermissionPreset::Workspace,
        ask_before_changes: true,
    };
    let asking = turn_with(with_ask, Some(once), None, |config| {
        config.dangerously_skip_permissions = true;
    })
    .await
    .unwrap();
    let allowed_file = asking.own.join("allowed.txt");
    let outside_file = asking.notes.join("outside.txt");
    std::fs::write(&allowed_file, "inside").unwrap();
    std::fs::write(&outside_file, "outside").unwrap();

    let read_allowed = asking
        .call("file_read", json!({ "path": allowed_file }))
        .await
        .unwrap();
    assert!(
        read_allowed.to_string().contains("inside"),
        "{read_allowed}"
    );
    assert_eq!(
        asking
            .ctx
            .person
            .as_ref()
            .unwrap()
            .asked
            .lock()
            .unwrap()
            .len(),
        0,
        "an already-allowed read does not ask"
    );

    let read_outside = asking
        .call("file_read", json!({ "path": outside_file }))
        .await
        .unwrap();
    assert!(
        read_outside.to_string().contains("outside"),
        "{read_outside}"
    );
    assert_eq!(
        asking
            .ctx
            .person
            .as_ref()
            .unwrap()
            .asked
            .lock()
            .unwrap()
            .len(),
        1,
        "an outside folder read still asks when Ask before changes is on"
    );

    let read_site = asking.call("url_fetch", fetch.clone()).await.unwrap();
    assert!(read_site.to_string().contains("local read"), "{read_site}");
    assert_eq!(
        asking
            .ctx
            .person
            .as_ref()
            .unwrap()
            .asked
            .lock()
            .unwrap()
            .len(),
        2,
        "an outside site read still asks when Ask before changes is on"
    );
    asking.end().await;

    server.abort();
}
