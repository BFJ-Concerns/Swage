//! What an agent can find with a shell, and what one that may only look can
//! and cannot do with its own, in turns of a live gateway.

#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::sync::Arc;

use serde_json::{Value, json};
use swage_config::ResolvedConfig;
use swage_core::{CompletionRequest, StreamChunk};
use swage_gateway::tool::shell::ShellEnvironment;
use swage_gateway::{server::build_router, state::AppState};
use swage_storage::SqliteStorage;
use swage_storage::store::{SessionStore, TopicStore, WorkspaceAttachmentStore};

use crate::support::{
    CapturingProvider, LiveTestGateway, ProcessEnvGuard, journey, live_http_json, text_round,
};

/// A folder an agent works in, and what lies outside it.
struct Files {
    root: tempfile::TempDir,
}

impl Files {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir(root.path().join("elsewhere")).unwrap();
        std::fs::write(
            project.join("src/one.rs"),
            "fn first_error() {}\nfn fine() {}\n",
        )
        .unwrap();
        std::fs::write(project.join("src/two.txt"), "fn second_error() {}\n").unwrap();
        std::fs::write(root.path().join("elsewhere/notes.txt"), "kept elsewhere\n").unwrap();
        Self { root }
    }

    fn project(&self) -> std::path::PathBuf {
        self.root.path().join("project").canonicalize().unwrap()
    }

    fn elsewhere(&self) -> std::path::PathBuf {
        self.root.path().join("elsewhere").canonicalize().unwrap()
    }
}

/// An agent allowed the tools `allow` names and denied those `deny` does.
fn granted(allow: &[&str], deny: &[&str]) -> ResolvedConfig {
    let mut config = ResolvedConfig::default();
    let rules = &mut config.runtime.tools.permissions;
    rules.allow = allow.iter().map(|&name| name.to_owned()).collect();
    rules.deny = deny.iter().map(|&name| name.to_owned()).collect();
    config
}

/// Run one turn in `folder` that makes `calls` one after the other, and give
/// every request the model was sent.
async fn turn(
    config: ResolvedConfig,
    folder: &Path,
    calls: &[(&str, Value)],
) -> Vec<CompletionRequest> {
    let mut env = ProcessEnvGuard::new();
    env.set_var("SWAGE_SANDBOX_AGENT_BINARY", env!("CARGO_BIN_EXE_swage"));
    let mut rounds: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| {
            vec![
                StreamChunk::ToolUse {
                    call_id: format!("call-{index}"),
                    name: (*name).to_owned(),
                    arguments: arguments.clone(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]
        })
        .collect();
    rounds.push(text_round("Done."));
    let (provider, requests) = CapturingProvider::new("looks", rounds);
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let tools = swage_gateway::startup::workspace_tools(&config, ShellEnvironment::Constructed);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(tools),
        None,
    );
    let gateway = LiveTestGateway::start(build_router(state), tempfile::tempdir().unwrap()).await;
    let (_, conversation) = live_http_json(
        gateway.address,
        reqwest::Method::POST,
        "/api/conversations",
        None,
    )
    .await;
    let conversation = conversation["id"].as_str().unwrap();
    let session_id = conversation.parse().unwrap();
    let session = storage.get_session(session_id).await.unwrap().unwrap();
    let workspace = storage
        .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
            topic_id: session.topic_id,
            label: "Project".into(),
            path: folder.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    storage
        .set_session_active_workspace(session_id, Some(workspace.id))
        .await
        .unwrap();
    live_http_json(
        gateway.address,
        reqwest::Method::POST,
        "/api/turns",
        Some(json!({ "conversation_id": conversation, "message": "Look through the project." })),
    )
    .await;
    while requests.lock().unwrap().len() <= calls.len() {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    requests.lock().unwrap().clone()
}

/// What the model was told its call number `index` gave.
fn answer(requests: &[CompletionRequest], index: usize) -> String {
    let call = format!("call-{index}");
    requests
        .last()
        .unwrap()
        .messages
        .iter()
        .find(|message| message.answered_call_ids().any(|id| id == call))
        .map(|message| format!("{message:?}"))
        .unwrap()
}

fn told_of(request: &CompletionRequest) -> Vec<&str> {
    request
        .tool_definitions
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

/// Whichever shell an agent has, it finds text inside files by a pattern and
/// files by name, whether or not the machine has a program for it.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_searches_inside_files_from_either_shell() {
    journey(async {
        let files = Files::new();
        for (allow, shell) in [("shell", "shell"), ("file_read", "shell_read_only")] {
            let requests = turn(
                granted(&[allow], &[]),
                &files.project(),
                &[
                    (shell, json!({ "command": "rg 'fn \\w+_error'" })),
                    (shell, json!({ "command": "rg --files -g '*.rs'" })),
                ],
            )
            .await;
            let found = answer(&requests, 0);
            assert!(
                found.contains("first_error") && found.contains("second_error"),
                "{shell}: {found}"
            );
            assert!(!found.contains("fn fine"), "{shell}: {found}");
            let named = answer(&requests, 1);
            assert!(
                named.contains("one.rs") && !named.contains("two.txt"),
                "{shell}: {named}"
            );
        }
    })
    .await;
}

/// The shell of an agent that may only look reads its folder and nothing
/// else of the person's, and leaves everything as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_shell_that_only_looks_changes_nothing_and_stays_in_its_folders() {
    journey(async {
        let files = Files::new();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let outside = files.elsewhere().join("notes.txt");
        let shared = format!("/tmp/{}", uuid::Uuid::new_v4());
        let commands = [
            "cat src/one.rs | head -1".to_owned(),
            "echo changed > src/one.rs".to_owned(),
            "echo new > src/new.rs".to_owned(),
            "rm src/one.rs".to_owned(),
            "chmod 777 src/one.rs".to_owned(),
            format!("echo new > {shared}"),
            format!("cat '{}'", outside.display()),
            format!("bash -c 'echo hello > /dev/tcp/127.0.0.1/{port}'"),
        ];
        let calls: Vec<_> = commands
            .iter()
            .map(|command| ("shell_read_only", json!({ "command": command })))
            .collect();
        let mode = |path: &Path| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).unwrap().permissions().mode()
        };
        let source = files.project().join("src/one.rs");
        let (before, mode_before) = (std::fs::read(&source).unwrap(), mode(&source));

        let requests = turn(granted(&["file_read"], &[]), &files.project(), &calls).await;

        assert!(answer(&requests, 0).contains("first_error"));
        assert_eq!(std::fs::read(&source).unwrap(), before);
        assert_eq!(mode(&source), mode_before);
        assert!(!files.project().join("src/new.rs").exists());
        assert!(!Path::new(&shared).exists());
        assert!(!answer(&requests, 6).contains("kept elsewhere"));
        assert!(listener.accept().is_err(), "the command reached a listener");
        for (index, command) in commands.iter().enumerate().skip(1) {
            let told = answer(&requests, index);
            assert!(
                told.contains("is_error: true"),
                "the agent is told that {command} failed: {told}"
            );
        }
    })
    .await;
}

/// An agent is told of the shell it is to use: its ordinary one, or the one
/// that only looks where it has no other or the other waits for a yes.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_is_told_of_the_shell_that_serves_it() {
    journey(async {
        let files = Files::new();
        let looks = "shell_read_only";
        let asks = || {
            let mut config = granted(&["*"], &[]);
            config.runtime.tools.permissions.require_approval =
                vec![swage_config::model::RequireApprovalEntry::Simple(
                    "shell".into(),
                )];
            config
        };
        for (what, config, shells) in [
            ("reads files", granted(&["file_read"], &[]), vec![looks]),
            ("set up before", granted(&["file_list"], &[]), vec![looks]),
            ("set up before", granted(&["file_search"], &[]), vec![looks]),
            ("everything", granted(&["*"], &[]), vec!["shell"]),
            ("shell waits for a yes", asks(), vec!["shell", looks]),
            ("shell denied", granted(&["*"], &["shell"]), vec![looks]),
            ("no shell", granted(&["*"], &["shell", looks]), vec![]),
            (
                "searching denied before",
                granted(&["file_read"], &["file_search"]),
                vec![],
            ),
        ] {
            let requests = turn(config, &files.project(), &[]).await;
            let mut told: Vec<_> = told_of(&requests[0])
                .into_iter()
                .filter(|name| name.starts_with("shell"))
                .collect();
            told.sort_unstable();
            assert_eq!(told, shells, "{what}");
        }
    })
    .await;
}

/// A tool an agent has and was not told of is told to it once a call names it.
#[tokio::test(flavor = "multi_thread")]
async fn naming_a_tool_the_agent_was_not_told_of_has_it_told() {
    journey(async {
        let files = Files::new();
        let requests = turn(
            granted(&["*"], &[]),
            &files.project(),
            &[(
                "shell",
                json!({ "command": "true", "needs": ["tool:shell_read_only"] }),
            )],
        )
        .await;
        assert!(!told_of(&requests[0]).contains(&"shell_read_only"));
        assert!(told_of(&requests[1]).contains(&"shell_read_only"));
    })
    .await;
}
