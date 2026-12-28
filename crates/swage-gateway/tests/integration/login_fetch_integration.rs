//! A program an agent runs fetching a stored login with `swage-login`, the
//! shipped binary under that name, from a turn of a live gateway.

#![allow(clippy::unwrap_used)]

use std::sync::Arc;

use futures::SinkExt;
use serde_json::{Value, json};
use swage_core::StreamChunk;
use swage_gateway::secret::CreateSecretRequest;
use swage_gateway::tool::shell::{ShellEnvironment, ShellTool};
use swage_gateway::{server::build_router, state::AppState};
use swage_protocol::client::permission::PermissionPreset;
use swage_storage::SqliteStorage;
use swage_storage::store::{AuditStore, SecretStore};

use crate::support::{
    CapturingProvider, LiveTestGateway, ProcessEnvGuard, journey, live_http_json, text_round,
};

const VALUE: &str = "a-stored-password-9fd1";

/// The command and a Python program each fetch the login and use it, in a
/// turn with no sandbox; the value reaches neither the model nor a record.
#[tokio::test(flavor = "multi_thread")]
async fn a_command_and_a_python_program_fetch_a_login_by_name() {
    journey(async {
        let mut env = ProcessEnvGuard::new();
        env.set_managed_secret_key(11);
        env.set_var("SWAGE_SANDBOX_AGENT_BINARY", env!("CARGO_BIN_EXE_swage"));
        let root = tempfile::tempdir().unwrap();
        let used = root.path().join("used");
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let config = swage_config::ResolvedConfig {
            permission_preset: PermissionPreset::Unrestricted,
            ..Default::default()
        };
        let call = |id: &str, name: &str, arguments: Value| {
            vec![
                StreamChunk::ToolUse {
                    call_id: id.into(),
                    name: name.into(),
                    arguments,
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]
        };
        let (provider, requests) = CapturingProvider::new(
            "logins",
            vec![
                call(
                    "in-a-command",
                    "shell",
                    json!({
                        "needs": ["login:Mail", "login:login:mail", "login::mail"],
                        "command": format!(
                            "swage-login --username login:Mail && swage-login mail | tee '{}'; \
                             swage-login --username login:login:mail; \
                             swage-login --username login::mail; \
                             swage-login login:post",
                            used.display()
                        )
                    }),
                ),
                call(
                    "in-python",
                    "python_execute",
                    json!({ "code": format!(
                        "import subprocess, sys\n\
                         value = subprocess.run(['swage-login', 'mail'], capture_output=True, \
                         text=True, check=True).stdout\n\
                         print('same' if value == open('{}').read() else 'different')\n\
                         print('diagnostic-' + value, file=sys.stderr)\n\
                         subprocess.run(['swage-login', 'missing'])",
                        used.display()
                    ) }),
                ),
                text_round("Fetched."),
            ],
        );
        let runtime = Arc::new(
            swage_python::PythonWorkerRuntime::new(
                swage_config::model::PythonExecuteToolConfig::default(),
            )
            .unwrap(),
        );
        let pool = swage_python::WorkerPool::new(runtime, true).unwrap();
        let python = swage_gateway::tool::python_execute::PythonExecuteTool::new(
            Arc::clone(pool.runtime()),
            Arc::clone(&pool),
            Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
        );
        let shell = ShellTool::new(&config.runtime.tools, ShellEnvironment::Constructed);
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
            Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
            Arc::new(provider),
            config,
            swage_gateway::tool::ToolDispatcher::allow_all(vec![
                Arc::new(shell) as Arc<dyn swage_gateway::tool::Tool>,
                Arc::new(python),
            ]),
            None,
        );
        let mail = |name: &str, username: &str| CreateSecretRequest {
            name: name.into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some(VALUE.into()),
            external_reference: None,
            details: swage_protocol::hosting::LoginDetails {
                username: Some(username.into()),
                ..Default::default()
            },
        };
        let login = state
            .secret_manager
            .create_secret(mail("Mail", "ada@example.org"))
            .await
            .unwrap();
        for (name, username) in [
            ("login:mail", "prefix@example.org"),
            (":mail", "colon@example.org"),
            ("login:post", "other@example.org"),
        ] {
            state
                .secret_manager
                .create_secret(mail(name, username))
                .await
                .unwrap();
        }
        let gateway = LiveTestGateway::start(build_router(state), root).await;
        let (_, conversation) = live_http_json(
            gateway.address,
            reqwest::Method::POST,
            "/api/conversations",
            None,
        )
        .await;
        let conversation_id = conversation["id"].as_str().unwrap();
        let (mut socket, _) = tokio_tungstenite::connect_async(format!(
            "ws://{}/api/conversations/{conversation_id}/ws",
            gateway.address
        ))
        .await
        .unwrap();
        socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                json!({ "type": "send_message", "content": "Fetch my mail" })
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        while requests.lock().unwrap().len() < 3 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        let seen = requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| format!("{:?}", request.messages))
            .collect::<String>();
        assert!(seen.contains("ada@example.org"), "{seen}");
        assert!(seen.contains("prefix@example.org"), "{seen}");
        assert!(seen.contains("colon@example.org"), "{seen}");
        assert!(seen.contains("no login called"), "{seen}");
        let answer = |id: &str| {
            requests
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .messages
                .iter()
                .find(|message| message.answered_call_ids().any(|call| call == id))
                .map(|message| format!("{message:?}"))
                .unwrap()
        };
        let shell = answer("in-a-command");
        assert!(
            shell.contains("login:post") && shell.contains("not_found"),
            "{shell}"
        );
        let python = answer("in-python");
        assert!(python.contains("same"), "{python}");
        assert!(python.contains("diagnostic-[REDACTED_SECRET]"), "{python}");
        assert!(python.contains("swage-login: no login called"), "{python}");
        assert!(
            python.contains("login:missing") && python.contains("not_found"),
            "{python}"
        );
        assert!(!seen.contains(VALUE), "a printed login is blanked");
        assert_eq!(
            std::fs::read_to_string(&used).unwrap(),
            format!("{VALUE}\n"),
            "the program had the login itself"
        );

        let events = storage.list_audit_events().await.unwrap();
        let fetches = events
            .iter()
            .filter(|event| {
                event.entity_id == login.id.to_string()
                    && event.event_kind == "accessed"
                    && event.metadata["detail"]["by"] == "swage-login"
            })
            .count();
        assert_eq!(fetches, 3, "each fetch is on the record");
        assert!(!serde_json::to_string(&events).unwrap().contains(VALUE));
        let kept = storage.get_secret(login.id).await.unwrap().unwrap();
        assert!(kept.last_used_at.is_some());
    })
    .await;
}

/// Outside a run there is no socket to ask over, and the command says so.
#[tokio::test]
async fn the_command_says_that_only_a_run_can_fetch_a_login() {
    let root = tempfile::tempdir().unwrap();
    let command = root.path().join("swage-login");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_swage"), &command).unwrap();
    let output = tokio::process::Command::new(&command)
        .arg("mail")
        .env_remove("SWAGE_LOGIN_SOCKET")
        .output()
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let said = String::from_utf8(output.stderr).unwrap();
    assert!(said.contains("only a program that an agent runs"), "{said}");
}

/// A login allowed to one command is asked for as that command's, which is
/// how the run tells its programs from another command's.
#[tokio::test]
async fn the_command_says_which_call_it_belongs_to() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let root = tempfile::tempdir().unwrap();
    let command = root.path().join("swage-login");
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_swage"), &command).unwrap();
    let socket = root.path().join("run.sock");
    let run = tokio::net::UnixListener::bind(&socket).unwrap();
    let call = uuid::Uuid::new_v4().to_string();
    for call in [Some(call), None] {
        let mut program = tokio::process::Command::new(&command);
        program
            .arg("mail")
            .env("SWAGE_LOGIN_SOCKET", &socket)
            .env_remove("SWAGE_LOGIN_CALL")
            .envs(call.iter().map(|call| ("SWAGE_LOGIN_CALL", call)));
        let answered = async {
            let mut stream = BufReader::new(run.accept().await.unwrap().0);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let answer = b"{\"given\":\"a-stored-password\"}\n";
            stream.get_mut().write_all(answer).await.unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        let (output, asked) = tokio::join!(program.output(), answered);
        assert_eq!(output.unwrap().stdout, b"a-stored-password\n");
        assert_eq!(asked["name"], "mail");
        assert_eq!(asked["call"].as_str(), call.as_deref());
    }
}
