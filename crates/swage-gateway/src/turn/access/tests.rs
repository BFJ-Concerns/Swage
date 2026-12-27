//! A folder outside the conversation's own, from its name beside a shell
//! command to the file the command writes there, and the refusals. Each
//! command runs under the mounts of the turn's own policy.

use std::sync::Arc;

use serde_json::json;
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::question::{RememberedAnswer, RememberedFor};
use swage_protocol::hosting::LoginDetails;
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
    state: AppState,
    session_id: Uuid,
}

#[async_trait::async_trait]
impl AskQuestion for Person {
    async fn ask(&self, question: ToolQuestion) -> Result<AnswerScope, QuestionError> {
        self.asked.lock().unwrap().push(question.prompt);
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
    dispatcher: ToolDispatcher,
    ctx: CallContext,
    own: PathBuf,
    notes: PathBuf,
    turn_id: Uuid,
    guard: Option<SandboxGuard>,
    _directories: [tempfile::TempDir; 2],
}

/// `None` where this machine cannot run a sandbox at all.
async fn turn(
    preset: PermissionPreset,
    answer: Option<fn() -> Result<AnswerScope, QuestionError>>,
) -> Option<Turn> {
    turn_for(preset, answer, false).await
}

/// As [`turn`]. A turn delegated to a helper is built before it is told which
/// conversation it is in, which its first call says.
async fn turn_for(
    preset: PermissionPreset,
    answer: Option<fn() -> Result<AnswerScope, QuestionError>>,
    delegated: bool,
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
    let storage = Arc::new(
        swage_storage::SqliteStorage::open(&data_root.join(crate::startup::STORE_FILE)).unwrap(),
    );
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let shell = ShellTool::new(&config.runtime.tools, ShellEnvironment::Constructed);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        storage as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(Vec::new())),
        config.clone(),
        ToolDispatcher::allow_all([
            Arc::new(shell) as Arc<dyn Tool>,
            Arc::new(crate::turn::test_support::SecretEchoTool),
        ]),
        None,
        data_root,
    )
    .with_test_sandbox();
    let agent_config = AgentConfig::new("gateway").with_tool_root(
        &own,
        vec![own.clone()],
        ToolRootSource::ManagedScratch,
    );
    let turn_id = Uuid::new_v4();
    let build = build_gateway_dispatcher(
        &state,
        GatewayDispatcherRequest {
            place: None,
            admission: None,
            tool_surface: None,
            browser: None,
            config: &config,
            agent_config: &agent_config,
            session_metadata: None,
            topic_id: Some(topic.id),
            active_workspace_attachment_id: None,
            ws_tx: tokio::sync::mpsc::unbounded_channel().0,
            session_id: (!delegated).then_some(session.id),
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
        state: state.clone(),
        dispatcher: build.dispatcher,
        ctx: CallContext {
            base,
            person: answer.map(|answer| {
                Arc::new(Person {
                    answer,
                    asked: Mutex::default(),
                    state: state.clone(),
                    session_id: session.id,
                })
            }),
        },
        own,
        notes,
        turn_id,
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
        if let Some(guard) = self.guard {
            guard.shutdown().await.unwrap();
        }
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
    for (handed_on, writes) in [(None, true), (Some(RunAccess::default()), false)] {
        let mut config = sandboxed_turn_config();
        config.permission_preset = PermissionPreset::Unrestricted;
        let access = TurnAccess {
            place: None,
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
        let folder = access.folders().await.active_workspace.unwrap();
        assert_eq!((folder.can_read, folder.can_write), (true, writes));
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
        handed_on: Some(RunAccess::default().hand_on()),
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
    for (preset, taken) in [
        (PermissionPreset::TakesWhatItNeeds, true),
        (PermissionPreset::Unrestricted, false),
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
        assert_eq!(decided.len(), usize::from(taken), "{decided:?}");
        if taken {
            assert_eq!(decided[0]["resource"], "login:Mail");
            assert_eq!(decided[0]["tool"], "swage-login");
        }

        let socket = output
            .lines()
            .find_map(|line| line.strip_prefix("at "))
            .map(PathBuf::from)
            .unwrap();
        assert!(socket.exists());
        let Turn {
            dispatcher, guard, ..
        } = turn;
        if let Some(guard) = guard {
            guard.shutdown().await.unwrap();
        }
        drop(dispatcher);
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
        check_entry_after_unlock(change).await;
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
    let Some(turn) = turn_for(
        PermissionPreset::Workspace,
        Some(|| Ok(AnswerScope::Once)),
        true,
    )
    .await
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
             BEGIN
                 UPDATE secrets SET waits_for_yes = 1, times_marked = times_marked + 1
                 WHERE name = 'mail';
             END;",
        )
        .unwrap();
    let command = format!("{ASK_FOR_LOGIN} mail value");
    let refusal = Turn::refusal(turn.shell(&command, &["login:mail"]).await.unwrap_err());
    assert_eq!(refusal["lacks"][0]["standing"], "must_ask", "{refusal}");
    assert_eq!(turn.decided().await[0]["decision"], "allowed");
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
    assert_eq!(person.asked.lock().unwrap().len(), 1);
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
        dispatcher, guard, ..
    } = turn;
    if let Some(guard) = guard {
        guard.shutdown().await.unwrap();
    }
    drop(dispatcher);
    assert!(!socket.exists(), "nothing is given once the run has ended");
}
