//! What an agent can find with a shell, and what one that may only look can
//! and cannot do with its own, in turns of a live gateway.

#![allow(clippy::unwrap_used)]

use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use swage_config::ResolvedConfig;
use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse, ToolReplayPart,
};
use swage_gateway::tool::Tool;
use swage_gateway::tool::looking_shell::{LookingShellTool, Sees};
use swage_gateway::tool::shell::ShellEnvironment;
use swage_gateway::{server::build_router, state::AppState};
use swage_provider::LlmProvider;
use swage_storage::SqliteStorage;
use swage_storage::store::{SessionStore, TopicStore, WorkspaceAttachmentStore};

use crate::device_integration::{create_secret_ref, dial_device, wait_for_device_state};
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
    turn_with(tools_of(&config, true), config, folder, calls).await
}

/// The tools of a system whose kernel can hold no command to looking.
fn on_a_system_that_holds_no_command(config: &ResolvedConfig) -> Vec<Arc<dyn Tool>> {
    let looking = [Sees::Contents, Sees::Names].map(|sees| {
        Arc::new(LookingShellTool {
            held_by_kernel: false,
            ..LookingShellTool::new(sees, &config.runtime.tools)
        }) as Arc<dyn Tool>
    });
    swage_gateway::startup::workspace_tools(config, ShellEnvironment::Constructed)
        .into_iter()
        .filter(|tool| looking.iter().all(|other| other.name() != tool.name()))
        .chain(looking.iter().cloned())
        .collect()
}

/// The tools of a system that can hold any command to looking, or none.
fn tools_of(config: &ResolvedConfig, holds_commands: bool) -> Vec<Arc<dyn Tool>> {
    if holds_commands {
        swage_gateway::startup::workspace_tools(config, ShellEnvironment::Constructed)
    } else {
        on_a_system_that_holds_no_command(config)
    }
}

async fn turn_with(
    tools: Vec<Arc<dyn Tool>>,
    config: ResolvedConfig,
    folder: &Path,
    calls: &[(&str, Value)],
) -> Vec<CompletionRequest> {
    let mut rounds: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| call(index, name, arguments.clone()))
        .collect();
    rounds.push(text_round("Done."));
    let (provider, requests) = CapturingProvider::new("looks", rounds);
    turn_of(
        provider,
        &requests,
        calls.len(),
        tools,
        None,
        config,
        folder,
    )
    .await
}

/// The round in which a model makes its call number `index`.
fn call(index: usize, name: &str, arguments: Value) -> Vec<StreamChunk> {
    vec![
        StreamChunk::ToolUse {
            call_id: format!("call-{index}"),
            name: name.to_owned(),
            arguments,
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

/// Run one turn of the model behind `provider`, which makes `calls` calls,
/// and give the requests it was sent. Its tools are the gateway's `tools`, run
/// there, or on a paired machine where that has `paired`.
async fn turn_of(
    provider: impl LlmProvider + 'static,
    requests: &Mutex<Vec<CompletionRequest>>,
    calls: usize,
    tools: Vec<Arc<dyn Tool>>,
    paired: Option<Vec<Arc<dyn Tool>>>,
    config: ResolvedConfig,
    folder: &Path,
) -> Vec<CompletionRequest> {
    let mut env = ProcessEnvGuard::new();
    env.set_managed_secret_key(15);
    env.set_var("SWAGE_SANDBOX_AGENT_BINARY", env!("CARGO_BIN_EXE_swage"));
    let storage = Arc::new(SqliteStorage::in_memory().unwrap());
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(provider),
        config,
        swage_gateway::tool::ToolDispatcher::allow_all(tools),
        None,
    );
    let router = build_router(state.clone());
    let gateway = LiveTestGateway::start(router, tempfile::tempdir().unwrap()).await;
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
    let device = match paired {
        Some(tools) => {
            storage
                .set_session_metadata(session_id, Some(json!({ "device_id": "paired" })))
                .await
                .unwrap();
            Some(pair(&state, gateway.address, tools, folder).await)
        }
        None => None,
    };
    live_http_json(
        gateway.address,
        reqwest::Method::POST,
        "/api/turns",
        Some(json!({ "conversation_id": conversation, "message": "Look through the project." })),
    )
    .await;
    while requests.lock().unwrap().len() <= calls {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    if let Some((shutdown, task)) = device {
        shutdown.cancel();
        task.await.unwrap().unwrap();
    }
    requests.lock().unwrap().clone()
}

/// Connect the machine "paired", which runs `tools` in `folder`.
async fn pair(
    state: &AppState,
    gateway: std::net::SocketAddr,
    tools: Vec<Arc<dyn Tool>>,
    folder: &Path,
) -> (
    tokio_util::sync::CancellationToken,
    tokio::task::JoinHandle<Result<(), swage_device::DeviceError>>,
) {
    let token = "token-of-the-machine";
    let shared_token_secret_ref = create_secret_ref(state, "paired", token).await;
    swage_device::DeviceConnection::register(
        &format!("http://{gateway}"),
        &swage_device::RegisterDeviceRequest {
            device_id: "paired".into(),
            label: None,
            kind: "attached_device".into(),
            shared_token_secret_ref,
            workspace_root: folder.to_string_lossy().into_owned(),
            workspace_roots: vec![],
        },
    )
    .await
    .unwrap();
    let running = dial_device(gateway, "paired", token, tools, folder);
    wait_for_device_state(gateway, "paired", "connected").await;
    running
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

/// What call number `index` returned, as the tool gave it.
fn returned(requests: &[CompletionRequest], index: usize) -> Value {
    let call = format!("call-{index}");
    let content = (requests.last().unwrap().messages.iter())
        .flat_map(|message| message.tool_replay().unwrap_or_default())
        .find_map(|part| match part {
            ToolReplayPart::ToolResult {
                call_id, content, ..
            } if *call_id == call => Some(content.clone()),
            _ => None,
        })
        .unwrap();
    serde_json::from_str(&content).unwrap_or(Value::String(content))
}

fn told_of(request: &CompletionRequest) -> Vec<&str> {
    request
        .tool_definitions
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect()
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_uses_the_exact_name_from_a_listing() {
    journey(async {
        let files = Files::new();
        let project = files.project();
        for name in [" note ", "note"] {
            std::fs::write(project.join(name), "same passage").unwrap();
        }
        let listing = turn(
            granted(&["file_list"], &[]),
            &project,
            &[("shell_list_only", json!({"command": "ls"}))],
        )
        .await;
        let result = returned(&listing, 0);
        let name = result["output"]
            .as_str()
            .unwrap()
            .lines()
            .find(|line| *line == " note ")
            .expect("listing preserves both spaces");
        let edits = json!({"changes": [{"path": name, "edits": [
            {"type": "replace", "old_text": "same passage", "new_text": "changed"}
        ]}]});
        let edited = turn(
            granted(&["file_edit"], &[]),
            &project,
            &[("file_edit", edits)],
        )
        .await;
        assert_eq!(
            std::fs::read_to_string(project.join("note")).unwrap(),
            "same passage"
        );
        assert_eq!(
            std::fs::read_to_string(project.join(name)).unwrap(),
            "changed"
        );
        assert_eq!(returned(&edited, 0)["files"][0]["path"], name);
    })
    .await;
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

/// A file called `rg` that may not be run does not take the place of Swage's
/// own.
#[tokio::test(flavor = "multi_thread")]
async fn a_search_program_that_cannot_run_is_passed_over() {
    let files = Files::new();
    let programs = files.root.path().join("programs");
    std::fs::create_dir(&programs).unwrap();
    std::os::unix::fs::symlink("/bin/sh", programs.join("sh")).unwrap();
    std::fs::write(programs.join("rg"), "not a program").unwrap();
    let mut env = ProcessEnvGuard::new();
    env.set_var("SWAGE_SANDBOX_AGENT_BINARY", env!("CARGO_BIN_EXE_swage"));
    env.set_var("PATH", programs.to_str().unwrap());
    let mut context = swage_tool::context::MockToolContext::new("agent", "session");
    context.working_directory = files.project();
    for environment in [ShellEnvironment::Inherited, ShellEnvironment::Constructed] {
        let shell = swage_gateway::tool::shell::ShellTool::new(
            &ResolvedConfig::default().runtime.tools,
            environment,
        );
        let result = shell
            .execute(json!({ "command": "rg --files -g '*.rs'" }), &context)
            .await
            .unwrap();
        assert_eq!(result["output"], "src/one.rs\n", "{result}");
    }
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
        let (looks, lists) = ("shell_read_only", "shell_list_only");
        let asks = || {
            let mut config = granted(&["*"], &[]);
            config.runtime.tools.permissions.require_approval =
                vec![swage_config::model::RequireApprovalEntry::Simple(
                    "shell".into(),
                )];
            config
        };
        for (what, config, shells) in vec![
            ("reads files", granted(&["file_read"], &[]), vec![looks]),
            ("set up before", granted(&["file_list"], &[]), vec![lists]),
            ("set up before", granted(&["file_search"], &[]), vec![looks]),
            ("everything", granted(&["*"], &[]), vec!["shell"]),
            ("shell waits for a yes", asks(), vec!["shell", looks]),
            ("shell denied", granted(&["*"], &["shell"]), vec![looks]),
            (
                "wildcard with file_read and shell denied",
                granted(&["*"], &["shell", "file_read"]),
                vec![lists],
            ),
            (
                "wildcard with file_read denied and shell_read_only named",
                granted(&["*", looks], &["shell", "file_read"]),
                vec![looks],
            ),
            (
                "wildcard with file_read denied and file_search named",
                granted(&["*", "file_search"], &["shell", "file_read"]),
                vec![looks],
            ),
            (
                "no shell",
                granted(&["*"], &["shell", looks, lists]),
                vec![],
            ),
            (
                "searching denied before",
                granted(&["file_read"], &["file_search"]),
                vec![lists],
            ),
            (
                "reading denied before",
                granted(&["file_search"], &["file_read"]),
                vec![looks],
            ),
            (
                "both denied before",
                granted(&["file_read"], &["file_list", "file_search"]),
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

#[tokio::test(flavor = "multi_thread")]
async fn a_shell_gives_the_default_limit_of_the_machine_running_it() {
    journey(async {
        let files = Files::new();
        let client = ResolvedConfig::default();
        for shell in ["shell", "shell_read_only", "shell_list_only"] {
            for paired in [false, true] {
                let mut config = granted(&[shell], &[]);
                config.runtime.tools.shell_timeout_secs = 60;
                let expected = if paired {
                    client.runtime.tools.shell_timeout_secs
                } else {
                    60
                };
                let (provider, requests) =
                    CapturingProvider::new("looks", vec![text_round("Done.")]);
                let requests = turn_of(
                    provider,
                    &requests,
                    0,
                    tools_of(&config, true),
                    paired.then(|| {
                        swage_gateway::startup::workspace_tools(
                            &client,
                            ShellEnvironment::Inherited,
                        )
                    }),
                    config,
                    &files.project(),
                )
                .await;
                let declaration = requests[0]
                    .tool_definitions
                    .iter()
                    .find(|tool| tool["name"] == shell)
                    .unwrap_or_else(|| panic!("missing {shell} with paired={paired}"));
                let limit = &declaration["parameters"]["properties"]["timeout_secs"];
                let numbers: Vec<_> = limit["description"]
                    .as_str()
                    .unwrap()
                    .split(|c: char| !c.is_ascii_digit())
                    .filter_map(|number| number.parse::<u64>().ok())
                    .collect();
                assert!(
                    numbers.contains(&expected),
                    "{shell} with paired={paired}: {limit}"
                );
                if paired {
                    assert!(!numbers.contains(&60), "{shell}: {limit}");
                }
            }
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

#[tokio::test(flavor = "multi_thread")]
async fn a_helper_can_list_with_a_file_grant_but_cannot_read_after_a_denial() {
    journey(async {
        let files = Files::new();
        let config = granted(&["delegate", "file_write"], &["file_read"]);
        let mut tools = tools_of(&config, true);
        tools.push(Arc::new(swage_tool::delegate::DelegateTool));
        let rounds = vec![
            call(
                0,
                "delegate",
                json!({"target_agent":"gateway", "task":"Check the project"}),
            ),
            call(1, "shell_list_only", json!({"command":"ls src"})),
            call(
                2,
                "shell_read_only",
                json!({"command":"rg first_error src"}),
            ),
            text_round("Finished checking."),
            text_round("Done."),
        ];
        let (provider, requests) = CapturingProvider::new("looks", rounds);
        let requests = turn_of(
            provider,
            &requests,
            4,
            tools,
            None,
            config,
            &files.project(),
        )
        .await;
        // The helper sees both results before the parent hears its answer.
        let helper = &requests[1..4];
        let listed = returned(helper, 1);
        assert_eq!(listed["success"], true, "{listed}");
        assert!(
            listed["output"].as_str().unwrap().contains("one.rs"),
            "{listed}"
        );
        let read = returned(helper, 2);
        assert_eq!(
            read["refused"]["lacks"][0]["standing"], "cannot_have",
            "{read}"
        );
    })
    .await;
}

/// An agent that may list files and not read them finds them by name, and
/// gets at nothing that is in them.
#[tokio::test(flavor = "multi_thread")]
async fn a_shell_that_lists_shows_names_and_not_contents() {
    journey(async {
        let files = Files::new();
        let commands = [
            ("find . -name '*.rs'", true),
            ("ls src", true),
            ("rg --files --no-ignore", true),
            ("cat src/one.rs", false),
            ("rg first_error", false),
            ("echo new > src/new.rs", false),
        ];
        let calls: Vec<_> = commands
            .iter()
            .map(|(command, _)| ("shell_list_only", json!({ "command": command })))
            .collect();
        let requests = turn(granted(&["file_list"], &[]), &files.project(), &calls).await;
        for (index, (command, lists)) in commands.iter().enumerate() {
            let told = answer(&requests, index);
            let output = returned(&requests, index)["output"].clone();
            let found = output
                .as_str()
                .is_some_and(|output| output.lines().any(|line| line.ends_with("one.rs")));
            assert_eq!(found, *lists, "{command}: {told}");
            assert!(!told.contains("fn first_error"), "{command}: {told}");
        }
        assert!(!files.project().join("src/new.rs").exists());
    })
    .await;
}

/// Where the system can hold no command to looking, an agent still searches
/// inside files and lists them, within the same folders, and is told when it
/// asks for more than that.
#[tokio::test(flavor = "multi_thread")]
async fn an_agent_searches_where_no_command_can_be_held_to_looking() {
    journey(async {
        let files = Files::new();
        let outside = files.elsewhere();
        std::os::unix::fs::symlink(&outside, files.project().join("away")).unwrap();
        let (reads, lists) = ("shell_read_only", "shell_list_only");
        let program = files.project().join("program");
        for (allow, shell, command, found) in [
            (
                "file_read",
                reads,
                "rg 'fn \\w+_error'".to_owned(),
                Some("second_error"),
            ),
            (
                "file_read",
                reads,
                "rg --files -g '*.rs'".to_owned(),
                Some("one.rs"),
            ),
            (
                "file_read",
                reads,
                "rg fine src/one.rs".to_owned(),
                Some("fn fine"),
            ),
            (
                "file_search",
                reads,
                "rg \"fine\\(\"".to_owned(),
                Some("fn fine"),
            ),
            ("file_list", lists, "rg --files".to_owned(), Some("one.rs")),
            ("file_list", lists, "rg fine".to_owned(), None),
            (
                "file_read",
                reads,
                format!("rg kept '{}'", outside.display()),
                None,
            ),
            ("file_read", reads, "rg --follow -uu kept".to_owned(), None),
            (
                "file_read",
                reads,
                format!("rg --pre '{}' fine", program.display()),
                None,
            ),
            (
                "file_read",
                reads,
                format!("rg -f '{}/notes.txt' .", outside.display()),
                None,
            ),
            ("file_read", reads, "cat src/one.rs".to_owned(), None),
            (
                "file_list",
                lists,
                "tail -c +1 -- src/one.rs | head -c 99".to_owned(),
                None,
            ),
            (
                "file_read",
                reads,
                format!(
                    "tail -c +1 -- '{}/notes.txt' | head -c 99",
                    outside.display()
                ),
                None,
            ),
            ("file_read", reads, "ls && touch new".to_owned(), None),
            ("file_read", reads, "rg fine; touch new".to_owned(), None),
            ("file_read", reads, "rg fine > new".to_owned(), None),
            ("file_read", reads, "rg \"$(touch new)\"".to_owned(), None),
        ] {
            let config = granted(&[allow], &[]);
            let requests = turn_with(
                on_a_system_that_holds_no_command(&config),
                config,
                &files.project(),
                &[(shell, json!({ "command": command }))],
            )
            .await;
            assert!(told_of(&requests[0]).contains(&shell), "{command}");
            let told = answer(&requests, 0);
            match found {
                Some(text) => assert!(told.contains(text), "{command}: {told}"),
                None => {
                    for text in ["kept elsewhere", "fn fine"] {
                        assert!(!told.contains(text), "{command}: {told}");
                    }
                }
            }
            assert!(!files.project().join("new").exists(), "{command}");
        }
    })
    .await;
}

/// An agent that could list a folder before sees as much of it on any system:
/// folders, empty ones among them, links and the sizes of files. It sees
/// nothing of a folder outside its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_folder_is_listed_with_all_that_is_in_it_on_any_system() {
    journey(async {
        let files = Files::new();
        let project = files.project();
        std::fs::create_dir_all(project.join("dist/old/empty")).unwrap();
        std::fs::write(project.join(".hidden"), "").unwrap();
        std::os::unix::fs::symlink(files.elsewhere(), project.join("away")).unwrap();
        let outside = files.elsewhere().display().to_string();
        let shown = |output: &Value| -> Vec<String> {
            let lines = output.as_str().unwrap_or_default().lines();
            lines.map(|line| line.trim().to_owned()).collect()
        };
        for (allow, shell) in [
            ("file_list", "shell_list_only"),
            ("file_read", "shell_read_only"),
        ] {
            for holds_commands in [true, false] {
                let what = format!("{shell}, any command: {holds_commands}");
                let config = granted(&[allow], &[]);
                let calls = [
                    "ls",
                    "ls -A",
                    "ls dist/old",
                    "ls -R dist",
                    "ls -l src",
                    "ls -la",
                    "ls -d dist src/one.rs",
                    "ls missing",
                    &format!("ls '{outside}'"),
                    "ls away",
                    "ls -LR",
                ]
                .map(|command| (shell, json!({ "command": command })));
                let requests =
                    turn_with(tools_of(&config, holds_commands), config, &project, &calls).await;
                let output = |index| shown(&returned(&requests, index)["output"]);
                assert_eq!(output(0), ["away", "dist", "src"], "{what}");
                assert!(output(1).contains(&".hidden".to_owned()), "{what}");
                assert_eq!(output(2), ["empty"], "{what}");
                assert_eq!(
                    output(3),
                    [
                        "dist:",
                        "old",
                        "",
                        "dist/old:",
                        "empty",
                        "",
                        "dist/old/empty:"
                    ],
                    "{what}"
                );
                let size = project.join("src/one.rs").metadata().unwrap().len();
                let one = output(4)
                    .into_iter()
                    .find(|line| line.ends_with(" one.rs"))
                    .unwrap();
                assert!(one.contains(&format!(" {size} ")), "{what}: {one}");
                let long = output(5);
                let line = |end: &str| long.iter().find(|line| line.ends_with(end)).unwrap();
                assert!(line(" dist").starts_with('d'), "{what}: {long:?}");
                let link = line(&format!(" away -> {outside}"));
                assert!(link.starts_with('l'), "{what}: {long:?}");
                assert_eq!(output(6), ["dist", "src/one.rs"], "{what}");
                for index in 7..=10 {
                    let told = answer(&requests, index);
                    assert!(told.contains("is_error: true"), "{what}: {told}");
                    assert!(!told.contains("notes.txt"), "{what}: {told}");
                }
            }
        }
    })
    .await;
}

/// A model that makes one call, and then the call that its result says reads
/// the rest.
struct ReadsOn {
    first: (&'static str, Value),
    requests: Arc<Mutex<Vec<CompletionRequest>>>,
}

#[async_trait::async_trait]
impl LlmProvider for ReadsOn {
    fn model_id(&self) -> &str {
        "reads-on"
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unreachable!("it streams")
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("it streams")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let mut requests = self.requests.lock().unwrap();
        let round = match requests.len() {
            0 => call(0, self.first.0, self.first.1.clone()),
            1 => {
                let next = &returned(std::slice::from_ref(&request), 0)["stdout_follow_up"];
                let tool = next["tool"].as_str().unwrap_or("none was named");
                call(1, tool, next["arguments"].clone())
            }
            _ => text_round("Done."),
        };
        requests.push(request);
        Box::pin(futures::stream::iter(round))
    }
}

/// Output too long to return comes with the call that reads the rest, which
/// is one of a tool the agent is told of whatever it was allowed, and
/// whichever machine runs it.
#[tokio::test(flavor = "multi_thread")]
async fn the_rest_of_a_long_result_is_read_with_a_tool_the_agent_has() {
    journey(async {
        let files = Files::new();
        for number in 0..400 {
            std::fs::write(files.project().join(format!("{number:04}-a-file")), "x").unwrap();
        }
        // It lies where the first result is cut.
        let in_the_middle = "0180-a-file";
        // Whether the gateway holds a shell to looking, and the paired
        // machine where the tools run on one.
        let machines = [
            (true, None),
            (false, None),
            (true, Some(true)),
            (true, Some(false)),
            (false, Some(true)),
            (false, Some(false)),
        ];
        for (allow, deny, shell) in [
            (vec!["file_list"], vec![], "shell_list_only"),
            (vec!["file_search"], vec![], "shell_read_only"),
            (vec!["file_list", "file_search"], vec![], "shell_read_only"),
            (vec!["file_read"], vec![], "shell_read_only"),
            (vec!["file_edit"], vec![], "shell_read_only"),
            (vec!["file_write"], vec![], "shell_read_only"),
            (vec!["file_write"], vec!["file_search"], "shell_list_only"),
            (vec!["shell"], vec![], "shell"),
            (vec!["*"], vec!["file_read"], "shell"),
        ] {
            for (gateway, paired) in machines {
                // On a paired machine an ordinary command waits for a yes.
                let shell = if shell == "shell" && paired.is_some() {
                    if allow == ["shell"] {
                        continue;
                    }
                    // The wildcard still permits listing. The paired machine
                    // cannot run the general shell without asking.
                    "shell_list_only"
                } else {
                    shell
                };
                let what = format!("{allow:?}, gateway {gateway}, paired {paired:?}");
                let mut config = granted(&allow, &deny);
                config.runtime.tools.max_output_bytes = 3000;
                let requests = Arc::new(Mutex::new(Vec::new()));
                // What the machine that runs it can do, and no more.
                let command = if paired.unwrap_or(gateway) {
                    "ls | sort"
                } else {
                    "ls"
                };
                let model = ReadsOn {
                    first: (shell, json!({ "command": command })),
                    requests: Arc::clone(&requests),
                };
                let requests = turn_of(
                    model,
                    &requests,
                    2,
                    tools_of(&config, gateway),
                    paired.map(|holds| tools_of(&config, holds)),
                    config,
                    &files.project(),
                )
                .await;
                let (cut, rest) = (answer(&requests, 0), answer(&requests, 1));
                assert!(cut.contains("0000-a-file"), "{what}: {cut}");
                let next = &returned(&requests, 0)["stdout_follow_up"]["tool"];
                let told = told_of(&requests[1]);
                assert!(told.contains(&next.as_str().unwrap()), "{what}: {next}");
                assert!(!cut.contains(in_the_middle), "{what}: {cut}");
                assert!(rest.contains(in_the_middle), "{what}: {rest}");
            }
        }
    })
    .await;
}

/// On a machine that runs Swage's held ripgrep, ignore files outside the
/// permitted folders or inside a listing-only folder neither hide results nor
/// emit diagnostics, and a closed folder inside a granted one can still be
/// listed on both Landlock and held-program routes.
#[tokio::test(flavor = "multi_thread")]
async fn held_ripgrep_ignores_only_readable_rules_and_lists_closed_folders() {
    journey(async {
        let files = Files::new();
        let project = files.project();
        // A parent .gitignore outside the permitted workspace that would hide
        // everything in the project if read, plus invalid syntax that would
        // emit a diagnostic if read.
        std::fs::write(files.root.path().join(".gitignore"), "*.rs\n[invalid\n").unwrap();
        // A .gitignore inside the project with a rule hiding src/one.rs and an
        // invalid pattern line: readable under shell_read_only, unreadable
        // under shell_list_only.
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::write(project.join(".gitignore"), "two.txt\n").unwrap();
        // A symlinked .ignore inside the project pointing outside it: never readable.
        std::fs::write(files.elsewhere().join("outside.ignore"), "one.rs\n[bad\n").unwrap();
        std::os::unix::fs::symlink(
            files.elsewhere().join("outside.ignore"),
            project.join(".ignore"),
        )
        .unwrap();
        // A private (closed-to-reading) folder inside the workspace.
        let closed = project.join("private");
        std::fs::create_dir_all(&closed).unwrap();
        std::fs::write(closed.join("secret.txt"), "top_secret_token\n").unwrap();
        std::fs::write(closed.join(".gitignore"), "secret.txt\n[closed_bad\n").unwrap();

        let with_closed = |allow: &[&str]| {
            let mut config = granted(allow, &[]);
            config.waits_for_yes.0 = vec![format!("folder:{}", closed.display()).parse().unwrap()];
            config
        };

        // 1. Listing under shell_list_only (held-program route):
        //    neither parent .gitignore nor project .gitignore nor symlinked .ignore
        //    nor closed/.gitignore is read, so one.rs, two.txt and private/secret.txt
        //    all appear with no ignore diagnostics.
        let config = with_closed(&["file_list"]);
        let requests = turn_with(
            on_a_system_that_holds_no_command(&config),
            config,
            &project,
            &[
                ("shell_list_only", json!({ "command": "rg --files" })),
                ("shell_list_only", json!({ "command": "ls private" })),
            ],
        )
        .await;
        let listed = returned(&requests, 0)["output"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            listed.contains("src/one.rs"),
            "parent/symlink ignore leaked: {listed}"
        );
        assert!(
            listed.contains("src/two.txt"),
            "project .gitignore read during listing: {listed}"
        );
        assert!(
            listed.contains("private/secret.txt"),
            "closed folder not listed: {listed}"
        );
        assert!(
            !listed.contains("[invalid")
                && !listed.contains("[bad")
                && !listed.contains("[closed_bad"),
            "diagnostic leaked: {listed}"
        );
        let ls_private = returned(&requests, 1)["output"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            ls_private.contains("secret.txt"),
            "ls private failed: {ls_private}"
        );

        // 2. Searching under shell_read_only (held-program route):
        //    project .gitignore IS readable (so two.txt is ignored), while parent
        //    .gitignore and symlinked .ignore are NOT readable (so one.rs is found
        //    with no diagnostics), and closed/secret.txt is NOT read, while
        //    closed folder names ARE still listable on both Landlock and held routes.
        for holds_commands in [false, true] {
            let config = with_closed(&["file_read"]);
            let list_cmd = if holds_commands {
                "rg --files --no-ignore private"
            } else {
                "rg --files private"
            };
            let calls = [
                (
                    "shell_read_only",
                    json!({ "command": "rg 'fn |top_secret'" }),
                ),
                ("shell_read_only", json!({ "command": list_cmd })),
            ];
            let requests =
                turn_with(tools_of(&config, holds_commands), config, &project, &calls).await;
            let search = returned(&requests, 0)["output"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(
                search.contains("first_error"),
                "holds={holds_commands}: {search}"
            );
            assert!(
                !search.contains("second_error"),
                "readable .gitignore should ignore two.txt (holds={holds_commands}): {search}"
            );
            assert!(
                !search.contains("top_secret_token"),
                "closed folder read (holds={holds_commands}): {search}"
            );
            if !holds_commands {
                assert!(
                    !search.contains("[invalid") && !search.contains("[bad"),
                    "unreadable ignore diagnostic leaked: {search}"
                );
            }
            let private_list = returned(&requests, 1)["output"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(
                private_list.contains("secret.txt"),
                "closed folder should still be listable (holds={holds_commands}): {private_list}"
            );
        }
    })
    .await;
}

fn run_rg(
    cwd: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    held_places: Option<&[&Path]>,
) -> (Vec<String>, String) {
    use std::os::unix::process::CommandExt;

    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_swage"));
    cmd.arg0("rg").args(args).current_dir(cwd).env_clear();
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if let Some(places) = held_places {
        let look = swage_sandbox::LookOnly {
            places: places.iter().map(|p| p.to_path_buf()).collect(),
            listed: Vec::new(),
            closed: Vec::new(),
        };
        cmd.env("SWAGE_HELD_TO_JSON", serde_json::to_string(&look).unwrap());
    }
    let out = cmd.output().unwrap();
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    lines.sort();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (lines, stderr)
}

#[test]
fn held_ripgrep_uses_readable_settings_and_checks_their_arguments() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let project = root.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("public"), "needle\n").unwrap();
    std::fs::write(project.join(".hidden"), "Needle\n").unwrap();
    let config = project.join(".rgconfig");
    std::fs::write(&config, "--hidden\n--ignore-case\n").unwrap();
    let env = [("RIPGREP_CONFIG_PATH", ".rgconfig")];
    let held = |args: &[&str]| run_rg(&project, args, &env, Some(&[&project]));
    let search = ["-H", "needle", "."];
    let ordinary = run_rg(&project, &search, &env, None);
    assert_eq!(held(&search), ordinary);
    assert_eq!(ordinary.0.len(), 2, "{ordinary:?}");
    assert!(ordinary.0.iter().any(|line| line.contains(".hidden")));
    assert!(ordinary.1.is_empty(), "{ordinary:?}");
    for flag in ["--case-sensitive", "--no-config"] {
        let args = [flag, "-H", "needle", "."];
        let result = held(&args);
        assert_eq!(result, run_rg(&project, &args, &env, None));
        assert_eq!(result.0.len(), 1, "{result:?}");
        assert!(result.0[0].contains("public"));
    }

    // The settings cannot start another program or read patterns from a
    // closed file. An invalid pattern would quote its contents on stderr.
    std::fs::write(root.join("patterns"), "[closed-pattern\n").unwrap();
    for flag in ["--pre=cat", "--file=../patterns"] {
        std::fs::write(&config, flag).unwrap();
        let (lines, error) = held(&search);
        assert!(lines.is_empty(), "{flag}: {lines:?}");
        assert!(
            !error.is_empty() && !error.contains("closed-pattern"),
            "{error}"
        );
        let direct = run_rg(
            &project,
            &[flag, "-H", "needle", "."],
            &[],
            Some(&[&project]),
        );
        assert_eq!(error, direct.1);
    }

    // A link inside the project does not make a closed config readable.
    // Neither its flags nor a diagnostic about the invalid one may appear.
    std::fs::write(
        root.join("settings"),
        "--hidden\n--unknown-private-option\n",
    )
    .unwrap();
    std::fs::remove_file(&config).unwrap();
    std::os::unix::fs::symlink("../settings", &config).unwrap();
    let (lines, error) = held(&["-H", "-i", "needle", "."]);
    assert!(error.is_empty(), "{error}");
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("public"));
}

/// Held ripgrep matches ordinary ripgrep on every readable ignore rule:
/// precedence across `.rgignore`, `.ignore`, `.gitignore`, global Git ignore
/// and `--ignore-file`, nested Git repository boundaries, and hidden-file
/// whitelisting — while disregarding unreadable global Git config/ignore files.
#[test]
fn held_ripgrep_matches_ordinary_ripgrep_on_readable_ignore_rules() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let empty_home = root.join("empty-home");
    let empty_xdg = root.join("empty-xdg");
    let empty_sys = root.join("empty-sys-gitconfig");
    std::fs::create_dir_all(&empty_home).unwrap();
    std::fs::create_dir_all(&empty_xdg).unwrap();
    std::fs::write(&empty_sys, "").unwrap();
    let base_envs = [
        ("HOME", empty_home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", empty_xdg.to_str().unwrap()),
        ("GIT_CONFIG_SYSTEM", empty_sys.to_str().unwrap()),
    ];

    let assert_same = |label: &str,
                       dir: &Path,
                       args: &[&str],
                       extra_envs: &[(&str, &str)],
                       expected_present: &[&str],
                       expected_absent: &[&str]| {
        let mut envs = base_envs.to_vec();
        envs.extend_from_slice(extra_envs);
        let (ordinary, ord_err) = run_rg(dir, args, &envs, None);
        let (held, held_err) = run_rg(dir, args, &envs, Some(&[&root]));
        assert_eq!(
            held, ordinary,
            "{label} ({args:?}): held={held:?} (err={held_err:?}) vs ordinary={ordinary:?} (err={ord_err:?})"
        );
        for item in expected_present {
            assert!(
                held.iter().any(|line| line.contains(item)),
                "{label} ({args:?}): expected {item} in {held:?}"
            );
        }
        for item in expected_absent {
            assert!(
                !held.iter().any(|line| line.contains(item)),
                "{label} ({args:?}): unexpected {item} in {held:?}"
            );
        }
    };

    // 1. Precedence: parent .ignore `!yes.txt` outranks child src/.gitignore `*.txt`.
    let prec = root.join("precedence");
    std::fs::create_dir_all(prec.join(".git")).unwrap();
    std::fs::create_dir_all(prec.join("src")).unwrap();
    std::fs::write(prec.join(".ignore"), "!yes.txt\n").unwrap();
    std::fs::write(prec.join("src/.gitignore"), "*.txt\n").unwrap();
    std::fs::write(prec.join("src/yes.txt"), "needle\n").unwrap();
    std::fs::write(prec.join("src/no.txt"), "needle\n").unwrap();
    for args in [&["--files"][..], &["-H", "needle"][..]] {
        assert_same(
            "ignore-over-gitignore",
            &prec,
            args,
            &[],
            &["src/yes.txt"],
            &["src/no.txt"],
        );
    }

    // 2. Reversed precedence: parent .ignore `yes.txt` excludes despite child src/.gitignore `!yes.txt`.
    std::fs::write(prec.join(".ignore"), "yes.txt\n").unwrap();
    std::fs::write(prec.join("src/.gitignore"), "!yes.txt\n").unwrap();
    for args in [&["--files"][..], &["-H", "needle"][..]] {
        assert_same(
            "ignore-excludes-over-gitignore-whitelist",
            &prec,
            args,
            &[],
            &["src/no.txt"],
            &["src/yes.txt"],
        );
    }

    // 3. `.rgignore` outranks `.ignore`.
    std::fs::write(prec.join(".rgignore"), "!yes.txt\n").unwrap();
    for args in [&["--files"][..], &["-H", "needle"][..]] {
        assert_same(
            "rgignore-over-ignore",
            &prec,
            args,
            &[],
            &["src/yes.txt"],
            &[],
        );
    }

    // 4. Hidden files restored by readable `!.hidden` / `!.secret/`, while unmentioned dotfiles stay hidden.
    let hidden = root.join("hidden");
    std::fs::create_dir_all(hidden.join(".git")).unwrap();
    std::fs::create_dir_all(hidden.join(".secret")).unwrap();
    std::fs::write(hidden.join(".gitignore"), "!.hidden\n!.secret/\n").unwrap();
    std::fs::write(hidden.join(".hidden"), "needle\n").unwrap();
    std::fs::write(hidden.join(".other_hidden"), "needle\n").unwrap();
    std::fs::write(hidden.join(".secret/inside.txt"), "needle\n").unwrap();
    for args in [&["--files"][..], &["-H", "needle"][..]] {
        assert_same(
            "hidden-whitelist",
            &hidden,
            args,
            &[],
            &[".hidden", ".secret/inside.txt"],
            &[".other_hidden"],
        );
    }

    // 5. Nested Git repository stops outer `.gitignore`, while outer `.ignore` still applies.
    let nested = root.join("nested");
    std::fs::create_dir_all(nested.join(".git")).unwrap();
    std::fs::create_dir_all(nested.join("inner/.git")).unwrap();
    std::fs::write(nested.join(".gitignore"), "*.outer\n").unwrap();
    std::fs::write(nested.join(".ignore"), "*.dotignored\n").unwrap();
    std::fs::write(nested.join("outer_drop.outer"), "needle\n").unwrap();
    std::fs::write(nested.join("inner/kept.outer"), "needle\n").unwrap();
    std::fs::write(nested.join("inner/drop.dotignored"), "needle\n").unwrap();
    for args in [&["--files"][..], &["-H", "needle"][..]] {
        assert_same(
            "nested-git-boundary",
            &nested,
            args,
            &[],
            &["inner/kept.outer"],
            &["outer_drop.outer", "inner/drop.dotignored"],
        );
    }

    // 6. Readable global Git ignore via GIT_CONFIG_GLOBAL applies when granted,
    //    and is disregarded cleanly when outside the held grant.
    let global_cfg_dir = root.join("git-global-cfg");
    std::fs::create_dir_all(&global_cfg_dir).unwrap();
    let global_ignore = global_cfg_dir.join("global.ignore");
    let global_gitconfig = global_cfg_dir.join("gitconfig");
    std::fs::write(&global_ignore, "*.globally_ignored\n").unwrap();
    std::fs::write(
        &global_gitconfig,
        format!("[core]\n\texcludesfile = {}\n", global_ignore.display()),
    )
    .unwrap();
    let glob_proj = root.join("global-proj");
    std::fs::create_dir_all(glob_proj.join(".git")).unwrap();
    std::fs::write(glob_proj.join("drop.globally_ignored"), "needle\n").unwrap();
    std::fs::write(glob_proj.join("keep.txt"), "needle\n").unwrap();
    let git_env = [("GIT_CONFIG_GLOBAL", global_gitconfig.to_str().unwrap())];
    for args in [&["--files"][..], &["-H", "needle"][..]] {
        assert_same(
            "readable-global-gitignore",
            &glob_proj,
            args,
            &git_env,
            &["keep.txt"],
            &["drop.globally_ignored"],
        );
    }
    // When only `glob_proj` is granted (not `global_cfg_dir`), the unreadable
    // global Git config/ignore is skipped with no diagnostics.
    let mut envs = base_envs.to_vec();
    envs.extend_from_slice(&git_env);
    let (held_without_global, held_err) =
        run_rg(&glob_proj, &["--files"], &envs, Some(&[&glob_proj]));
    assert!(
        held_without_global
            .iter()
            .any(|line| line == "drop.globally_ignored"),
        "unreadable global gitignore should not apply: {held_without_global:?}"
    );
    assert!(
        held_err.is_empty(),
        "unreadable global gitignore leaked diagnostic: {held_err:?}"
    );

    // 7. Explicit `--ignore-file` has lowest precedence and can whitelist hidden files.
    let explicit = root.join("explicit");
    std::fs::create_dir_all(explicit.join(".git")).unwrap();
    let rules = explicit.join("custom.rules");
    std::fs::write(&rules, "*.exp\n!.exp_hidden\n").unwrap();
    std::fs::write(explicit.join(".gitignore"), "!keep.exp\n").unwrap();
    std::fs::write(explicit.join("keep.exp"), "needle\n").unwrap();
    std::fs::write(explicit.join("drop.exp"), "needle\n").unwrap();
    std::fs::write(explicit.join(".exp_hidden"), "needle\n").unwrap();
    let rules_arg = rules.to_str().unwrap();
    for args in [
        &["--ignore-file", rules_arg, "--files"][..],
        &["--ignore-file", rules_arg, "-H", "needle"][..],
    ] {
        assert_same(
            "explicit-ignore-file",
            &explicit,
            args,
            &[],
            &["keep.exp", ".exp_hidden"],
            &["drop.exp"],
        );
    }

    // 8. Symlinked search root inherits readable ignore rules above the link's
    //    target (`.ignore`, `.rgignore`, `.gitignore`), for `link`, `link/`,
    //    `./link` and subdirectories inside the symlink, while still matching
    //    ordinary `rg` when `--no-ignore-parent` is passed.
    for ignore_name in [".ignore", ".rgignore", ".gitignore"] {
        let sym = root.join(format!(
            "symlink-root-{}",
            ignore_name.trim_start_matches('.')
        ));
        std::fs::create_dir_all(sym.join(".git")).unwrap();
        std::fs::create_dir_all(sym.join("extra/real/sub")).unwrap();
        std::fs::write(
            sym.join("extra").join(ignore_name),
            "*.txt\n/real/anchored.md\n",
        )
        .unwrap();
        std::fs::write(sym.join("extra/real/file.txt"), "needle\n").unwrap();
        std::fs::write(sym.join("extra/real/anchored.md"), "needle\n").unwrap();
        std::fs::write(sym.join("extra/real/keep.rs"), "needle\n").unwrap();
        std::fs::write(sym.join("extra/real/sub/deep.txt"), "needle\n").unwrap();
        std::fs::write(sym.join("extra/real/sub/keep.rs"), "needle\n").unwrap();
        std::os::unix::fs::symlink(sym.join("extra/real"), sym.join("link")).unwrap();
        for target in ["link", "link/", "./link", "link/sub"] {
            for args in [&["--files", target][..], &["-H", "needle", target][..]] {
                assert_same(
                    &format!("symlink-root-{ignore_name}-{target}"),
                    &sym,
                    args,
                    &[],
                    &["keep.rs"],
                    &["file.txt", "anchored.md", "deep.txt"],
                );
            }
        }
        // `--no-ignore-parent` disables rules above the symlink target too.
        assert_same(
            &format!("symlink-root-{ignore_name}-no-parent"),
            &sym,
            &["--no-ignore-parent", "--files", "link"],
            &[],
            &["file.txt", "keep.rs"],
            &[],
        );
    }

    // 9. Granted workspace inside a subdirectory of a Git or Jujutsu repository:
    //    the workspace's own readable `.gitignore` applies even though the
    //    repository marker lies above the grant, while an unreadable parent
    //    `.gitignore` above the grant is still skipped with no diagnostics.
    for vcs_marker in [".git", ".jj"] {
        let repo = root.join(format!("sub-grant-{}", vcs_marker.trim_start_matches('.')));
        let sub = repo.join("src");
        std::fs::create_dir_all(repo.join(vcs_marker)).unwrap();
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(repo.join(".gitignore"), "*.rs\n[unreadable_bad\n").unwrap();
        std::fs::write(sub.join(".gitignore"), "*.txt\n").unwrap();
        std::fs::write(sub.join("yes.txt"), "needle\n").unwrap();
        std::fs::write(sub.join("keep.rs"), "needle\n").unwrap();

        for args in [&["--files"][..], &["-H", "needle", "."][..]] {
            let (held, held_err) = run_rg(&sub, args, &base_envs, Some(&[&sub]));
            assert!(
                !held.iter().any(|line| line.contains("yes.txt")),
                "{vcs_marker} ({args:?}): readable workspace .gitignore should ignore yes.txt: {held:?}"
            );
            assert!(
                held.iter().any(|line| line.contains("keep.rs")),
                "{vcs_marker} ({args:?}): unreadable parent .gitignore leaked: {held:?}"
            );
            assert!(
                held_err.is_empty(),
                "{vcs_marker} ({args:?}): unreadable parent .gitignore emitted diagnostic: {held_err:?}"
            );
        }
        // When the parent `.gitignore` is absent, held `rg` granted only `sub`
        // matches ordinary `rg` byte-for-byte.
        std::fs::remove_file(repo.join(".gitignore")).unwrap();
        for args in [&["--files"][..], &["-H", "needle", "."][..]] {
            let (ordinary, ord_err) = run_rg(&sub, args, &base_envs, None);
            let (held, held_err) = run_rg(&sub, args, &base_envs, Some(&[&sub]));
            assert_eq!(
                held, ordinary,
                "{vcs_marker} sub-only grant ({args:?}): held={held:?} ({held_err:?}) vs ordinary={ordinary:?} ({ord_err:?})"
            );
        }
    }

    // 10. Search paths containing `..` after a symbolic link resolve through
    //     the symlink before applying `..` (`.ignore`, `.rgignore`, `.gitignore`).
    for ignore_name in [".ignore", ".rgignore", ".gitignore"] {
        let dotdot = root.join(format!(
            "symlink-dotdot-{}",
            ignore_name.trim_start_matches('.')
        ));
        std::fs::create_dir_all(dotdot.join(".git")).unwrap();
        std::fs::create_dir_all(dotdot.join("extra/real")).unwrap();
        std::fs::write(
            dotdot.join("extra").join(ignore_name),
            "*.txt\n/real/anchored.md\n",
        )
        .unwrap();
        std::fs::write(dotdot.join("extra/real/a.txt"), "needle\n").unwrap();
        std::fs::write(dotdot.join("extra/real/anchored.md"), "needle\n").unwrap();
        std::fs::write(dotdot.join("extra/real/keep.rs"), "needle\n").unwrap();
        std::fs::write(dotdot.join("extra/b.txt"), "needle\n").unwrap();
        std::fs::write(dotdot.join("extra/keep_top.rs"), "needle\n").unwrap();
        std::os::unix::fs::symlink(dotdot.join("extra/real"), dotdot.join("link")).unwrap();

        for target in ["link/..", "link/../", "./link/..", "link/../real"] {
            for args in [&["--files", target][..], &["-H", "needle", target][..]] {
                assert_same(
                    &format!("symlink-dotdot-{ignore_name}-{target}"),
                    &dotdot,
                    args,
                    &[],
                    &["keep.rs"],
                    &["a.txt", "b.txt", "anchored.md"],
                );
            }
        }
    }

    // 11. Overlapping search roots reaching the same file via different routes
    //     apply the rules of the root that actually started each visit.
    let overlap = root.join("overlapping-roots");
    std::fs::create_dir_all(overlap.join(".git")).unwrap();
    std::fs::create_dir_all(overlap.join("outside/target")).unwrap();
    std::fs::create_dir_all(overlap.join("nest/sub")).unwrap();
    std::fs::write(overlap.join("outside/target/z.txt"), "needle\n").unwrap();
    std::fs::write(overlap.join("outside/.ignore"), "*.txt\n").unwrap();
    std::os::unix::fs::symlink("../outside/target", overlap.join("nest/alias")).unwrap();

    for roots_order in [&["nest", "nest/alias"][..], &["nest/alias", "nest"][..]] {
        for args in [
            vec!["--files", "-L", roots_order[0], roots_order[1]],
            vec!["-H", "needle", "-L", roots_order[0], roots_order[1]],
        ] {
            assert_same(
                &format!("overlap-outside-ignore-{roots_order:?}"),
                &overlap,
                &args,
                &[],
                &["nest/alias/z.txt"],
                &[],
            );
        }
    }

    // Move `.ignore` from `outside/` to `nest/`: still reported once, never twice.
    std::fs::remove_file(overlap.join("outside/.ignore")).unwrap();
    std::fs::write(overlap.join("nest/.ignore"), "*.txt\n").unwrap();
    for roots_order in [&["nest", "nest/alias"][..], &["nest/alias", "nest"][..]] {
        for args in [
            vec!["--files", "-L", roots_order[0], roots_order[1]],
            vec!["-H", "needle", "-L", roots_order[0], roots_order[1]],
        ] {
            assert_same(
                &format!("overlap-nest-ignore-{roots_order:?}"),
                &overlap,
                &args,
                &[],
                &["nest/alias/z.txt"],
                &[],
            );
        }
    }

    // Non-symlink overlapping roots with `--no-ignore-parent`: ignored under
    // `nest`, included once under `nest/sub`.
    std::fs::write(overlap.join("nest/sub/a.txt"), "needle\n").unwrap();
    for roots_order in [&["nest", "nest/sub"][..], &["nest/sub", "nest"][..]] {
        for args in [
            vec![
                "--files",
                "--no-ignore-parent",
                roots_order[0],
                roots_order[1],
            ],
            vec![
                "-H",
                "needle",
                "--no-ignore-parent",
                roots_order[0],
                roots_order[1],
            ],
        ] {
            assert_same(
                &format!("overlap-no-ignore-parent-{roots_order:?}"),
                &overlap,
                &args,
                &[],
                &["nest/sub/a.txt"],
                &[],
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plain_tilde_file_leaves_home_paths_readable() {
    journey(async {
        let files = Files::new();
        std::fs::write(files.project().join("~"), "local file").unwrap();
        let mut env = ProcessEnvGuard::new();
        env.set_var("HOME", files.elsewhere());
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = files.project();
        ctx.allowed_paths.push(files.elsewhere());
        let read = swage_gateway::tool::file_read::FileReadTool {
            max_output_bytes: 1024,
        };
        let result = read
            .execute(json!({"path": "~/notes.txt"}), &ctx)
            .await
            .unwrap();
        assert_eq!(result["output"], "kept elsewhere\n");
    })
    .await;
}

/// A search or listing in a workspace with a literal `~` directory reports
/// `./~/...` unambiguously (whether the root is implicit or explicitly named),
/// passing `~/...` while that folder exists is refused before touching the
/// home folder, and passing `~/...` with HOME unknown fails clearly without
/// creating a `~` folder.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_found_in_a_tilde_folder_stays_unambiguous_and_unknown_home_fails() {
    journey(async {
        let files = Files::new();
        let project = files.project();
        std::fs::create_dir_all(project.join("~/sub")).unwrap();
        std::fs::write(project.join("~/notes.md"), "workspace tilde notes\n").unwrap();
        std::fs::write(project.join("~/sub/deep.md"), "workspace deep notes\n").unwrap();

        // Held ripgrep and ls return `./~/...`, never `~/...`, for both implicit
        // and explicit `~` / `~/...` roots.
        let config = granted(&["file_read"], &[]);
        let requests = turn_with(
            on_a_system_that_holds_no_command(&config),
            config,
            &project,
            &[
                ("shell_read_only", json!({ "command": "rg --files" })),
                ("shell_read_only", json!({ "command": "rg workspace" })),
                ("shell_read_only", json!({ "command": "rg --files '~'" })),
                (
                    "shell_read_only",
                    json!({ "command": "rg -H workspace '~'" }),
                ),
                (
                    "shell_read_only",
                    json!({ "command": "rg -H workspace '~/notes.md'" }),
                ),
                (
                    "shell_read_only",
                    json!({ "command": "rg --files '~/sub'" }),
                ),
                ("shell_read_only", json!({ "command": "ls -R '~'" })),
                ("shell_read_only", json!({ "command": "ls '~/notes.md'" })),
                ("shell_read_only", json!({ "command": "ls -d '~'" })),
            ],
        )
        .await;
        let out = |index| {
            returned(&requests, index)["output"]
                .as_str()
                .unwrap()
                .to_owned()
        };

        let files_out = out(0);
        assert!(
            files_out.lines().any(|line| line == "./~/notes.md"),
            "got: {files_out}"
        );
        assert!(
            !files_out.lines().any(|line| line.starts_with("~/")),
            "ambiguous path: {files_out}"
        );

        let search_out = out(1);
        assert!(search_out.contains("./~/notes.md"), "got: {search_out}");

        let explicit_files = out(2);
        assert!(
            explicit_files.lines().any(|line| line == "./~/notes.md"),
            "rg --files '~': {explicit_files}"
        );
        assert!(
            !explicit_files.lines().any(|line| line.starts_with("~/")),
            "rg --files '~' ambiguous: {explicit_files}"
        );

        let explicit_search = out(3);
        assert!(
            explicit_search.contains("./~/notes.md:workspace tilde notes"),
            "rg -H workspace '~': {explicit_search}"
        );
        assert!(
            !explicit_search.lines().any(|line| line.starts_with("~/")),
            "rg -H workspace '~' ambiguous: {explicit_search}"
        );

        let explicit_file_search = out(4);
        assert!(
            explicit_file_search.contains("./~/notes.md:workspace tilde notes"),
            "rg -H workspace '~/notes.md': {explicit_file_search}"
        );

        let explicit_sub = out(5);
        assert_eq!(explicit_sub.trim(), "./~/sub/deep.md");

        let ls_recursive = out(6);
        assert!(
            ls_recursive.lines().any(|line| line == "./~:"),
            "ls -R '~': {ls_recursive}"
        );
        assert!(
            !ls_recursive.lines().any(|line| line == "~:"),
            "ls -R '~' ambiguous: {ls_recursive}"
        );

        let ls_file = out(7);
        assert_eq!(ls_file.trim(), "./~/notes.md");

        let ls_dir = out(8);
        assert_eq!(ls_dir.trim(), "./~");

        // Giving the exact path returned by `rg --files '~'` to file_read opens
        // the workspace file; giving `~/notes.md` while a literal `~` folder
        // exists is refused clearly.
        let found_path = explicit_files
            .lines()
            .find(|line| line.ends_with("notes.md"))
            .unwrap();
        let mut ctx = swage_tool::context::MockToolContext::new("agent", "session");
        ctx.working_directory = project.clone();
        let read_tool = swage_gateway::tool::file_read::FileReadTool {
            max_output_bytes: 10_000,
        };
        let ok = read_tool
            .execute(json!({ "path": found_path }), &ctx)
            .await
            .unwrap();
        assert_eq!(ok["output"], "workspace tilde notes\n");

        let ambig = read_tool
            .execute(json!({ "path": "~/notes.md" }), &ctx)
            .await
            .unwrap_err();
        let msg = ambig.to_string();
        assert!(
            matches!(
                &ambig,
                swage_core::ToolError::BeforeExecution { source }
                    if matches!(**source, swage_core::ToolError::ExecutionFailed { .. })
            ),
            "expected pre-execution ExecutionFailed (not location approval), got: {ambig:?}"
        );
        assert!(
            msg.contains("./~/notes.md"),
            "should name workspace path: {msg}"
        );

        // With HOME unset, writing `~/new.md` fails clearly and never creates a `~` folder.
        let clean = files.root.path().join("clean");
        std::fs::create_dir_all(&clean).unwrap();
        let mut clean_ctx = swage_tool::context::MockToolContext::new("agent", "session");
        clean_ctx.working_directory = clean.clone();
        let mut env = ProcessEnvGuard::new();
        env.remove_var("HOME");
        let write_tool = swage_gateway::tool::file_write::FileWriteTool;
        let err = write_tool
            .execute(json!({ "path": "~/new.md", "content": "oops" }), &clean_ctx)
            .await
            .unwrap_err();
        assert!(
            matches!(
                &err,
                swage_core::ToolError::BeforeExecution { source }
                    if matches!(**source, swage_core::ToolError::ExecutionFailed { .. })
            ),
            "expected pre-execution ExecutionFailed with HOME unset, got: {err:?}"
        );
        assert!(
            !clean.join("~").exists(),
            "must not create a literal ~ folder"
        );
    })
    .await;
}

/// A path containing `..` after a symbolic link (both inside and outside a
/// literal `~` folder) opens, edits and writes the same file the search found,
/// refuses or asks about escapes outside the workspace, and still creates a
/// new file beneath not-yet-existing folders with `..` in the path.
#[tokio::test(flavor = "multi_thread")]
async fn file_tools_follow_symlinks_before_dotdot_matching_search() {
    journey(async {
        let files = Files::new();
        let project = files.project();
        let outside = files.elsewhere();
        std::fs::create_dir_all(project.join("extra/real")).unwrap();
        std::fs::create_dir_all(project.join("~")).unwrap();
        std::fs::create_dir_all(outside.join("real")).unwrap();
        std::fs::write(project.join("extra/b.txt"), "needle target\n").unwrap();
        std::fs::write(project.join("b.txt"), "root decoy\n").unwrap();
        std::fs::write(project.join("~/b.txt"), "tilde decoy\n").unwrap();
        std::fs::write(outside.join("secret.txt"), "outside secret\n").unwrap();

        std::os::unix::fs::symlink("extra/real", project.join("link")).unwrap();
        std::os::unix::fs::symlink("../extra/real", project.join("~/link")).unwrap();
        std::os::unix::fs::symlink(outside.join("real"), project.join("away")).unwrap();
        std::os::unix::fs::symlink(outside.join("real"), project.join("~/away")).unwrap();

        // Held ripgrep finds `extra/b.txt` via both `link/..` and `~/link/..`.
        let config = granted(&["file_read"], &[]);
        let requests = turn_with(
            on_a_system_that_holds_no_command(&config),
            config,
            &project,
            &[
                (
                    "shell_read_only",
                    json!({ "command": "rg -H needle 'link/..'" }),
                ),
                (
                    "shell_read_only",
                    json!({ "command": "rg -H needle '~/link/..'" }),
                ),
            ],
        )
        .await;
        let extract_path = |index| {
            returned(&requests, index)["output"]
                .as_str()
                .unwrap()
                .lines()
                .find_map(|line| line.split(':').next())
                .unwrap()
                .to_owned()
        };
        let plain_found = extract_path(0);
        let tilde_found = extract_path(1);
        assert_eq!(plain_found, "link/../b.txt");
        assert_eq!(tilde_found, "./~/link/../b.txt");

        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::NewSession {
                topic_id: topic.id,
                agent_id: "agent".into(),
                origin: swage_storage::SessionOrigin::Direct,
                metadata: None,
                active_workspace_attachment_id: None,
            })
            .await
            .unwrap();
        storage
            .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
                topic_id: topic.id,
                label: "Project".into(),
                path: project.display().to_string(),
                permissions: vec!["read".into(), "write".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
        let mut base = swage_tool::context::MockToolContext::new("agent", session.id.to_string());
        base.working_directory = project.clone();
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let ctx = swage_gateway::tool_executor::GatewayToolContext::new(&base, tx, storage);
        let read_tool = swage_gateway::tool::file_read::FileReadTool {
            max_output_bytes: 10_000,
        };
        let edit_tool = swage_gateway::tool::file_edit::FileEditTool;
        let write_tool = swage_gateway::tool::file_write::FileWriteTool;

        // 1. Read through both paths returns `extra/b.txt`, never the decoys.
        for path in [&plain_found, &tilde_found] {
            let read = read_tool
                .execute(json!({ "path": path }), &ctx)
                .await
                .unwrap();
            assert_eq!(read["output"], "needle target\n", "{path}");
        }

        // 2. Edit through both paths updates `extra/b.txt` and leaves decoys intact.
        edit_tool
            .execute(
                json!({
                    "changes": [{
                        "path": plain_found,
                        "edits": [{ "type": "replace", "old_text": "needle target", "new_text": "edited via link" }]
                    }]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(project.join("extra/b.txt")).unwrap(),
            "edited via link\n"
        );
        assert_eq!(
            std::fs::read_to_string(project.join("b.txt")).unwrap(),
            "root decoy\n"
        );

        edit_tool
            .execute(
                json!({
                    "changes": [{
                        "path": tilde_found,
                        "edits": [{ "type": "replace", "old_text": "edited via link", "new_text": "edited via tilde link" }]
                    }]
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(project.join("extra/b.txt")).unwrap(),
            "edited via tilde link\n"
        );
        assert_eq!(
            std::fs::read_to_string(project.join("~/b.txt")).unwrap(),
            "tilde decoy\n"
        );

        // 3. Write through both paths writes `extra/b.txt` and leaves decoys intact.
        for (path, body) in [
            (&plain_found, "written via link\n"),
            (&tilde_found, "written via tilde link\n"),
        ] {
            write_tool
                .execute(json!({ "path": path, "content": body }), &ctx)
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(project.join("extra/b.txt")).unwrap(),
                body
            );
        }
        assert_eq!(
            std::fs::read_to_string(project.join("b.txt")).unwrap(),
            "root decoy\n"
        );
        assert_eq!(
            std::fs::read_to_string(project.join("~/b.txt")).unwrap(),
            "tilde decoy\n"
        );

        // 4. Escaping the workspace via `symlink/..` asks location approval for
        //    the outside directory on read, edit and write, without touching it.
        for escape in ["away/../secret.txt", "./~/away/../secret.txt"] {
            for err in [
                read_tool
                    .execute(json!({ "path": escape }), &ctx)
                    .await
                    .unwrap_err(),
                edit_tool
                    .execute(
                        json!({
                            "changes": [{
                                "path": escape,
                                "edits": [{ "type": "replace", "old_text": "outside", "new_text": "changed" }]
                            }]
                        }),
                        &ctx,
                    )
                    .await
                    .unwrap_err(),
                write_tool
                    .execute(json!({ "path": escape, "content": "overwritten" }), &ctx)
                    .await
                    .unwrap_err(),
            ] {
                match err {
                    swage_core::ToolError::RequiresLocationApproval { request } => {
                        assert_eq!(request.path, outside.to_string_lossy(), "{escape}");
                    }
                    other => panic!("expected location approval for {escape}, got {other:?}"),
                }
            }
        }
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "outside secret\n"
        );

        // 5. Creating a new file under missing directories with `..` in its path works.
        for (requested, expected_file, body) in [
            (
                "missing_a/missing_b/../created.txt",
                project.join("missing_a/created.txt"),
                "nested new file\n",
            ),
            (
                "link/../missing_c/missing_d/../created.txt",
                project.join("extra/missing_c/created.txt"),
                "via link new file\n",
            ),
        ] {
            write_tool
                .execute(json!({ "path": requested, "content": body }), &ctx)
                .await
                .unwrap();
            assert_eq!(
                std::fs::read_to_string(&expected_file).unwrap(),
                body,
                "{requested}"
            );
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_paired_edit_names_the_reader_available_to_the_agent() {
    journey(async {
        let files = Files::new();
        let mut config = granted(&["file_edit"], &[]);
        config.permission_preset =
            swage_protocol::client::permission::PermissionPreset::Unrestricted;
        let edit = json!({"changes": [{
            "path": "src/two.txt",
            "edits": [{"type":"replace", "old_text":"missing", "new_text":"updated"}]
        }]});
        let (provider, requests) = CapturingProvider::new(
            "looks",
            vec![call(0, "file_edit", edit), text_round("Done.")],
        );
        let requests = turn_of(
            provider,
            &requests,
            1,
            tools_of(&config, true),
            Some(tools_of(&config, true)),
            config,
            &files.project(),
        )
        .await;
        let result = answer(&requests, 0);
        assert!(told_of(&requests[1]).contains(&"shell_read_only"));
        assert!(result.contains("shell_read_only"), "{result}");
        assert_eq!(
            std::fs::read_to_string(files.project().join("src/two.txt")).unwrap(),
            "fn second_error() {}\n"
        );
    })
    .await;
}
