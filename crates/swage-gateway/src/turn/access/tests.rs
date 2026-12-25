//! A folder outside the conversation's own, from its name beside a shell
//! command to the file the command writes there, and the refusals. Each
//! command runs under the mounts of the turn's own policy.

use std::sync::Arc;

use serde_json::json;
use swage_protocol::client::permission::PermissionPreset;
use swage_storage::store::{SessionStore, TopicStore};
use swage_tool::context::MockToolContext;
use swage_tool::dispatch::ToolDispatcher;
use swage_tool::question::AskQuestion;

use super::*;
use crate::test_support::{MockProvider, sandboxed_turn_config};
use crate::tool::shell::{ShellEnvironment, ShellTool};
use crate::turn::{GatewayDispatcherRequest, SandboxGuard, build_gateway_dispatcher};

/// A person who gives every question the same answer, or nobody.
struct Person {
    answer: fn() -> Result<AnswerScope, QuestionError>,
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl AskQuestion for Person {
    async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
        self.asked.lock().unwrap().push(question.prompt);
        (self.answer)()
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
    dispatcher: ToolDispatcher,
    ctx: CallContext,
    own: PathBuf,
    notes: PathBuf,
    turn_id: Uuid,
    reach: Option<Arc<dyn crate::turn::GrantedReach>>,
    guard: Option<SandboxGuard>,
    _directories: [tempfile::TempDir; 2],
}

/// `None` where this machine cannot run a sandbox at all.
async fn turn(
    preset: PermissionPreset,
    answer: Option<fn() -> Result<AnswerScope, QuestionError>>,
) -> Option<Turn> {
    if let Err(problem) = swage_sandbox::probe_host() {
        eprintln!("not run: this machine has no sandbox: {problem}");
        return None;
    }
    // Beside the test's own binary, so that no policy opens it as the
    // person's temporary directory or a shared cache.
    let beside = std::env::current_exe().unwrap();
    let directories = [
        tempfile::tempdir().unwrap(),
        tempfile::tempdir_in(beside.parent().unwrap()).unwrap(),
    ];
    let data_root = directories[0].path().join("swage-home");
    let own = directories[0].path().join("own");
    std::fs::create_dir(&data_root).unwrap();
    std::fs::create_dir(&own).unwrap();
    let notes = directories[1].path().canonicalize().unwrap();

    let mut config = sandboxed_turn_config();
    config.permission_preset = preset;
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let shell = ShellTool::new(&config.runtime.tools, ShellEnvironment::Constructed);
    let mut state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(Vec::new())),
        config.clone(),
        ToolDispatcher::allow_all([Arc::new(shell) as Arc<dyn Tool>]),
        None,
        data_root,
    )
    .with_test_sandbox();
    state.serve_on_port(4180);
    let agent_config = AgentConfig::new("gateway").with_tool_root(
        &own,
        vec![own.clone()],
        ToolRootSource::ManagedScratch,
    );
    let turn_id = Uuid::new_v4();
    let build = build_gateway_dispatcher(
        &state,
        GatewayDispatcherRequest {
            admission: None,
            tool_surface: None,
            browser: None,
            config: &config,
            agent_config: &agent_config,
            session_metadata: None,
            topic_id: Some(topic.id),
            active_workspace_attachment_id: None,
            ws_tx: tokio::sync::mpsc::unbounded_channel().0,
            session_id: Some(session.id),
            turn_id: Some(turn_id),
            call_hook: None,
            conversation_position: None,
        },
    )
    .await
    .unwrap();
    let mut base = MockToolContext::new("gateway", session.id.to_string());
    base.working_directory = own.clone();
    base.allowed_paths = vec![own.clone()];
    base.turn_id = Some(turn_id);
    Some(Turn {
        state,
        dispatcher: build.dispatcher,
        ctx: CallContext {
            base,
            person: answer.map(|answer| {
                Arc::new(Person {
                    answer,
                    asked: Mutex::default(),
                })
            }),
        },
        own,
        notes,
        turn_id,
        reach: build.reach,
        guard: build.sandbox_guard,
        _directories: directories,
    })
}

impl Turn {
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
        serde_json::from_str::<Value>(&text).unwrap()[REFUSED].take()
    }

    /// What the record says was decided, in order.
    async fn decided(&self) -> Vec<Value> {
        let events = self.state.storage.list_audit_events().await.unwrap();
        events
            .into_iter()
            .filter(|event| event.event_kind == "resource_decided")
            .map(|event| {
                assert_eq!(event.entity_id, self.turn_id.to_string());
                event.metadata
            })
            .collect()
    }

    async fn end(self) {
        self.guard.unwrap().shutdown().await.unwrap();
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
    assert!(turn.decided().await.is_empty(), "nothing was decided");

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
    assert_eq!(decided.len(), 1, "{decided:?}");
    assert_eq!(decided[0]["resource"], json!(name));
    assert_eq!(decided[0]["decision"], "taken");
    assert_eq!(decided[0]["call_id"], "call-1");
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
    assert_eq!(person.asked.lock().unwrap().len(), 1);
    let decided = allowed.decided().await;
    assert_eq!(decided.len(), 1, "{decided:?}");
    assert_eq!(decided[0]["decision"], "allowed");
    assert_eq!(decided[0]["scope"], "once");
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
    assert_eq!(alone.decided().await[0]["decision"], "refused");
    alone.end().await;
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
    for (handed_on, writes) in [(None, true), (Some(RunAccess::default()), false)] {
        let mut config = sandboxed_turn_config();
        config.permission_preset = PermissionPreset::Unrestricted;
        let access = TurnAccess {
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
        };
        let folder = access.folders().await.active_workspace.unwrap();
        assert_eq!((folder.can_read, folder.can_write), (true, writes));
        let standing = access
            .now()
            .await
            .standing(&turn.notes_name().parse().unwrap());
        assert_eq!(standing == Standing::Has, writes, "{standing:?}");
    }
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
        let Some(turn) = turn(preset, None).await else {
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
