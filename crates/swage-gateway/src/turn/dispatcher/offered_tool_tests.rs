use swage_core::StreamChunk;
use swage_protocol::client::question::{QuestionPlace, RememberedFor};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, NewTopic};
use swage_storage::store::{SessionStore, ThreadStore, TopicStore};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingProvider, MockProvider, MockStorage, MultiRoundMockProvider, SwageHomeGuard,
    WorkingDirReadTool, codex_turn_config, make_state_offering_memory_read,
    make_storage_with_session,
};
use crate::turn::test_support::{answers_at, tool_question};
use crate::turn::{TurnInput, process_turn};

/// The offering answer follows the runtime that will run the turn: a granted
/// tool that still needs approval is offered by the agent runtime, which
/// pauses for the approval, and withheld by the Codex runtime until a grant
/// lifts the gate.
#[tokio::test]
async fn an_approval_gated_tool_is_offered_only_where_the_runtime_offers_it() {
    use crate::tool::memory::MEMORY_READ_TOOL;
    use crate::turn::dispatcher::turn_offered_tools;

    let (state, _session_id, _captured) =
        make_state_offering_memory_read(&["*"], &[], None, None).await;
    let agent_config = swage_agent::AgentConfig::new("gateway");
    let mut gated = swage_config::ResolvedConfig::default();
    gated.runtime.tools.permissions.allow = vec!["*".into()];
    gated.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            MEMORY_READ_TOOL.into(),
        )];
    let no_answers = crate::question::SessionAnswers::default();
    let dispatcher = state.active_tool_dispatcher();
    let registry = dispatcher
        .registry()
        .for_agent(&agent_config.agent_id, true);
    assert!(
        turn_offered_tools(&state, &gated, &agent_config, &registry, None, &no_answers)
            .is_offered(MEMORY_READ_TOOL),
        "the agent runtime offers a gated tool and pauses for the approval"
    );

    let mut codex = codex_turn_config();
    codex.runtime.tools.permissions = gated.runtime.tools.permissions.clone();
    assert!(
        !turn_offered_tools(&state, &codex, &agent_config, &registry, None, &no_answers)
            .is_offered(MEMORY_READ_TOOL),
        "the Codex runtime withholds a gated tool"
    );

    let place = QuestionPlace {
        session_id: Uuid::new_v4(),
        topic_id: None,
    };
    let allowed = answers_at(
        &place,
        tool_question(MEMORY_READ_TOOL),
        RememberedFor::Session {
            session_id: place.session_id,
        },
    );
    assert!(
        turn_offered_tools(&state, &codex, &agent_config, &registry, None, &allowed)
            .is_offered(MEMORY_READ_TOOL),
        "a remembered answer lifts the gate and the Codex runtime offers the tool"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_plugin_tool_discloses_its_action_scope_before_it_is_offered() {
    use swage_storage::store::Storage;

    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(swage_storage::sqlite::SqliteStorage::in_memory().unwrap());
    let topic = TopicStore::create(
        storage.as_ref(),
        NewTopic {
            name: "Tool tests".into(),
            slug: "tool-tests".into(),
        },
    )
    .await
    .unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn Storage>,
        Arc::clone(&storage) as Arc<dyn TopicStore>,
        Arc::new(MockProvider::new(Vec::new())),
        swage_config::ResolvedConfig::default(),
        ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_owned(),
    );
    let package = root.path().join("fixture");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(
        package.join("plugin.toml"),
        r#"
name = "fixture"
version = "1"
description = "Tool approval fixture."
script = "plugin.js"
variant_of = ["tools.scoped_demo", "tools.whole_demo"]

[[provides.tools]]
name = "scoped_demo"
description = "Acts on an item."
action_argument = "operation"
[provides.tools.parameters]
type = "object"
required = ["operation"]
properties = { operation = { enum = ["read", "clear"] }, item = { type = "string" } }
oneOf = [
    { properties = { operation = { const = "read" } } },
    { properties = { operation = { const = "clear" } }, required = ["item"] },
]

[[provides.tools]]
name = "whole_demo"
description = "Reads an item."
parameters = { type = "object" }
"#,
    )
    .unwrap();
    std::fs::write(
        package.join("plugin.js"),
        r#"
swage.provide.tool("scoped_demo", () => null);
swage.provide.tool("whole_demo", () => null);
"#,
    )
    .unwrap();

    state.plugins.install(&package, &[], None).await.unwrap();
    state
        .plugins
        .set_enablement("fixture", None, true, None)
        .await
        .unwrap();
    let place = QuestionPlace {
        session_id: session.id,
        topic_id: Some(topic.id),
    };
    let answers = crate::question::SessionAnswers::applying(
        ["scoped_demo", "whole_demo"].map(|name| {
            swage_protocol::client::question::RememberedAnswer {
                subject: tool_question(name),
                remembered_for: RememberedFor::Session {
                    session_id: session.id,
                },
                leaves_out: Vec::new(),
            }
        }),
        &place,
        swage_protocol::client::question::AskingWork::Unread,
    );
    let mut config = codex_turn_config();
    config.runtime.tools.permissions.allow = vec!["*".into()];
    config.runtime.tools.permissions.require_approval = ["scoped_demo", "whole_demo"]
        .map(|name| swage_config::model::RequireApprovalEntry::Simple(name.into()))
        .into();
    let surface = session_tool_surface(
        &state,
        &config,
        "gateway",
        true,
        None,
        Some(topic.id),
        Some(CompletionAttribution {
            session_id: session.id,
            turn_id: None,
        }),
        None,
        &answers,
        None,
    )
    .await;
    assert!(surface.registry.get("scoped_demo").is_none());
    assert!(surface.registry.get("whole_demo").is_some());

    let mut agent_config = swage_config::ResolvedConfig::default();
    agent_config.runtime.tools.permissions = config.runtime.tools.permissions;
    let surface = session_tool_surface(
        &state,
        &agent_config,
        "gateway",
        true,
        None,
        Some(topic.id),
        Some(CompletionAttribution {
            session_id: session.id,
            turn_id: None,
        }),
        None,
        &answers,
        None,
    )
    .await;
    let tool = surface.registry.get("scoped_demo").unwrap();
    let subject = |operation: &str| {
        swage_tool::approval_subject::approval_subject(
            tool.as_ref(),
            &serde_json::json!({"operation": operation}),
        )
    };
    assert!(!answers.cover(&subject("read")));
    assert!(subject("read").covers(&subject("read")));
    assert!(!subject("read").covers(&subject("clear")));
    let dispatcher = swage_tool::dispatch::ToolDispatcher::allow_all([Arc::clone(&tool)]);
    let ctx = swage_tool::context::MockToolContext::new("gateway", session.id.to_string());
    let missing = dispatcher
        .dispatch(
            "scoped_demo",
            serde_json::json!({"operation": "clear"}),
            &ctx,
            "gateway",
        )
        .await
        .expect_err("clear needs an item");
    assert!(
        missing
            .to_string()
            .contains("\"item\" is a required property"),
        "{missing}"
    );
}

/// A turn on a model that takes no tools is offered none, so the context
/// it assembles names none either.
#[tokio::test]
async fn a_model_that_takes_no_tools_is_offered_none() {
    use crate::tool::memory::MEMORY_READ_TOOL;
    use crate::turn::dispatcher::turn_offered_tools;

    let (state, _session_id, _captured) =
        make_state_offering_memory_read(&["*"], &[], None, None).await;
    let agent_config = swage_agent::AgentConfig::new("gateway");
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.allow = vec!["*".into()];
    config.models.default = "local".into();
    config.models.entries.insert(
        "local".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "local".into(),
            model_id: "local-model".into(),
            listed: swage_config::ListedCapabilities {
                supports_tools: Some(false),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let config = crate::test_support::with_mock_provider_entries(config);
    let no_answers = crate::question::SessionAnswers::default();
    let dispatcher = state.active_tool_dispatcher();
    let registry = dispatcher
        .registry()
        .for_agent(&agent_config.agent_id, true);

    let offered = turn_offered_tools(&state, &config, &agent_config, &registry, None, &no_answers);

    assert!(!offered.is_offered(MEMORY_READ_TOOL));
    assert!(offered.names.is_empty());
}

// -----------------------------------------------------------------------

struct ContextCaptureTool {
    captured: Arc<std::sync::Mutex<Option<std::path::PathBuf>>>,
}

#[async_trait::async_trait]
impl crate::tool::Tool for ContextCaptureTool {
    fn name(&self) -> &str {
        "capture_context"
    }
    fn description(&self) -> &str {
        "Captures the working_directory from the tool context"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        *self.captured.lock().unwrap() = Some(ctx.working_directory().to_path_buf());
        Ok(serde_json::json!({"output": "captured"}))
    }
}

#[tokio::test]
async fn process_turn_passes_tool_context_to_tools() {
    let captured = Arc::new(std::sync::Mutex::new(None));
    let capture_tool = Arc::new(ContextCaptureTool {
        captured: Arc::clone(&captured),
    });

    let (storage, session_id) = make_storage_with_session().await;

    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "cc_1".into(),
            name: "capture_context".into(),
            arguments: serde_json::json!({}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let provider = Arc::new(MultiRoundMockProvider::new(vec![round_1, round_2]));

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        provider as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![capture_tool as Arc<dyn crate::tool::Tool>]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("capture"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let working_dir = captured
        .lock()
        .unwrap()
        .take()
        .expect("ToolContext should have been passed during tool execution");

    assert!(
        working_dir.is_absolute(),
        "working_directory should be absolute: {working_dir:?}"
    );
}

#[tokio::test]
async fn process_turn_uses_hot_swapped_runtime_tool_policy_for_next_turn() {
    let _guard = SwageHomeGuard::isolate();
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );

    let mut runtime_config = swage_config::ResolvedConfig::default();
    runtime_config.runtime.tools.permissions.deny = vec!["file_read".to_string()];
    state.replace_runtime(
        runtime_config,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(WorkspaceGatedReadTool) as Arc<dyn crate::tool::Tool>
        ]),
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let request = captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider should receive the new-turn request");
    assert!(
        request.tool_definitions.is_empty(),
        "hot-applied deny policy should hide file_read from the next turn"
    );
}

#[tokio::test]
async fn process_turn_stream_request_includes_registered_tool_definitions() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(WorkingDirReadTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let req = captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider request should be captured");
    assert_eq!(req.tool_definitions.len(), 1);
    assert_eq!(req.tool_definitions[0]["name"], "working_dir_read");
}

#[tokio::test]
async fn process_turn_stream_request_inherits_global_permissions_without_workspace_grants() {
    let chunks = vec![
        StreamChunk::Delta {
            content: "Hello".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (provider, captured_request) = CapturingProvider::new(chunks);
    let (storage, session_id) = make_storage_with_session().await;

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(WorkspaceGatedReadTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("hello"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn ok");

    let req = captured_request
        .lock()
        .unwrap()
        .take()
        .expect("provider request should be captured");
    assert_eq!(req.tool_definitions.len(), 1);
    assert_eq!(req.tool_definitions[0]["name"], "file_read");
}

// -----------------------------------------------------------------------
// ToolContext propagation tests
// -----------------------------------------------------------------------

struct WorkspaceGatedReadTool;

#[async_trait::async_trait]
impl crate::tool::Tool for WorkspaceGatedReadTool {
    fn name(&self) -> &str {
        "file_read"
    }
    fn description(&self) -> &str {
        "Represents a workspace-read tool in agent-facing schema tests"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object", "properties": {} })
    }
    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        Ok(serde_json::json!({}))
    }
}

#[tokio::test]
async fn tool_context_working_directory_is_passed_during_tool_execution() {
    let storage = Arc::new(MockStorage::new());
    let topic = TopicStore::create(
        &*storage,
        NewTopic {
            name: "my-topic".to_string(),
            slug: "my-topic".into(),
        },
    )
    .await
    .expect("create topic");

    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let session_id = session.id;

    ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("thread");

    let round_1 = vec![
        StreamChunk::ToolUse {
            call_id: "ctx-check".into(),
            name: "working_dir_read".into(),
            arguments: serde_json::json!({}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let round_2 = vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];

    let provider = Arc::new(MultiRoundMockProvider::new(vec![round_1, round_2]));

    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        provider as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(WorkingDirReadTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Check context".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let thread_id = threads[0].id;
    let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
    let tool_calls = state
        .storage
        .list_tool_calls_by_turn(turns[0].id)
        .await
        .unwrap();
    assert_eq!(tool_calls.len(), 1);
    // The agent stores the full JSON-serialised tool output.
    let result = tool_calls[0].result.as_deref().unwrap_or("");
    let result_json: serde_json::Value =
        serde_json::from_str(result).expect("tool result should be valid JSON");
    let path_str = result_json["output"]
        .as_str()
        .expect("output field should be a string");
    assert!(
        std::path::Path::new(path_str).is_absolute(),
        "working_directory should be an absolute path, got: {path_str}"
    );
}
