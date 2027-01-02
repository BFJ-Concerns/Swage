use swage_core::{ChatMessage, StorageError, StreamChunk, ToolReplayPart};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewSession, NewThread, NewTurn, TurnState};
use swage_storage::store::{
    AgentDefinitionStore, AgentMessageStore, ContextSnapshotStore, SecretStore, SessionStore,
    SkillActivationStore, TaskDefinitionStore, ThreadStore, TopicStore, TurnStore,
};
use swage_tool::tool::Tool;
use tokio::sync::Mutex;

use super::test_support::{delegation_answer, delegation_bounds_state};
use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingMultiRoundProvider, MockProvider, MockStorage, SwageHomeGuard,
    make_state_with_session, make_state_with_storage, sandboxed_turn_config,
};
use crate::turn::ToolRootSource;
use crate::turn::live_turn::unwatched;
use crate::turn::{TurnInput, process_turn};
use crate::websocket::ServerEvent;

#[tokio::test]
async fn delegated_turn_keeps_its_own_cost() {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.pricing.models.insert(
        "worker".into(),
        swage_config::model::ModelPricing {
            input_price_per_mtok: 1_000_000,
            output_price_per_mtok: 2_000_000,
            ..Default::default()
        },
    );
    let (state, session_id) = crate::test_support::make_state_with_config(vec![], config).await;
    let thread_id = state.storage.list_by_session(session_id).await.unwrap()[0].id;
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id,
            agent_id: "delegate".into(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: Some(Uuid::new_v4()),
        })
        .await
        .unwrap();
    let recorder = delegation_snapshot_recorder_for_state(state.clone(), unwatched(&state));
    recorder
        .record(
            session_id,
            turn.id,
            &serde_json::json!({
                "selection": { "model_id": "worker" }
            }),
        )
        .await
        .unwrap();
    recorder
        .record_event(
            session_id,
            AgentEvent::TurnCompleted {
                turn_id: turn.id,
                incomplete_reason: None,
                incomplete_account: None,
                input_tokens: Some(10),
                output_tokens: Some(3),
                cached_input: Default::default(),
                tool_calls_count: 0,
                structured_output: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        state
            .storage
            .get_turn(turn.id)
            .await
            .unwrap()
            .unwrap()
            .cost_microcents,
        Some(16)
    );
}

#[tokio::test]
async fn delegated_record_integrity_loss_fails_cancelled_child_turn() {
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_storage(vec![], Arc::clone(&storage)).await;
    let thread_id = storage.list_by_session(session_id).await.unwrap()[0].id;
    let child = storage
        .create_turn(NewTurn {
            thread_id,
            agent_id: "delegate".into(),
            state: TurnState::Pending,
            user_input: Some("Run a tool".into()),
            parent_turn_id: Some(Uuid::new_v4()),
        })
        .await
        .unwrap();
    storage
        .update_turn_state(child.id, TurnState::Interrupted)
        .await
        .unwrap();

    delegation_snapshot_recorder_for_state(state.clone(), unwatched(&state))
        .record_event(
            session_id,
            AgentEvent::RecordIntegrityLost {
                turn_id: child.id,
                reason: "cancelled tool call's record could not be settled".into(),
            },
        )
        .await
        .unwrap();

    assert_eq!(
        storage.get_turn(child.id).await.unwrap().unwrap().state,
        TurnState::Failed,
        "delegated record loss must remain visible after cancellation"
    );
}

// -----------------------------------------------------------------------
// Mock tool for the execution loop
// -----------------------------------------------------------------------

struct ShellMockTool;

#[async_trait::async_trait]
impl crate::tool::Tool for ShellMockTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Test shell"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        Ok(serde_json::json!({ "unexpected": "execution" }))
    }
}

struct FileReadMockTool;

#[async_trait::async_trait]
impl crate::tool::Tool for FileReadMockTool {
    fn name(&self) -> &str {
        "file_read"
    }

    fn description(&self) -> &str {
        "Test file read"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        Ok(serde_json::json!({ "unexpected": "execution" }))
    }
}

async fn assert_delegation_fails_before_child_creation(
    state: &AppState,
    root_turn_id: Uuid,
    topic_id: Uuid,
    task_definition_id: Option<&str>,
    request_id: &str,
    expected_error: &str,
    assertion_message: &str,
) {
    assert_delegation_to_fails_before_child_creation(
        state,
        "agent-b",
        root_turn_id,
        topic_id,
        task_definition_id,
        request_id,
        expected_error,
        assertion_message,
    )
    .await;
}

async fn assert_delegation_to_fails_before_child_creation(
    state: &AppState,
    target_agent_id: &str,
    root_turn_id: Uuid,
    topic_id: Uuid,
    task_definition_id: Option<&str>,
    request_id: &str,
    expected_error: &str,
    assertion_message: &str,
) {
    let child_count_before_failure = state
        .storage
        .list_sessions_by_agent_id(target_agent_id)
        .await
        .expect("list child sessions before delegation failure")
        .len();
    let error = match GatewayDelegationHandler::unlimited_for_tests(state.clone())
        .handle_delegation(
            target_agent_id,
            "This must not start",
            task_definition_id,
            None,
            None,
            None,
            None,
            None,
            DispatchContextComposition::default(),
            request_id,
            "gateway",
            root_turn_id,
            topic_id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
    {
        Ok(_) => panic!("delegation must fail before child creation"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains(expected_error),
        "unexpected delegation failure: {error}"
    );
    assert_eq!(
        state
            .storage
            .list_sessions_by_agent_id(target_agent_id)
            .await
            .expect("list child sessions after delegation failure")
            .len(),
        child_count_before_failure,
        "{assertion_message}"
    );
}

/// A delegated child executes without a session of its own, so a build
/// refused because its sandbox cannot be set up is recorded under the
/// sender's session and turn, where a session filter over the trail finds it.
#[tokio::test(flavor = "multi_thread")]
async fn delegated_setup_refusal_is_recorded_under_the_sender_session() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "agent-b".into(),
            topic_id: Some(topic.id),
            display_name: "Agent B".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("register the delegated target");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create sender thread");
    let sender_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: Some("delegate".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create sender turn");
    let swage_home = SwageHomeGuard::new();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    state.fail_next_dispatcher_builds(1);

    let result = GatewayDelegationHandler::unlimited_for_tests(state.clone())
        .handle_delegation(
            "agent-b",
            "This must not start",
            None,
            None,
            None,
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "refused-setup-delegate",
            "gateway",
            sender_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await;
    let error = result
        .err()
        .expect("a delegated build whose sandbox fails is refused");
    assert!(
        error
            .to_string()
            .contains("failed to build delegated sandbox"),
        "{error}"
    );

    let failure = state
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.event_kind == "sandbox_setup_failed")
        .expect("the refused setup is recorded");
    assert_eq!(failure.session_id, Some(session.id));
    assert_eq!(failure.entity_kind, "turn");
    assert_eq!(failure.entity_id, sender_turn.id.to_string());
    assert_eq!(failure.metadata["agent_id"], "agent-b");
}

#[tokio::test(flavor = "multi_thread")]
async fn delegation_admits_only_a_visible_selectable_target_before_reading_its_files() {
    let root = SwageHomeGuard::new();
    // A directory beside the agents that a traversing name would reach. Its
    // configuration is unreadable, so reading it would fail as a config error
    // rather than as admission.
    let outside = root.path().join("general/outside");
    std::fs::create_dir_all(&outside).expect("create outside directory");
    std::fs::write(outside.join("config.toml"), "not valid toml =").expect("write outside config");

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create sender session");
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create sender thread");
    let root_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("Delegate".into()),
            parent_turn_id: None,
        })
        .await
        .expect("create sender turn");
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );

    for (target, refusal) in [
        (
            crate::memory::MEMORY_CURATOR_AGENT_ID,
            "platform's own agent",
        ),
        ("../outside", "is not an agent id"),
        ("unregistered", "no agent definition named 'unregistered'"),
    ] {
        assert_delegation_to_fails_before_child_creation(
            &state,
            target,
            root_turn.id,
            topic.id,
            None,
            &format!("delegate-to-{target}"),
            refusal,
            "a refused target never gets a child session",
        )
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delegate_tool_executes_child_agent_and_resumes_parent_turn() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "outer-task".into(),
            instructions: "Inspect.".into(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow":["*"], "deny":["former-task-group"], "bundles":{}, "require_approval":[]
            })),
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();
    let session = storage
        .create_session_with_dispatch_bounds(
            new_session(topic.id),
            swage_storage::SessionDispatchBounds {
                agent_ids: vec!["upstream".into()],
                task_definition_ids: vec!["outer-task".into()],
                ..Default::default()
            },
        )
        .await
        .expect("create session");
    let session_id = session.id;
    let root_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create root thread");
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "gateway".into(),
            topic_id: Some(topic.id),
            display_name: "Gateway".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": ["delegate", "shell"], "deny": [], "bundles": {}, "require_approval": []
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store dispatching agent definition");
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "upstream".into(),
            topic_id: Some(topic.id),
            display_name: "Upstream".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": ["delegate"], "deny": ["former-upstream-group"], "bundles": {}, "require_approval": []
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store inherited dispatch-bound definition");
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "agent-b".into(),
            topic_id: Some(topic.id),
            display_name: "Agent B".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": ["shell"], "deny": [], "bundles": {}
            })),
            skills: vec!["definition-declared".into()],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store delegated agent definition");
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "strict-review".into(),
            instructions: "Task-defined delegated instruction.".into(),
            model_id: Some("task-review-model".into()),
            tool_permissions: Some(serde_json::json!({
                "allow": ["shell"], "deny": [], "bundles": {}, "require_approval": []
            })),
            output_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["result"],
                "properties": {
                    "result": { "type": "string" }
                }
            })),
            output_max_retries: Some(1),
        })
        .await
        .expect("store delegated agent definition");

    let parent_round = vec![
        StreamChunk::ToolUse {
            call_id: "delegate-1".into(),
            name: "delegate".into(),
            arguments: serde_json::json!({
                "target_agent": "agent-b",
                "task": "Summarise this request",
                "task_definition": "strict-review",
                "skills": ["delegated-specialist"],
                "elements": ["delegated-brief"],
                "variables": {"owner": "delegating parent"},
                "assembly": "delegated-focus",
            }),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let child_marker = Uuid::new_v4().to_string();
    let child_response = format!(r#"{{"result":"{child_marker}"}}"#);
    let child_round = vec![
        StreamChunk::ToolUse {
            call_id: "excluded-shell".into(),
            name: "shell".into(),
            arguments: serde_json::json!({}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let diagnostic_round = |response: String| {
        vec![
            StreamChunk::ProviderResponseWitness(swage_core::ProviderResponseWitness {
                http_status: 200,
                request_id: Some("delegated-diagnostics".into()),
                model: None,
                terminal_event: Some("message_stop".into()),
                stop_reason: Some("end_turn".into()),
                usage: Some(swage_core::TokenUsage::new(9, 2)),
                content_blocks: vec![swage_core::ProviderContentBlockWitness {
                    block_type: "text".into(),
                    count: 1,
                    bytes: response.len() as u64,
                }],
            }),
            StreamChunk::Reasoning {
                content: "delegated diagnostic reasoning".into(),
                details: Some(serde_json::json!({"kind": "summary"})),
            },
            StreamChunk::Delta { content: response },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]
    };
    let child_denied_round = diagnostic_round(child_response.clone());
    let parent_resume_round = vec![
        StreamChunk::Delta {
            content: "Parent resumed after delegation".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let parent_next_round = vec![
        StreamChunk::Delta {
            content: "Parent continued on its next turn".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let child_next_round = vec![
        StreamChunk::Delta {
            content: r#"{"result":"Child continued within its bound"}"#.into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let control_round = diagnostic_round(child_response.clone());

    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![
        parent_round,
        child_round,
        child_denied_round,
        parent_resume_round,
        parent_next_round,
        child_next_round,
        control_round,
    ]);

    let swage_home = tempfile::TempDir::new().expect("temp swage home");
    std::fs::create_dir_all(swage_home.path().join("assemblies"))
        .expect("create assembly directory");
    std::fs::write(
        swage_home.path().join("assemblies/delegated-focus.js"),
        "for (const element of elements) add(element.name === 'delegated-brief' ? element.render() : element);",
    )
    .expect("write delegated assembly");
    std::fs::create_dir_all(swage_home.path().join("elements")).expect("create element directory");
    std::fs::write(
        swage_home.path().join("elements/delegated-brief.md"),
        "Delegated owner: {{owner}}",
    )
    .expect("write delegated briefing");
    let topic_skill_dir = swage_home.path().join("skills/foreground-only");
    std::fs::create_dir_all(&topic_skill_dir).expect("create foreground skill directory");
    std::fs::write(
        topic_skill_dir.join("SKILL.md"),
        "---\ndescription: Foreground only\n---\nUse the parent foreground skill.\n",
    )
    .expect("write foreground skill");
    let declared_skill_dir = swage_home.path().join("skills/definition-declared");
    std::fs::create_dir_all(&declared_skill_dir).expect("create declared skill directory");
    std::fs::write(
        declared_skill_dir.join("SKILL.md"),
        "---\ndescription: Definition-declared behaviour\n---\nUse the definition-declared skill.\n",
    )
    .expect("write declared skill");
    let requested_skill_dir = swage_home.path().join("skills/delegated-specialist");
    std::fs::create_dir_all(&requested_skill_dir)
        .expect("create requested delegated skill directory");
    std::fs::write(
            requested_skill_dir.join("SKILL.md"),
            "---\ndescription: Delegated specialist behaviour\n---\nUse the delegated specialist skill.\n",
        )
        .expect("write requested delegated skill");
    let agent_skill_dir = swage_home
        .path()
        .join("general/agents/agent-b/skills/agent-owned-specialist");
    std::fs::create_dir_all(&agent_skill_dir)
        .expect("create delegated agent-level skill directory");
    std::fs::write(
        agent_skill_dir.join("SKILL.md"),
        "---\ndescription: Agent-owned specialist behaviour\n---\nUse the agent-owned specialist skill.\n",
    )
    .expect("write delegated agent-level skill");
    let _guard = SwageHomeGuard::set_to(swage_home.path());
    storage
        .activate_skill(session_id, "foreground-only")
        .await
        .expect("activate foreground skill");

    let dispatcher = crate::tool::ToolDispatcher::allow_all(vec![
        Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn crate::tool::Tool>,
        Arc::new(ShellMockTool) as Arc<dyn crate::tool::Tool>,
    ]);

    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        crate::test_support::with_mock_provider_entries(swage_config::ResolvedConfig {
            models: swage_config::ModelCatalogConfig {
                default: "task-review-model".into(),
                entries: [(
                    "task-review-model".into(),
                    swage_config::ModelEndpointConfig {
                        provider_id: "test".into(),
                        model_id: "task-review-wire".into(),
                        ..Default::default()
                    },
                )]
                .into_iter()
                .collect(),
                ..Default::default()
            },
            runtime: swage_protocol::client::settings::RuntimeSettings {
                communication: swage_config::CommunicationConfig {
                    context_transfer: swage_config::ContextTransferConfig {
                        mode: swage_config::ContextTransferMode::Explicit,
                        allowed_fields: vec![swage_config::ContextTransferField::User],
                        ..Default::default()
                    },
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        }),
        dispatcher,
        None,
        swage_home.path().to_path_buf(),
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Delegate this".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    assert!(
        events.iter().any(|event| matches!(
            event,
            ServerEvent::DelegationStarted { target_agent_id, parent_turn_id, .. }
            if target_agent_id == "agent-b" && *parent_turn_id != Uuid::nil()
        )),
        "expected DelegationStarted event, got: {events:?}"
    );

    assert!(
        events.iter().any(|event| matches!(
            event,
            ServerEvent::DelegationCompleted { target_agent_id, success, .. }
            if target_agent_id == "agent-b" && *success
        )),
        "expected DelegationCompleted event, got: {events:?}"
    );

    let root_turns = state
        .storage
        .list_turns_by_thread(root_thread.id)
        .await
        .expect("list root turns");
    assert_eq!(root_turns.len(), 1, "expected exactly one root turn");
    let root_turn = &root_turns[0];
    assert_eq!(root_turn.state, TurnState::Completed);
    assert_eq!(
        root_turn.assistant_response.as_deref(),
        Some("Parent resumed after delegation"),
    );

    let child_sessions = state
        .storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list child sessions");
    assert_eq!(child_sessions.len(), 1, "expected one child session");
    assert_eq!(
        child_sessions[0].dispatch_bounds.agent_ids,
        ["upstream", "gateway"],
        "delegated child should persist its complete dispatch-bound lineage"
    );
    assert_eq!(
        child_sessions[0]
            .dispatch_bounds
            .task_definition_id
            .as_deref(),
        Some("strict-review"),
        "delegated child should persist its task definition for later turns"
    );

    let child_threads = state
        .storage
        .list_by_session(child_sessions[0].id)
        .await
        .expect("list child threads");
    assert_eq!(child_threads.len(), 1, "expected one child thread");

    let child_turns = state
        .storage
        .list_turns_by_thread(child_threads[0].id)
        .await
        .expect("list child turns");
    assert_eq!(child_turns.len(), 1, "expected one child turn");
    assert_eq!(child_turns[0].state, TurnState::Completed);
    assert_eq!(child_turns[0].parent_turn_id, Some(root_turn.id));
    assert_eq!(
        child_turns[0].assistant_response.as_deref(),
        Some(child_response.as_str())
    );
    let child_snapshot = state
        .storage
        .get_snapshot(child_turns[0].id)
        .await
        .expect("read child context snapshot")
        .expect("delegated assembly report should be persisted");
    let child_snapshot: serde_json::Value =
        serde_json::from_str(&child_snapshot).expect("child context snapshot should be JSON");
    assert!(
        child_snapshot["elements"].is_array(),
        "delegated assembly report should contain its element decisions"
    );
    assert_eq!(child_snapshot["assembly_name"], "delegated-focus");
    let skills = child_snapshot["elements"]
        .as_array()
        .expect("delegated assembly report should list elements")
        .iter()
        .find(|element| element["name"] == "skills")
        .expect("delegated child report should record its requested skills");
    assert!(
        skills["source"]
            .as_str()
            .is_some_and(|source| source.contains("delegated-specialist")),
        "delegated child report should name the requested skill: {skills}"
    );
    assert!(
        child_snapshot["elements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|element| element["name"] == "delegated-brief")
    );
    assert_eq!(
        child_snapshot["effective_tool_permissions"],
        serde_json::json!({
            "sent": [],
            "allow": [],
            "deny": ["former-upstream-group", "former-task-group"],
            "unmatched_denials": ["former-task-group", "former-upstream-group"],
            "require_approval": [],
        }),
        "the upstream bound must keep shell out even though both immediate sender and child grant it"
    );
    assert!(
        child_snapshot["tool_scope"]["effective_root"].is_string(),
        "a delegated turn's diagnostics must record the root passed to its tools"
    );
    assert_eq!(
        child_snapshot["provider_visible"]["requests"][0]["request"]["provider"],
        serde_json::json!("capturing-multi-round"),
        "the delegated child's provider diagnostic must survive into its stored context record"
    );
    let child_audit = state
        .storage
        .list_audit_events_by_session(child_sessions[0].id)
        .await
        .expect("list child audit events");
    assert!(
        child_audit.iter().any(|event| {
            event.entity_id == crate::experimentation::LOCATION_CONTEXT_ASSEMBLY
                && event.event_kind == "variant_selected"
                && event.metadata["turn_id"] == serde_json::json!(child_turns[0].id)
        }),
        "delegated assembly selection should be recorded against the child turn"
    );
    let child_tool_calls = state
        .storage
        .list_tool_calls_by_turn(child_turns[0].id)
        .await
        .expect("list delegated tool calls");
    assert_eq!(child_tool_calls.len(), 1);
    assert_eq!(child_tool_calls[0].tool, "shell");
    assert_eq!(child_tool_calls[0].status.as_deref(), Some("waiting"));
    assert!(
        child_tool_calls[0]
            .result
            .as_deref()
            .is_some_and(|result| result.contains("tool:shell")),
        "a tool its inherited bounds leave out is refused by name: {child_tool_calls:?}"
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Continue after the foreground delegation".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("parent next turn should complete");

    state
        .storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "strict-review".into(),
            instructions: "Edited task-defined delegated instruction.".into(),
            model_id: Some("task-review-model".into()),
            tool_permissions: Some(serde_json::json!({
                "allow": ["shell"], "deny": [], "bundles": {}, "require_approval": []
            })),
            output_schema: Some(serde_json::json!({
                "type": "object",
                "required": ["result"],
                "properties": { "result": { "type": "string" } }
            })),
            output_max_retries: Some(1),
        })
        .await
        .expect("edit delegated task definition");
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        child_sessions[0].id,
        None,
        "Continue the delegated work".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("child next turn should remain dispatch-bound");

    // A direct turn is the control: it records the same provider diagnostics
    // through the ordinary event path. The delegated child's stored snapshot
    // must preserve each diagnostic kind with the same values.
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        child_sessions[0].id,
        None,
        "Run the diagnostic control".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("undelegated control turn should complete");
    let control_turn = state
        .storage
        .list_turns_by_thread(child_threads[0].id)
        .await
        .expect("list control turns")
        .into_iter()
        .last()
        .expect("control turn");
    let control_snapshot = state
        .storage
        .get_snapshot(control_turn.id)
        .await
        .expect("read control context snapshot")
        .expect("control context snapshot should be persisted");
    let control_snapshot: serde_json::Value =
        serde_json::from_str(&control_snapshot).expect("control snapshot should be JSON");
    assert_eq!(
        control_snapshot["effective_tool_permissions"]["unmatched_denials"],
        serde_json::json!(["former-task-group", "former-upstream-group"]),
        "a continuation must still explain the inherited restrictions"
    );
    let diagnostic_kinds = |snapshot: &serde_json::Value| {
        serde_json::json!({
            "request": snapshot["provider_visible"]["requests"][0]["request"]["provider"],
            "response": snapshot["provider_visible"]["responses"][0]["witness"],
            "reasoning": {
                "content": snapshot["provider_visible"]["reasoning"][0]["content"],
                "details": snapshot["provider_visible"]["reasoning"][0]["details"],
            },
        })
    };
    assert_eq!(
        diagnostic_kinds(&child_snapshot),
        diagnostic_kinds(&control_snapshot),
        "the delegated child record must retain the request, response, and reasoning diagnostics its undelegated twin records"
    );

    let captured_requests = captured_requests.lock().unwrap().clone();
    assert_eq!(
        captured_requests.len(),
        7,
        "expected parent, two child rounds, resumed-parent, parent continuation, child continuation, and direct control requests"
    );
    let delegated_result = captured_requests[3]
        .messages
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .find_map(|part| match part {
            ToolReplayPart::ToolResult {
                call_id, content, ..
            } if call_id == "delegate-1" => Some(content),
            _ => None,
        })
        .expect("resumed parent request should contain the delegated result");
    let framed_payload = delegated_result
        .strip_suffix("\n\n[End of delivered material.]")
        .and_then(|rest| rest.split_once("]\n\n"))
        .filter(|(opening, _)| opening.starts_with("[Delivered material:"))
        .map(|(_, payload)| payload)
        .expect("the delegated result reaches the parent inside the delivered-material frame");
    let delegated_result: serde_json::Value = serde_json::from_str(framed_payload)
        .expect("delegated result payload should be valid JSON");
    assert_eq!(
        delegated_result["structured_output"],
        serde_json::json!({ "result": child_marker.as_str() }),
        "the delegated definition's output contract should produce structured output in the result payload"
    );
    let parent_request_text = captured_requests[0]
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(
        parent_request_text.contains("Use the parent foreground skill."),
        "parent provider request should include the activated foreground skill: {parent_request_text}"
    );
    let child_request_text = captured_requests[1]
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(
        child_request_text.contains("Delegated owner: delegating parent"),
        "delegated provider request should render call-scoped variables: {child_request_text}"
    );
    assert!(
        captured_requests[1]
            .tool_definitions
            .iter()
            .all(|definition| definition["name"] != "shell"),
        "the initial delegated request must not advertise a target-only tool"
    );
    assert!(
        child_request_text.contains("You are an agent running on Swage"),
        "delegated provider request should include platform identity: {child_request_text}"
    );
    assert!(
        child_request_text.contains("Topic: General")
            && child_request_text.contains("No workspace is attached.")
            && child_request_text.contains("Tool paths resolve at")
            && child_request_text.contains("Session started:"),
        "delegated provider request should include the child session's place: {child_request_text}"
    );
    assert!(
        child_request_text.contains("## Skills available in this session")
            && child_request_text
                .contains("agent-owned-specialist — Agent-owned specialist behaviour"),
        "delegated provider request should catalogue the target agent's own skill: {child_request_text}"
    );
    assert!(
        child_request_text.contains("Inherited Background Context"),
        "delegated provider request should include transferred context: {child_request_text}"
    );
    assert!(
        child_request_text.contains("Delegate this"),
        "explicit user context transfer should carry the parent request: {child_request_text}"
    );
    assert!(
        child_request_text.contains("Delegated Task\n\nSummarise this request"),
        "delegated provider request should fence the task separately: {child_request_text}"
    );
    // The task carries the time the child's turn began, as the inherited
    // background does, so a budget that drops the background ahead of the
    // task still leaves the request dated.
    let task = captured_requests[1]
        .messages
        .iter()
        .find(|message| crate::test_support::said(message).contains("Delegated Task"))
        .expect("the delegated task is sent");
    assert!(
        crate::test_support::turn_time_of(task).is_some(),
        "the delegated task carries its turn's time: {task:?}"
    );
    assert!(
        child_request_text.contains("Use the agent-owned specialist skill."),
        "delegated provider request should activate the target agent's own skill instructions: {child_request_text}"
    );
    assert!(
        child_request_text.contains("Use the definition-declared skill."),
        "delegated provider request should include definition-declared skill instructions: {child_request_text}"
    );
    assert!(
        child_request_text.contains("Task-defined delegated instruction."),
        "a genuinely reached child must receive its named task instructions: {child_request_text}"
    );
    assert_eq!(
        captured_requests[1].model.as_deref(),
        Some("task-review-wire"),
        "the delegated child must use the named task's model preference"
    );
    let child_audit = state
        .storage
        .list_audit_events()
        .await
        .expect("list child task audit events");
    assert!(child_audit.iter().any(|event| {
        event.event_kind == "variant_selected"
            && event.entity_id == crate::experimentation::LOCATION_TASK_PROMPT
    }));
    assert!(
        !child_request_text.contains("Use the parent foreground skill."),
        "delegated provider request must not inherit user-activated parent skills: {child_request_text}"
    );
    assert!(
        state
            .storage
            .list_active_skills(child_sessions[0].id)
            .await
            .expect("list child skill activations")
            .iter()
            .all(|activation| activation.skill_name != "definition-declared"),
        "definition declarations must not be persisted as user activations"
    );
    assert!(
        !child_request_text.contains("Parent resumed after delegation"),
        "child provider request must not inherit future parent continuation"
    );
    let resumed_parent_request_text = captured_requests[3]
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(
        !resumed_parent_request_text.contains("Use the agent-owned specialist skill."),
        "the target agent's own skill instructions must not bleed into the resumed parent request"
    );
    let next_parent_request_text = captured_requests[4]
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n\n");
    assert_eq!(
        next_parent_request_text.matches(&child_marker).count(),
        0,
        "wait-mode result marker {child_marker} should not be delivered again on the parent's next turn; request: {next_parent_request_text}"
    );
    assert!(
        captured_requests[5]
            .tool_definitions
            .iter()
            .all(|definition| definition["name"] != "shell"),
        "a subsequent child turn must re-read its metadata and remain bounded"
    );
    let next_child_request_text = captured_requests[5]
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n\n");
    let first = next_child_request_text.rfind("Task-defined delegated instruction.");
    // After the tag that gives the new text, not in the one naming the old.
    let edited = next_child_request_text.find(">\nEdited task-defined delegated instruction.");
    assert!(
        first.is_some() && first < edited,
        "a subsequent child turn is told the edited task definition after what it was first sent: {next_child_request_text}"
    );

    assert_delegation_fails_before_child_creation(
        &state,
        root_turn.id,
        topic.id,
        Some("missing-task"),
        "missing-task-delegate",
        "no task definition 'missing-task' exists",
        "task-definition resolution failure must happen before child creation",
    )
    .await;

    let sender_config_dir = swage_home.path().join("general/agents/gateway");
    std::fs::create_dir_all(&sender_config_dir).expect("create sender config directory");
    std::fs::write(sender_config_dir.join("config.toml"), "not valid toml =")
        .expect("write broken dispatch-bound config");
    assert_delegation_fails_before_child_creation(
        &state,
        root_turn.id,
        topic.id,
        None,
        "missing-lineage-delegate",
        "failed to load dispatch bound",
        "dispatch-bound resolution failure must prevent child execution",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_child_snapshot_records_exact_non_empty_effective_tool_grant() {
    let _swage_home = SwageHomeGuard::isolate();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    // This fixture needs an authored restrictive parent; `gateway` always
    // resolves to its shipped definition and intentionally ignores stored rows.
    let session = storage
        .create_session(NewSession {
            agent_id: "agent-a".into(),
            ..new_session(topic.id)
        })
        .await
        .expect("create session");
    ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "agent-a".into(),
        },
    )
    .await
    .expect("create root thread");
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "agent-a".into(),
            topic_id: Some(topic.id),
            display_name: "Agent A".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": ["delegate", "file_read"], "deny": ["file_read", "former-parent-group"], "bundles": {},
                "require_approval": []
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store dispatching agent definition");
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "agent-b".into(),
            topic_id: Some(topic.id),
            display_name: "Agent B".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": ["shell", "file_read"], "deny": [], "bundles": {},
                "require_approval": []
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store delegated agent definition");

    let (provider, _captured_requests) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "delegate-1".into(),
                name: "delegate".into(),
                arguments: serde_json::json!({
                    "target_agent": "agent-b",
                    "task": "Read safely",
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "child complete".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "parent resumed".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let dispatcher = crate::tool::ToolDispatcher::allow_all(vec![
        Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn crate::tool::Tool>,
        Arc::new(ShellMockTool) as Arc<dyn crate::tool::Tool>,
        Arc::new(FileReadMockTool) as Arc<dyn crate::tool::Tool>,
    ]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        dispatcher,
        None,
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        TurnInput::from("Delegate this"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("turn should complete");

    let child_session = state
        .storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list child sessions")
        .into_iter()
        .next()
        .expect("delegated child session");
    let child_thread = state
        .storage
        .list_by_session(child_session.id)
        .await
        .expect("list child threads")
        .into_iter()
        .next()
        .expect("delegated child thread");
    let child_turn = state
        .storage
        .list_turns_by_thread(child_thread.id)
        .await
        .expect("list child turns")
        .into_iter()
        .next()
        .expect("delegated child turn");
    let snapshot = state
        .storage
        .get_snapshot(child_turn.id)
        .await
        .expect("read child snapshot")
        .expect("delegated child snapshot");
    let snapshot: serde_json::Value =
        serde_json::from_str(&snapshot).expect("child snapshot should be JSON");
    assert_eq!(
        snapshot["effective_tool_permissions"],
        serde_json::json!({
            "sent": [],
            "allow": [],
            "deny": ["file_read", "former-parent-group"],
            "unmatched_denials": ["former-parent-group"],
            "require_approval": [],
        }),
        "the audit record must carry the exact permissions used to build the dispatcher"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_snapshot_loss_records_degradation_and_double_failure_escalates() {
    let storage = Arc::new(MockStorage::new());
    storage.fail_snapshot_writes();
    let recorder = delegation_snapshot_recorder(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>
    );
    let turn_id = Uuid::new_v4();

    recorder
        .record(Uuid::new_v4(), turn_id, &serde_json::json!({}))
        .await
        .expect("a recorded reconstructive gap should allow the turn to continue");
    let db = storage.db.lock().await;
    assert!(db.audit_events.iter().any(|event| {
        event.entity_id == turn_id.to_string()
            && event.event_kind == "turn_record_degraded"
            && event.metadata["record"] == "delegated_context_snapshot"
    }));
    drop(db);

    let broken_storage = Arc::new(MockStorage::new());
    broken_storage.fail_snapshot_writes();
    broken_storage.fail_audit_writes();
    let child_turn = broken_storage
        .create_turn(NewTurn {
            thread_id: Uuid::new_v4(),
            agent_id: "agent-b".to_string(),
            state: TurnState::Pending,
            user_input: Some("delegated work".to_string()),
            parent_turn_id: Some(Uuid::new_v4()),
        })
        .await
        .expect("create delegated child turn");
    let recorder = delegation_snapshot_recorder(
        Arc::clone(&broken_storage) as Arc<dyn swage_storage::store::Storage>
    );
    let error = recorder
        .record(Uuid::new_v4(), child_turn.id, &serde_json::json!({}))
        .await
        .expect_err("losing both the snapshot and its degradation record must fail loudly");
    assert!(error.to_string().contains("loss could not be recorded"));
    assert_eq!(
        broken_storage
            .get_turn(child_turn.id)
            .await
            .expect("read delegated child turn")
            .expect("delegated child turn should remain stored")
            .state,
        TurnState::Failed,
        "an unrecorded reconstructive gap must force the delegated child turn to fail"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_call_tool_bound_survives_delegation_and_child_continuation() {
    let _swage_home = SwageHomeGuard::isolate();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    let session = storage
        .create_session_with_dispatch_bounds(
            NewSession {
                agent_id: "agent-a".into(),
                ..new_session(topic.id)
            },
            swage_storage::SessionDispatchBounds {
                tools: Some(vec!["delegate".into()]),
                ..Default::default()
            },
        )
        .await
        .expect("create workflow worker session");
    let root_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "agent-a".into(),
        },
    )
    .await
    .expect("create workflow worker thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: root_thread.id,
            agent_id: "agent-a".into(),
            state: TurnState::Processing,
            user_input: Some("delegate within the workflow call bound".into()),
            parent_turn_id: None,
        })
        .await
        .expect("create workflow worker turn");
    for agent_id in ["agent-a", "agent-b"] {
        storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                light_work: false,
                id: agent_id.into(),
                topic_id: Some(topic.id),
                display_name: agent_id.into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: Some(serde_json::json!({
                    "allow": ["delegate", "shell"], "deny": [], "bundles": {},
                    "require_approval": []
                })),
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .expect("store broad agent definition");
    }
    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "delegated child complete".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "delegated child continued".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>,
            Arc::new(ShellMockTool) as Arc<dyn Tool>,
        ]),
        None,
    );

    let outcome = GatewayDelegationHandler::unlimited_for_tests(state.clone())
        .handle_delegation(
            "agent-b",
            "complete the delegated work",
            None,
            None,
            None,
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "workflow-bounded-delegate",
            "agent-a",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("workflow-bounded delegation should complete");
    assert!(matches!(outcome, DelegationOutcome::Completed(_)));

    let child_session = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list delegated sessions")
        .into_iter()
        .next()
        .expect("delegated child session");
    assert_eq!(
        child_session.dispatch_bounds.tools,
        Some(vec!["delegate".into()]),
        "the delegated session must persist its caller's workflow tool bound"
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        child_session.id,
        None,
        TurnInput::from("continue the delegated work"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("delegated child continuation should complete");

    let captured_requests = captured_requests.lock().unwrap();
    assert_eq!(captured_requests.len(), 2);
    for request in captured_requests.iter() {
        assert!(
            request
                .tool_definitions
                .iter()
                .any(|definition| definition["name"] == "delegate"),
            "the workflow call's delegated child should retain delegate"
        );
        assert!(
            request
                .tool_definitions
                .iter()
                .all(|definition| definition["name"] != "shell"),
            "the broad sender and target definitions must not restore shell"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_skill_selection_is_carried_by_the_composition_once() {
    let swage_home = tempfile::TempDir::new().expect("temp swage home");
    for skill in ["validated-skill", "composition-skill"] {
        let skill_dir = swage_home.path().join("skills").join(skill);
        std::fs::create_dir_all(&skill_dir).expect("create delegated skill directory");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\ndescription: {skill}\n---\nUse {skill}.\n"),
        )
        .expect("write delegated skill");
    }
    let _guard = SwageHomeGuard::set_to(swage_home.path());
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("parent session");
    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .expect("parent thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("delegate with a selected skill".into()),
            parent_turn_id: None,
        })
        .await
        .expect("parent turn");
    storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "agent-b".into(),
            topic_id: Some(topic.id),
            display_name: "Agent B".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: None,
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("target agent definition");
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![
            StreamChunk::Delta {
                content: "delegated".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );

    let outcome = GatewayDelegationHandler::unlimited_for_tests(state)
        .handle_delegation(
            "agent-b",
            "carry the composition",
            None,
            None,
            None,
            None,
            Some(vec!["validated-skill".into()]),
            None,
            DispatchContextComposition {
                skills: Some(vec!["composition-skill".into()]),
                ..Default::default()
            },
            "composition-skill-owner",
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Detach,
            false,
        )
        .await
        .expect("detached delegation should start");
    let detached = match outcome {
        DelegationOutcome::Detached(detached) => detached,
        DelegationOutcome::Completed(_) => panic!("expected detached delegation"),
    };
    let message = storage
        .get_agent_message(detached.delegate_message_id)
        .await
        .expect("delegate message query")
        .expect("durable delegate message");
    assert_eq!(
        message.payload["skills"],
        serde_json::json!(["composition-skill"]),
        "the composition must remain the sole delegate-payload carrier"
    );
}

#[tokio::test]
async fn delegation_rejects_missing_sender_turn_lineage() {
    let (state, _) = make_state_with_session(vec![]).await;
    let handler = GatewayDelegationHandler::unlimited_for_tests(state);
    let missing_turn_id = Uuid::new_v4();

    let error = handler
        .active_workspace_attachment_for_turn(missing_turn_id)
        .await
        .expect_err("a missing sender turn must not look like an unattached workspace");

    assert!(matches!(
        error,
        AgentError::StorageFailed(StorageError::NotFound { entity, id })
            if entity == "turn" && id == missing_turn_id.to_string()
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_assembly_applies_call_scoped_composition_over_live_state() {
    let swage_home = tempfile::TempDir::new().expect("temp swage home");
    std::fs::create_dir_all(swage_home.path().join("assemblies"))
        .expect("create assembly directory");
    std::fs::write(
        swage_home.path().join("assemblies/briefing.js"),
        "add(elements.find(element => element.name === 'current-work').render());",
    )
    .expect("write assembly");
    let _guard = SwageHomeGuard::set_to(swage_home.path());

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    // The shared briefing element lives at the global root.
    let topic = storage.general_scope().await.expect("general scope");
    let element_path = swage_home.path().join("elements/current-work.md");
    std::fs::create_dir_all(element_path.parent().unwrap()).expect("create element directory");
    std::fs::write(&element_path, "Task: {{task}}; owner: {{owner}}")
        .expect("write shared briefing");
    std::fs::write(
        element_path.parent().unwrap().join("unrequested.md"),
        "This briefing must not be composed",
    )
    .expect("write unrequested briefing");
    let session = storage
        .create_session(NewSession {
            agent_id: "delegate".into(),
            ..new_session(topic.id)
        })
        .await
        .expect("create delegated session");
    swage_storage::SessionVariableStore::set_session_variable(
        storage.as_ref(),
        session.id,
        "task",
        "inspect delegated context",
    )
    .await
    .expect("save delegated session value");

    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.context.assembly = "default".into();
    config.instructions = "Task: {{task}}; owner: {{owner}}".into();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        config.clone(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        swage_home.path().to_path_buf(),
    );
    let host_context =
        swage_tool::context::MockToolContext::new("delegate", session.id.to_string());
    let (tool_event_tx, _tool_event_rx) = mpsc::unbounded_channel();
    let tool_context = crate::tool_executor::GatewayToolContext::new(
        &host_context,
        tool_event_tx,
        state.storage.clone(),
    )
    .with_app_state(Some(state.clone()));
    let session_value_dispatcher = crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
        crate::tool::session_variable::SessionVariableTool,
    )
        as Arc<dyn crate::tool::Tool>]);
    let (context_event_tx, _context_event_rx) = mpsc::unbounded_channel();
    let assembler = crate::turn::delegation::delegated_context_assembler(
        state,
        topic,
        config,
        "delegate".into(),
        ResolvedToolRoot {
            path: "/workspace".into(),
            source: ToolRootSource::AttachedWorkspace,
        },
        context_event_tx,
        swage_protocol::client::context::EffectiveToolPermissions {
            sent: None,
            without_effect: vec![],
            unmatched_denials: vec![],
            allow: vec![],
            deny: vec![],
            require_approval: vec![],
        },
        DispatchContextComposition {
            elements: Some(vec!["current-work".into()]),
            variables: Some(std::collections::BTreeMap::from([(
                "owner".into(),
                "dispatch owner".into(),
            )])),
            assembly: Some("briefing".into()),
            skills: None,
        },
        session_value_dispatcher.offered(),
        None,
        None,
        crate::work_behind::Behind::NOTHING,
        None,
    );

    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Pending,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let output = assembler
        .assemble(&session, turn.id, vec![], &CancellationToken::new(), None)
        .await
        .expect("assemble delegated context");
    let context = output
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        context.contains("Task: inspect delegated context; owner: dispatch owner"),
        "delegated assembly should combine session and call-scoped values: {context}"
    );
    assert!(
        output.report["elements"]
            .as_array()
            .unwrap()
            .iter()
            .any(|element| element["name"] == "current-work"),
        "the delegated assembly report should identify the named briefing"
    );
    assert_eq!(output.report["assembly_name"], "briefing");
    assert!(
        output.report["elements"]
            .as_array()
            .unwrap()
            .iter()
            .all(|element| element["name"] != "unrequested"),
        "only requested named briefings should reach the child assembly report"
    );

    std::fs::write(&element_path, "Updated task: {{task}}; owner: {{owner}}")
        .expect("edit topic briefing");
    session_value_dispatcher
        .dispatch(
            "session_values",
            serde_json::json!({
                "action": "set",
                "name": "task",
                "value": "verify current state"
            }),
            &tool_context,
            "delegate",
        )
        .await
        .expect("update delegated session value through the session_values tool");
    let recomposed = assembler
        .assemble(&session, turn.id, vec![], &CancellationToken::new(), None)
        .await
        .expect("reassemble delegated context");
    let recomposed_context = recomposed
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        recomposed_context.contains("Updated task: verify current state; owner: dispatch owner"),
        "a later dispatch should re-read the file and current values: {recomposed_context}"
    );
    assert!(!recomposed_context.contains("inspect delegated context"));
}

/// A tool that returns a screenshot held in memory.
struct ScreenshotTool;

#[async_trait::async_trait]
impl Tool for ScreenshotTool {
    fn name(&self) -> &str {
        "screenshot"
    }
    fn description(&self) -> &str {
        "Take a screenshot"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }
    async fn execute(
        &self,
        _arguments: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        use base64::Engine as _;
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03".to_vec();
        png.extend([0; 8]);
        Ok(serde_json::json!({"images": [{
            "data": base64::engine::general_purpose::STANDARD.encode(png),
        }]}))
    }
}

/// An image a delegated child's tool saved is shown to the model again when
/// a person carries on the child's conversation: the child's session records
/// where its tool output was saved, made before the session existed, and the
/// later turn reads the copy from there. Without that record the later turn
/// reads only its own directory, and the saved copy, which the request names
/// at a path outside it, is never loaded.
#[tokio::test(flavor = "multi_thread")]
async fn a_delegated_childs_saved_image_reaches_a_later_turn_in_its_conversation() {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("sibling")).unwrap();
    let root_with_parent = root.path().join("sibling/../swage-data");
    std::fs::create_dir(&root_with_parent).unwrap();
    let _swage_home = SwageHomeGuard::set_to(&root_with_parent);
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    let session = storage
        .create_session(NewSession {
            agent_id: "agent-a".into(),
            ..new_session(topic.id)
        })
        .await
        .expect("create sender session");
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "agent-a".into(),
        },
    )
    .await
    .expect("create sender thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "agent-a".into(),
            state: TurnState::Processing,
            user_input: Some("delegate a screenshot".into()),
            parent_turn_id: None,
        })
        .await
        .expect("create sender turn");
    for agent_id in ["agent-a", "agent-b"] {
        storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                light_work: false,
                id: agent_id.into(),
                topic_id: Some(topic.id),
                display_name: agent_id.into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: Some(serde_json::json!({
                    "allow": ["delegate", "screenshot"], "deny": [], "bundles": {},
                    "require_approval": []
                })),
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .expect("store agent definition");
    }
    let answer = |text: &str| {
        vec![
            StreamChunk::Delta {
                content: text.into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]
    };
    let (provider, captured_requests) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "c1".into(),
                name: "screenshot".into(),
                arguments: serde_json::json!({}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        answer("child complete"),
        answer("child continued"),
        answer("child continued again"),
        answer("child continued without its recorded directory"),
        answer("second child complete"),
    ]);
    let mut config = swage_config::ResolvedConfig::default();
    config.providers.entries.insert(
        "openai".into(),
        swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::OpenAi,
            ..Default::default()
        },
    );
    config.models.default = "gpt".into();
    config.models.entries.insert(
        "gpt".into(),
        swage_config::ModelEndpointConfig {
            provider_id: "openai".into(),
            model_id: "gpt-4o".into(),
            ..Default::default()
        },
    );
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>,
            Arc::new(ScreenshotTool) as Arc<dyn Tool>,
        ]),
        None,
        swage_config::effective_root_path(),
    );

    let delegate = |call_id: &'static str| {
        let handler = GatewayDelegationHandler::unlimited_for_tests(state.clone());
        async move {
            let outcome = handler
                .handle_delegation(
                    "agent-b",
                    "take a screenshot",
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    DispatchContextComposition::default(),
                    call_id,
                    "agent-a",
                    parent_turn.id,
                    topic.id,
                    CancellationToken::new(),
                    DelegateCompletionMode::Wait,
                    false,
                )
                .await
                .expect("delegation should complete");
            assert!(matches!(outcome, DelegationOutcome::Completed(_)));
        }
    };
    delegate("screenshot-delegate").await;
    let child_session = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list delegated sessions")
        .into_iter()
        .next()
        .expect("delegated child session");

    let carry_on = |state: AppState, session_id| async move {
        let (tx, _rx) = mpsc::unbounded_channel();
        process_turn(
            &state,
            session_id,
            None,
            TurnInput::from("carry on"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
        .expect("the child's conversation carries on");
    };
    let replayed_image = |request: &swage_core::CompletionRequest| {
        request
            .messages
            .iter()
            .flat_map(ChatMessage::result_images)
            .next()
            .cloned()
            .expect("the later request replays the saved image")
    };

    carry_on(state.clone(), child_session.id).await;
    let image = replayed_image(&captured_requests.lock().unwrap()[2]);
    assert!(
        image.path.starts_with(root_with_parent.to_str().unwrap()),
        "{}",
        image.path
    );
    // Under the call's id and its record.
    assert!(
        image.path.ends_with("/image-0.png") && image.path.contains("/c1/"),
        "{}",
        image.path
    );
    assert!(
        image.data.is_some(),
        "the image the child's tool saved is sent with its bytes"
    );

    let original_directory = child_session.metadata.as_ref().unwrap()
        [crate::turn::TOOL_OUTPUT_DIRECTORY_METADATA_KEY]
        .clone();
    let mut alternate_state = state.clone();
    alternate_state.config_root = root_with_parent.canonicalize().unwrap();
    carry_on(alternate_state, child_session.id).await;
    let alternate = replayed_image(&captured_requests.lock().unwrap()[3]);
    assert_eq!(alternate.path, image.path);
    assert_eq!(alternate.data, image.data);

    storage
        .set_session_metadata_key(
            child_session.id,
            crate::turn::TOOL_OUTPUT_DIRECTORY_METADATA_KEY,
            serde_json::Value::Null,
        )
        .await
        .expect("forget the child's recorded directory");
    carry_on(state.clone(), child_session.id).await;
    let unrecorded = replayed_image(&captured_requests.lock().unwrap()[4]);
    assert_eq!(unrecorded.path, image.path);
    assert!(
        unrecorded.data.is_none(),
        "a path outside the turn's own tool output is never loaded"
    );
    delegate("sibling-delegate").await;
    let sibling = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .unwrap()
        .into_iter()
        .find(|session| session.id != child_session.id)
        .unwrap();
    let sibling_directory =
        &sibling.metadata.as_ref().unwrap()[crate::turn::TOOL_OUTPUT_DIRECTORY_METADATA_KEY];
    assert!(sibling_directory.is_string());
    assert_ne!(sibling_directory, &original_directory);
}

/// A delegated child is told, as an agent in a conversation is, which tools
/// its own definition names that it was not given.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_delegated_child_is_told_which_named_tools_it_was_not_given() {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.allow = vec!["delegate".into()];
    let fixture = delegation_bounds_state(vec![delegation_answer()], config).await;
    fixture
        .storage
        .upsert_agent_definition(swage_storage::NewAgentDefinition {
            light_work: false,
            id: "a".into(),
            topic_id: Some(fixture.topic),
            display_name: "a".into(),
            description: String::new(),
            instructions: String::new(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": ["delegate", "channel"], "deny": [], "bundles": {}
            })),
            skills: vec![],
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .unwrap();

    GatewayDelegationHandler::unlimited_for_tests(fixture.state.clone())
        .handle_delegation(
            "a",
            "Report the open channels",
            None,
            None,
            None,
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "first",
            "root",
            fixture.parent_turn,
            fixture.topic,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("the child runs");

    let requests = fixture.captured.lock().unwrap();
    let context = crate::test_support::system_text(&requests[0]);
    assert!(
        context.contains("- `channel`: not granted by the installation's"),
        "{context}"
    );
}

/// A child of `root` that is part way through its answer to `task`, which
/// `delegating` waits for.
struct ChildAtWork {
    storage: Arc<swage_storage::SqliteStorage>,
    state: AppState,
    stop: CancellationToken,
    delegating: futures::future::BoxFuture<'static, Result<DelegationOutcome, AgentError>>,
    turn_id: Uuid,
    events: tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
    /// What its model was sent first, as recorded.
    sent: String,
}

async fn child_at_work(task: &'static str) -> ChildAtWork {
    let fixture = delegation_bounds_state(vec![], swage_config::ResolvedConfig::default()).await;
    let state = AppState::for_test(
        fixture.storage.clone(),
        fixture.storage.clone(),
        crate::test_support::half_written_turn("shell"),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(ShellMockTool) as Arc<dyn Tool>]),
        None,
    );
    for id in ["root", "reader"] {
        fixture
            .storage
            .upsert_agent_definition(swage_storage::NewAgentDefinition {
                light_work: false,
                id: id.into(),
                topic_id: Some(fixture.topic),
                display_name: id.into(),
                description: String::new(),
                instructions: String::new(),
                model_id: None,
                tool_permissions: Some(serde_json::json!({
                    "allow": ["delegate", "shell"], "deny": [], "bundles": {},
                    "require_approval": []
                })),
                skills: vec![],
                output_schema: None,
                output_max_retries: None,
            })
            .await
            .unwrap();
    }
    let stop = CancellationToken::new();
    let mut delegating = Box::pin({
        let (handler, stop) = (
            GatewayDelegationHandler::unlimited_for_tests(state.clone()),
            stop.clone(),
        );
        async move {
            handler
                .handle_delegation(
                    "reader",
                    task,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    DispatchContextComposition::default(),
                    "delegate-1",
                    "root",
                    fixture.parent_turn,
                    fixture.topic,
                    stop,
                    DelegateCompletionMode::Wait,
                    false,
                )
                .await
        }
    });
    let at_work = async {
        let child = crate::test_support::observe_until(async || {
            let children = fixture.storage.list_sessions_by_agent_id("reader").await;
            children.unwrap().first().map(|session| session.id)
        })
        .await
        .expect("the child has a conversation");

        let (turn_id, events) = crate::test_support::open_half_written_turn(&state, child).await;
        let sent = crate::test_support::observe_until(async || {
            let report = fixture.storage.get_snapshot(turn_id).await.unwrap()?;
            let report: serde_json::Value = serde_json::from_str(&report).unwrap();
            let request = report["provider_visible"]["requests"].get(0)?;
            Some(request["request"].to_string())
        })
        .await
        .expect("what the child's model was sent is recorded while it answers");
        (turn_id, events, sent)
    };
    let (turn_id, events, sent) = tokio::select! {
        _ = &mut delegating => unreachable!("the child is not told to stop"),
        at_work = at_work => at_work,
    };
    ChildAtWork {
        storage: fixture.storage.clone(),
        state: state.clone(),
        stop,
        delegating,
        turn_id,
        events,
        sent,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delegated_child_at_work_can_be_watched_and_its_requests_read() {
    let _swage_home = SwageHomeGuard::isolate();
    let ChildAtWork {
        storage,
        state,
        stop,
        delegating,
        turn_id,
        mut events,
        sent,
    } = child_at_work("Sort the entries.").await;
    assert!(sent.contains("Sort the entries."), "{sent}");
    stop.cancel();
    let _ = delegating.await;
    // What it wrote is recorded, and the view hears the end of it once.
    let ended = crate::test_support::observe_until(async || {
        std::iter::from_fn(|| events.try_recv().ok()).find_map(|event| match event {
            ServerEvent::Cancelled { turn_id } => Some(turn_id),
            _ => None,
        })
    })
    .await;
    assert_eq!(ended, Some(turn_id));
    assert!(
        crate::test_support::observe_until(async || {
            (!state
                .turn_event_deliveries
                .lock()
                .await
                .contains_key(&turn_id))
            .then_some(())
        })
        .await
        .is_some(),
        "nothing more is kept of a child that has ended"
    );
    state.record_writes.close();
    state.record_writes.wait().await;
    let unfinished = storage.unfinished_snapshots().await.unwrap();
    assert!(unfinished.is_empty(), "its report has had its last write");
}

/// The tool call that waits for the child goes away, or Swage does, before or
/// after any write the child still makes from its Stop on.
#[tokio::test(flavor = "multi_thread")]
async fn a_childs_report_is_finished_though_its_waiting_parent_goes_before_the_last_write() {
    const SAVED: &str = "token-saved-before-the-stop";
    const LATE: &str = "token-given-as-the-wait-ended";
    let _swage_home = SwageHomeGuard::isolate();
    let directory = tempfile::tempdir().unwrap();
    let mut last_write_waited = false;
    for writes in 0.. {
        let ChildAtWork {
            storage,
            state,
            stop,
            mut delegating,
            turn_id,
            events: _events,
            sent,
        } = child_at_work("Sort token-saved-before-the-stop, token-given-as-the-wait-ended.").await;
        assert!(sent.contains(SAVED) && sent.contains(LATE), "{sent}");
        crate::test_support::save_login(&state, SAVED).await;

        let mut held = crate::test_support::HeldStore::hold(&storage).await;
        stop.cancel();
        let finished = held.let_through(writes, &mut delegating).await;
        // A crash here would leave the store as it is now. The copy is next
        // to have the connection, before what the child still has to write.
        let path = directory.path().join(format!("{writes}.db"));
        let copy = path.to_str().unwrap().to_owned();
        let mut crashed =
            Box::pin(storage.with_conn(|conn| conn.execute("VACUUM INTO ?1", [copy])));
        assert!(futures::poll!(&mut crashed).is_pending());
        storage.registered_secret_values().keep_given(LATE);
        drop(delegating);
        drop(held);
        crashed.await.unwrap();
        state.record_writes.close();
        state.record_writes.wait().await;
        assert!(storage.unfinished_snapshots().await.unwrap().is_empty());
        let left = storage.get_snapshot(turn_id).await.unwrap().unwrap();
        assert!(!left.contains(SAVED));

        let crashed = swage_storage::SqliteStorage::open(&path).unwrap();
        let marked = crashed.unfinished_snapshots().await.unwrap() == [turn_id];
        let ended = crashed.get_turn(turn_id).await.unwrap().unwrap().state;
        let held = crashed.get_snapshot(turn_id).await.unwrap().unwrap();
        assert!(
            marked || !held.contains(SAVED),
            "stopped after {writes} writes"
        );
        assert!(
            !marked || !left.contains(LATE),
            "left after {writes} writes"
        );
        last_write_waited |= marked && ended.is_terminal();
        drop(crashed);

        let next = crate::test_support::Started::on(&path)
            .await
            .settled()
            .await;
        let ended = next.get_turn(turn_id).await.unwrap().unwrap().state;
        assert!(ended.is_terminal());
        let stored = next.get_snapshot(turn_id).await.unwrap().unwrap();
        assert!(!stored.contains(SAVED));
        assert!(stored.contains("[REDACTED_SECRET]"));
        if finished {
            break;
        }
    }
    assert!(last_write_waited);
}
