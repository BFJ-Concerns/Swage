use swage_core::{ChatMessage, StreamChunk};
use swage_protocol::client::question::{LocationAccess, RememberedFor};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewSession, NewThread, NewTurn, NewWorkspaceAttachment, TurnState};
use swage_storage::store::{
    AgentMessageStore, ApprovalStore, AuditStore, SessionStore, TaskDefinitionStore, ThreadStore,
    ToolCallStore, TopicStore, TurnStore, WorkspaceAttachmentStore,
};
use swage_tool::tool::Tool;

use super::test_support::{DelegatedMarkerWriteTool, init_test_git_repository};
use super::*;

use crate::test_support::{
    CapturingMultiRoundProvider, MockStorage, MultiRoundMockProvider, SandboxedFileTool,
    register_test_agent, sandboxed_turn_config,
};
use crate::turn::test_support::{location_question, remember_for_test};

#[test]
fn delegate_worktree_identity_is_stable_per_tool_call() {
    let sender_turn_id = Uuid::new_v4();
    assert_eq!(
        delegate_worktree_owner(sender_turn_id, "delegate-call-17"),
        delegate_worktree_owner(sender_turn_id, "delegate-call-17")
    );
    assert_ne!(
        delegate_worktree_owner(sender_turn_id, "delegate-call-17"),
        delegate_worktree_owner(sender_turn_id, "delegate-call-18")
    );
    assert_ne!(
        delegate_worktree_owner(sender_turn_id, "delegate-call-17"),
        delegate_worktree_owner(Uuid::new_v4(), "delegate-call-17")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_read_only_location_approval_allows_read_and_refuses_write() {
    check_read_only_placement(vec![
        Arc::new(SandboxedFileTool::new("file_read")),
        Arc::new(SandboxedFileTool::new("file_write")),
    ])
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_native_files_observe_read_only_placement() {
    check_read_only_placement(vec![
        Arc::new(crate::tool::file_read::FileReadTool {
            max_output_bytes: 1000,
        }),
        Arc::new(crate::tool::file_write::FileWriteTool),
    ])
    .await;
}

async fn check_read_only_placement(tools: Vec<Arc<dyn Tool>>) {
    let fixture = tempfile::tempdir().expect("placement fixture");
    let attachment = fixture.path().join("read-only");
    std::fs::create_dir(&attachment).expect("read-only attachment");
    std::fs::write(attachment.join("readable.txt"), "delegated readable proof")
        .expect("readable fixture");
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    register_test_agent(storage.as_ref(), "agent-b").await;
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let root_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create root thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: root_thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: Some("start delegated read-only work".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create parent turn");
    let provider = MultiRoundMockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "delegated-read".into(),
                name: "file_read".into(),
                arguments: serde_json::json!({"path": "readable.txt"}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::ToolUse {
                call_id: "delegated-write".into(),
                name: "file_write".into(),
                arguments: serde_json::json!({
                    "path": "blocked.txt",
                    "content": "must not be written",
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "read succeeded and write was refused".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(tools),
        None,
        fixture.path().join("swage-home"),
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"))
    .with_test_sandbox();
    remember_for_test(
        &state,
        location_question(&attachment, LocationAccess::Read),
        // The fixture's session has no topic, so no answer is kept for one.
        RememberedFor::Everywhere,
    )
    .await;

    let outcome = GatewayDelegationHandler::unlimited_for_tests(state.clone())
        .handle_delegation(
            "agent-b",
            "Exercise read-only placement",
            None,
            None,
            Some(attachment.to_string_lossy().into_owned()),
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "read-only-placement-delegate",
            None,
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("read-only delegation should complete");
    assert!(matches!(outcome, DelegationOutcome::Completed(_)));

    let child_session = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list child sessions")
        .into_iter()
        .next()
        .expect("delegated child session");
    let child_thread = storage
        .list_by_session(child_session.id)
        .await
        .expect("list child threads")
        .into_iter()
        .next()
        .expect("delegated child thread");
    let child_turn = storage
        .list_turns_by_thread(child_thread.id)
        .await
        .expect("list child turns")
        .into_iter()
        .next()
        .expect("delegated child turn");
    let calls = storage
        .list_tool_calls_by_turn(child_turn.id)
        .await
        .expect("list delegated tool calls");
    assert_eq!(
        calls.len(),
        2,
        "read and write calls should both be audited"
    );
    assert_eq!(calls[0].tool, "file_read");
    assert_eq!(calls[0].status.as_deref(), Some("success"));
    assert!(
        calls[0]
            .result
            .as_deref()
            .is_some_and(|result| result.contains("delegated readable proof")),
        "read should succeed inside the delegated attachment: {calls:?}"
    );
    assert_eq!(calls[1].tool, "file_write");
    assert_eq!(calls[1].status.as_deref(), Some("error"));
    assert!(
        !attachment.join("blocked.txt").exists(),
        "delegated read-only placement must reject the write"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn task_scoped_delegate_keeps_its_permission_bound_when_delegating_again() {
    let fixture = tempfile::tempdir().expect("delegation fixture");
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    register_test_agent(storage.as_ref(), "agent-b").await;
    register_test_agent(storage.as_ref(), "agent-c").await;
    storage
        .upsert_task_definition(swage_storage::NewTaskDefinition {
            id: "delegation-only".into(),
            instructions: "Delegate the requested unit of work.".into(),
            model_id: None,
            tool_permissions: Some(serde_json::json!({
                "allow": ["delegate"], "deny": [], "bundles": {}, "require_approval": []
            })),
            output_schema: None,
            output_max_retries: None,
        })
        .await
        .expect("store task permission overlay");
    swage_storage::store::SecretStore::registered_secret_values(storage.as_ref()).replace(vec![
        "dispatch_bound_agent_ids".into(),
        "dispatch_bound_task_definition_ids".into(),
        "gateway".into(),
        "delegation-only".into(),
    ]);
    let session = storage
        .create_session(new_session(topic.id))
        .await
        .expect("create session");
    let root_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create root thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: root_thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: Some("start task-scoped delegated work".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create parent turn");
    let provider = MultiRoundMockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "nested-task-delegate".into(),
                name: "delegate".into(),
                arguments: serde_json::json!({
                    "target_agent": "agent-c",
                    "task": "Try a file write",
                    "completion_mode": "wait",
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::ToolUse {
                call_id: "task-bounded-write".into(),
                name: "file_write".into(),
                arguments: serde_json::json!({
                    "path": "must-not-exist.txt",
                    "content": "must not be written",
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "write was refused".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "nested delegation complete".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>,
            Arc::new(SandboxedFileTool::new("file_write")) as Arc<dyn Tool>,
        ]),
        None,
        fixture.path().join("swage-home"),
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"))
    .with_test_sandbox();

    let outcome = GatewayDelegationHandler::unlimited_for_tests(state)
        .handle_delegation(
            "agent-b",
            "Delegate once more",
            Some("delegation-only"),
            None,
            None,
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "outer-task-delegate",
            None,
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("nested delegation should complete");
    assert!(matches!(outcome, DelegationOutcome::Completed(_)));

    let nested_session = storage
        .list_sessions_by_agent_id("agent-c")
        .await
        .expect("list nested sessions")
        .into_iter()
        .next()
        .expect("nested child session");
    assert_eq!(
        nested_session.dispatch_bounds.agent_ids,
        ["gateway", "agent-b"]
    );
    assert_eq!(
        nested_session.dispatch_bounds.task_definition_ids,
        ["delegation-only"],
        "the sender's task overlay must become a durable descendant bound"
    );
    let nested_thread = storage
        .list_by_session(nested_session.id)
        .await
        .expect("list nested threads")
        .into_iter()
        .next()
        .expect("nested thread");
    let nested_turn = storage
        .list_turns_by_thread(nested_thread.id)
        .await
        .expect("list nested turns")
        .into_iter()
        .next()
        .expect("nested turn");
    let calls = storage
        .list_tool_calls_by_turn(nested_turn.id)
        .await
        .expect("list nested tool calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].tool, "file_write");
    assert_eq!(calls[0].status.as_deref(), Some("waiting"));
}

#[tokio::test(flavor = "multi_thread")]
async fn placed_delegate_keeps_exact_read_only_authority_when_delegating_again() {
    let fixture = tempfile::tempdir().expect("placement fixture");
    let default_workspace = fixture.path().join("default-workspace");
    let placed_workspace = fixture.path().join("placed-read-only");
    std::fs::create_dir(&default_workspace).expect("default workspace");
    std::fs::create_dir(&placed_workspace).expect("placed workspace");
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    register_test_agent(storage.as_ref(), "agent-b").await;
    register_test_agent(storage.as_ref(), "agent-c").await;
    let default_attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "writable default".into(),
            path: default_workspace.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .expect("grant writable default");
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "placed read-only".into(),
            path: placed_workspace.to_string_lossy().into_owned(),
            permissions: vec!["read".into()],
            is_trusted: true,
        })
        .await
        .expect("grant read-only placement");
    let session = storage
        .create_session(NewSession {
            active_workspace_attachment_id: Some(default_attachment.id),
            ..new_session(topic.id)
        })
        .await
        .expect("create session");
    let root_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create root thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: root_thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: Some("start nested delegated work".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create parent turn");
    let provider = MultiRoundMockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "nested-delegate".into(),
                name: "delegate".into(),
                arguments: serde_json::json!({
                    "target_agent": "agent-c",
                    "task": "Try to write without choosing another cwd",
                    "completion_mode": "wait",
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::ToolUse {
                call_id: "nested-write".into(),
                name: "file_write".into(),
                arguments: serde_json::json!({
                    "path": "nested-write.txt",
                    "content": "must not be written",
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "nested write was refused".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "nested delegation complete".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>,
            Arc::new(SandboxedFileTool::new("file_write")) as Arc<dyn Tool>,
        ]),
        None,
        fixture.path().join("swage-home"),
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"))
    .with_test_sandbox();

    let outcome = GatewayDelegationHandler::unlimited_for_tests(state)
        .handle_delegation(
            "agent-b",
            "Delegate once more",
            None,
            None,
            Some(placed_workspace.to_string_lossy().into_owned()),
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "outer-placed-delegate",
            None,
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("nested delegation should complete");
    assert!(matches!(outcome, DelegationOutcome::Completed(_)));

    let nested_session = storage
        .list_sessions_by_agent_id("agent-c")
        .await
        .expect("list nested sessions")
        .into_iter()
        .next()
        .expect("nested child session");
    assert_eq!(
        nested_session
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("worker_placement_cwd"))
            .and_then(serde_json::Value::as_str),
        Some(placed_workspace.to_string_lossy().as_ref())
    );
    assert_eq!(
        nested_session
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("worker_placement_can_write"))
            .and_then(serde_json::Value::as_bool),
        Some(false)
    );
    assert!(
        !default_workspace.join("nested-write.txt").exists(),
        "nested delegation must not regain the writable default workspace"
    );
    assert!(
        !placed_workspace.join("nested-write.txt").exists(),
        "nested delegation must retain the placed worker's read-only authority"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delegate_worktree_provisions_isolated_cwd_and_records_resolved_placement() {
    let fixture = tempfile::tempdir().expect("worktree fixture");
    let repo = fixture.path().join("repo");
    std::fs::create_dir(&repo).expect("repository directory");
    init_test_git_repository(&repo);

    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.expect("default topic");
    let repo_attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "worktree source".into(),
            path: repo.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .expect("grant worktree source");
    let session = storage
        .create_session(NewSession {
            active_workspace_attachment_id: Some(repo_attachment.id),
            ..new_session(topic.id)
        })
        .await
        .expect("create session");
    let root_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("create root thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: root_thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: Some("start isolated delegated work".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create parent turn");
    let provider = MultiRoundMockProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "write-in-wait-worktree".into(),
                name: "delegated_marker_write".into(),
                arguments: serde_json::json!({}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "wait-mode isolated write complete".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::ToolUse {
                call_id: "write-in-worktree".into(),
                name: "delegated_marker_write".into(),
                arguments: serde_json::json!({}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "isolated write complete".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![StreamChunk::Error {
            message: "delegated provider failed".into(),
        }],
    ]);
    let worktree_root = fixture.path().join("worker-worktrees");
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(DelegatedMarkerWriteTool) as Arc<dyn Tool>
        ]),
        None,
        fixture.path().join("swage-home"),
    )
    .with_worktree_root(worktree_root.clone());

    let wait_owner_id = delegate_worktree_owner(parent_turn.id, "wait-worktree-delegate-call");
    let wait_worktree = worktree_root
        .join(wait_owner_id.to_string())
        .join("worker-0");
    let wait_outcome = GatewayDelegationHandler::unlimited_for_tests(state.clone())
        .handle_delegation(
            "gateway",
            "Write only in an isolated worktree and wait",
            None,
            None,
            Some(repo.to_string_lossy().into_owned()),
            Some(swage_protocol::client::workflow::WorkerIsolation::Worktree),
            None,
            Some("reviewer"),
            DispatchContextComposition::default(),
            "wait-worktree-delegate-call",
            None,
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("wait-mode worktree delegation should complete");
    let wait_result = match wait_outcome {
        DelegationOutcome::Completed(result) => result,
        DelegationOutcome::Detached(_) => panic!("wait-mode delegation must complete"),
    };
    assert_eq!(
        wait_result["working_directory"],
        wait_worktree.to_string_lossy().as_ref(),
        "the waiting dispatcher receives the real provisioned directory"
    );
    assert!(
        storage.list_approvals().await.unwrap().is_empty(),
        "writing in its own worktree asks for nothing"
    );
    assert_eq!(
        state.worktree_host.list_owner(wait_owner_id).await.len(),
        1,
        "a named wait-mode child keeps its worktree owner for continuation"
    );
    assert!(
        wait_worktree.exists(),
        "a named wait-mode child's worktree remains available for continuation"
    );

    storage.require_result_working_directory();
    let outcome = GatewayDelegationHandler::unlimited_for_tests(state.clone())
        .handle_delegation(
            "gateway",
            "Write only in an isolated worktree",
            None,
            None,
            Some(repo.to_string_lossy().into_owned()),
            Some(swage_protocol::client::workflow::WorkerIsolation::Worktree),
            None,
            Some("builder"),
            DispatchContextComposition::default(),
            "worktree-delegate-call",
            None,
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Detach,
            false,
        )
        .await
        .expect("worktree delegation should start");
    let detached = match outcome {
        DelegationOutcome::Detached(detached) => detached,
        DelegationOutcome::Completed(_) => panic!("expected detached delegation"),
    };

    let delegate = storage
        .get_agent_message(detached.delegate_message_id)
        .await
        .expect("read delegate record")
        .expect("durable delegate record");
    let owner_id = delegate_worktree_owner(parent_turn.id, "worktree-delegate-call");
    let worktree = std::path::PathBuf::from(
        delegate.payload["placement"]["cwd"]
            .as_str()
            .expect("resolved placement path"),
    );
    assert_eq!(
        delegate.payload["placement"]["requested_cwd"],
        repo.to_string_lossy().as_ref()
    );
    assert_eq!(
        delegate.payload["placement"]["cwd"],
        worktree.to_string_lossy().as_ref()
    );
    assert_eq!(
        delegate.payload["placement"]["isolation"],
        serde_json::to_value(swage_protocol::client::workflow::WorkerIsolation::Worktree)
            .expect("serialise isolation")
    );
    assert_eq!(
        delegate.payload["placement"]["owner_id"],
        owner_id.to_string()
    );

    let result = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            let result = storage
                .list_by_correlation(detached.delegate_message_id)
                .await
                .expect("list delegated result messages")
                .into_iter()
                .find(|message| message.kind == swage_core::MessageKind::Result);
            assert!(
                storage.list_approvals().await.unwrap().is_empty(),
                "the detached delegated turn must use its enforced grant without parking"
            );
            if let Some(result) = result {
                break result;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the detached delegate should publish its terminal result");
    assert!(
        result.payload.get("error").is_none(),
        "the detached delegate should succeed: {result:?}"
    );
    assert!(
        !storage.result_was_created_without_working_directory(),
        "a detached Result must carry placement in its initial durable payload"
    );
    assert_eq!(
        result.payload["working_directory"],
        worktree.to_string_lossy().as_ref(),
        "a parent waking on the first durable result must receive its placement"
    );
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while state.worktree_host.list_owner(owner_id).await.is_empty() || !worktree.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the named detached child should keep its worktree");
    assert_eq!(
        state.worktree_host.list_owner(owner_id).await.len(),
        1,
        "a named detached child keeps its worktree owner for continuation"
    );
    assert!(
        worktree.exists(),
        "a named detached child's worktree remains available for continuation"
    );
    assert!(
        !repo.join("delegated-marker").exists(),
        "delegate writes must not touch the source repository"
    );
    let failed_outcome = GatewayDelegationHandler::unlimited_for_tests(state.clone())
        .handle_delegation(
            "gateway",
            "Fail after isolated worktree placement",
            None,
            None,
            Some(repo.to_string_lossy().into_owned()),
            Some(swage_protocol::client::workflow::WorkerIsolation::Worktree),
            None,
            None,
            DispatchContextComposition::default(),
            "failed-worktree-delegate-call",
            None,
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Detach,
            false,
        )
        .await
        .expect("failing worktree delegation should start");
    let failed_detached = match failed_outcome {
        DelegationOutcome::Detached(detached) => detached,
        DelegationOutcome::Completed(_) => panic!("expected detached delegation"),
    };
    let failed_delegate = storage
        .get_agent_message(failed_detached.delegate_message_id)
        .await
        .expect("read failing delegate record")
        .expect("durable failing delegate record");
    let failed_worktree = failed_delegate.payload["placement"]["cwd"]
        .as_str()
        .expect("failing delegate resolved placement")
        .to_string();

    let failed_result = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        loop {
            if let Some(result) = storage
                .list_by_correlation(failed_detached.delegate_message_id)
                .await
                .expect("list failing delegated result messages")
                .into_iter()
                .find(|message| message.kind == swage_core::MessageKind::Result)
            {
                break result;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the failing detached delegate should publish its terminal result");
    assert!(
        failed_result.payload.get("error").is_some(),
        "the detached delegate should fail: {failed_result:?}"
    );
    assert_eq!(
        failed_result.payload["working_directory"], failed_worktree,
        "the first durable failure reports the real provisioned directory"
    );
    assert!(
        !storage.result_was_created_without_working_directory(),
        "successful and failed detached Results must carry placement in their initial durable payloads"
    );
    state.worktree_host.shutdown(state.storage.as_ref()).await;
    assert!(!wait_worktree.exists());
    assert!(!worktree.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_child_names_parent_selected_non_default_workspace() {
    let root = tempfile::tempdir().expect("root");
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("storage"));
    let topic = storage.general_scope().await.expect("general scope");
    register_test_agent(storage.as_ref(), "delegate").await;
    let other = root.path().join("other-workspace");
    let selected = root.path().join("selected-workspace");
    std::fs::create_dir_all(&other).expect("other workspace");
    std::fs::create_dir_all(&selected).expect("selected workspace");
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "other".into(),
            path: other.display().to_string(),
            permissions: vec!["read".into()],
            is_trusted: true,
        })
        .await
        .expect("other attachment");
    let selected_attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "selected".into(),
            path: selected.display().to_string(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .expect("selected attachment");
    assert!(!selected_attachment.is_default);
    let parent = storage
        .create_session(NewSession {
            active_workspace_attachment_id: Some(selected_attachment.id),
            ..new_session(topic.id)
        })
        .await
        .expect("parent session");
    let parent_thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: parent.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .expect("parent thread");
    let parent_turn = storage
        .create_turn(NewTurn {
            thread_id: parent_thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("delegate from the selected workspace".into()),
            parent_turn_id: None,
        })
        .await
        .expect("parent turn");
    let (provider, requests) = CapturingMultiRoundProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "delegated work complete".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let outcome = GatewayDelegationHandler::unlimited_for_tests(state)
        .handle_delegation(
            "delegate",
            "work in the selected workspace",
            None,
            None,
            None,
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "selected-workspace-delegate",
            None,
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .expect("delegation completes");
    assert!(matches!(outcome, DelegationOutcome::Completed(_)));
    let child = storage
        .list_sessions_by_agent_id("delegate")
        .await
        .expect("child sessions")
        .into_iter()
        .next()
        .expect("delegated child session");
    assert_eq!(child.active_workspace_attachment_id, None);
    let requests = requests.lock().expect("captured provider requests");
    assert_eq!(requests.len(), 1, "one child request");
    let text = requests[0]
        .messages
        .iter()
        .map(ChatMessage::text_content)
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(text.contains(&format!("Working directory: {}", selected.display())));
    assert!(!text.contains("No workspace is attached"));
}

/// A placed worker hands on the directory it was given. Where a link has
/// replaced that since, nothing it dispatches is placed where the link leads,
/// though the attached folder both were given under still stands.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_placement_replaced_by_a_link_is_not_handed_to_another_worker() {
    let fixture = tempfile::tempdir().expect("placement fixture");
    let root = fixture.path().canonicalize().unwrap();
    let (project, private) = (root.join("project"), root.join("private"));
    let part = project.join("part");
    std::fs::create_dir_all(&part).unwrap();
    std::fs::create_dir(&private).unwrap();
    init_test_git_repository(&private);
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    register_test_agent(storage.as_ref(), "agent-d").await;
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "Project".into(),
            path: project.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .expect("attach the project");
    let placement = serde_json::json!({
        WORKER_PLACEMENT_CWD_METADATA_KEY: part,
        WORKER_PLACEMENT_CAN_WRITE_METADATA_KEY: true,
        WORKER_PLACEMENT_AUTHORITY_PATH_METADATA_KEY: project,
        WORKER_PLACEMENT_AUTHORITY_CONTEXT_METADATA_KEY: Uuid::new_v4(),
    });
    let session = storage
        .create_session(NewSession {
            metadata: Some(placement.clone()),
            ..new_session(topic.id)
        })
        .await
        .expect("the placed worker's session");
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".to_string(),
        },
    )
    .await
    .expect("thread");
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: Some("hand work on".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("turn");
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MultiRoundMockProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]])) as Arc<dyn LlmProvider>,
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.join("swage-home"),
    )
    .with_worktree_root(root.join("worker-worktrees"))
    .with_test_sandbox();
    let delegate =
        |call: &'static str,
         cwd: Option<String>,
         isolation: Option<swage_protocol::client::workflow::WorkerIsolation>| {
            let handler = GatewayDelegationHandler::unlimited_for_tests(state.clone());
            async move {
                handler
                    .handle_delegation(
                        "agent-d",
                        "Work where the sender works",
                        None,
                        None,
                        cwd,
                        isolation,
                        None,
                        None,
                        DispatchContextComposition::default(),
                        call,
                        None,
                        "gateway",
                        turn.id,
                        topic.id,
                        CancellationToken::new(),
                        DelegateCompletionMode::Wait,
                        false,
                    )
                    .await
            }
        };
    let placed = async || {
        storage
            .list_sessions_by_agent_id("agent-d")
            .await
            .expect("sessions")
            .into_iter()
            .map(|session| session.metadata.unwrap()[WORKER_PLACEMENT_CWD_METADATA_KEY].clone())
            .collect::<Vec<_>>()
    };
    delegate("before", None, None)
        .await
        .expect("the directory it was given");
    assert_eq!(placed().await, [serde_json::json!(part)]);

    std::fs::rename(&part, project.join("aside")).unwrap();
    std::os::unix::fs::symlink(&private, &part).unwrap();
    let there = || Some(part.to_string_lossy().into_owned());
    for (call, cwd, isolation) in [
        ("inherited", None, None),
        ("named", there(), None),
        (
            "worktree",
            there(),
            Some(swage_protocol::client::workflow::WorkerIsolation::Worktree),
        ),
    ] {
        let error = delegate(call, cwd, isolation)
            .await
            .err()
            .expect(call)
            .to_string();
        assert!(error.contains("now leads to"), "{call}: {error}");
    }
    assert_eq!(placed().await.len(), 1, "nobody was placed there");

    // A named worker the sender goes on with was given the same directory.
    let error = reauthorise_named_child_placement(
        &state, topic.id, turn.id, session.id, None, None, &placement,
    )
    .await
    .expect_err("the named worker's own directory")
    .to_string();
    assert!(error.contains("now leads to"), "{error}");
}

/// The conversation has the repository, and the agent whose work this is may
/// not read it: a worktree would be a copy of it to read.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_gets_a_worktree_only_of_what_its_sender_may_read() {
    use swage_protocol::client::{permission::PermissionPreset, workflow::WorkerIsolation};

    let fixture = tempfile::tempdir().expect("worktree fixture");
    let repo = fixture.path().join("repo");
    std::fs::create_dir(&repo).expect("repository directory");
    init_test_git_repository(&repo);
    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.expect("default topic");
    let attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "worktree source".into(),
            path: repo.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .expect("grant worktree source");
    let session = storage
        .create_session(NewSession {
            active_workspace_attachment_id: Some(attachment.id),
            ..new_session(topic.id)
        })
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
    .expect("create thread");
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .expect("create turn");
    let provider = MultiRoundMockProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        fixture.path().join("swage-home"),
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"));

    for (runs, made) in [
        (PermissionPreset::Workspace, false),
        (PermissionPreset::TakesWhatItNeeds, true),
    ] {
        let access = crate::turn::TurnAccess::for_tests(&state, session.id, runs);
        let call = format!("under {runs:?}");
        let answer = GatewayDelegationHandler::new(state.clone(), Arc::new(access))
            .handle_delegation(
                "gateway",
                "look at it",
                None,
                None,
                Some(repo.to_string_lossy().into_owned()),
                Some(WorkerIsolation::Worktree),
                None,
                Some("reviewer"),
                DispatchContextComposition::default(),
                &call,
                None,
                "gateway",
                turn.id,
                topic.id,
                CancellationToken::new(),
                DelegateCompletionMode::Wait,
                false,
            )
            .await;
        assert_eq!(answer.is_ok(), made, "{:?}", answer.err());
        let owner = delegate_worktree_owner(turn.id, &call);
        let worktrees = state.worktree_host.list_owner(owner).await;
        assert_eq!(worktrees.len(), usize::from(made), "{call}");
    }
}

/// A folder named for a helper is where it works only while the agent whose
/// work it does may read it, on its first call and on every later one. Any
/// other work is done in a folder Swage keeps for the helper.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_starts_in_no_folder_its_sender_may_not_read() {
    use swage_protocol::client::permission::PermissionPreset;

    let fixture = tempfile::tempdir().expect("worktree fixture");
    let repo = fixture.path().join("repo");
    std::fs::create_dir(&repo).expect("repository directory");
    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.expect("default topic");
    let attachment = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "folder".into(),
            path: repo.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .expect("grant folder");
    let session = storage
        .create_session(NewSession {
            active_workspace_attachment_id: Some(attachment.id),
            ..new_session(topic.id)
        })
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
    .expect("create thread");
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".to_string(),
            state: TurnState::Processing,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .expect("create turn");
    let look = |id: &str| {
        vec![
            StreamChunk::ToolUse {
                call_id: id.into(),
                name: "look_round".into(),
                arguments: serde_json::json!({}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]
    };
    let done = || {
        vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]
    };
    let provider = MultiRoundMockProvider::new(
        ["first", "second", "third"]
            .into_iter()
            .flat_map(|id| [look(id), done()])
            .collect(),
    );
    let looked = LookRound::default();
    let started_in = Arc::clone(&looked.0);
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![Arc::new(looked) as Arc<dyn Tool>]),
        None,
        fixture.path().join("swage-home"),
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"));

    for (runs, there) in [
        (PermissionPreset::Workspace, false),
        (PermissionPreset::TakesWhatItNeeds, true),
        (PermissionPreset::Workspace, false),
    ] {
        storage
            .set_session_permission_preset(session.id, runs.into())
            .await
            .unwrap();
        let access = crate::turn::TurnAccess::for_tests(&state, session.id, runs);
        GatewayDelegationHandler::new(state.clone(), Arc::new(access))
            .handle_delegation(
                "gateway",
                "look at it",
                None,
                None,
                Some(repo.to_string_lossy().into_owned()),
                None,
                None,
                Some("reviewer"),
                DispatchContextComposition::default(),
                &format!("under {runs:?}"),
                None,
                "gateway",
                turn.id,
                topic.id,
                CancellationToken::new(),
                DelegateCompletionMode::Wait,
                false,
            )
            .await
            .unwrap();
        let started_in = started_in.lock().unwrap().pop().expect("the helper looked");
        assert_eq!(started_in == repo, there, "{runs:?}: {started_in:?}");
        assert!(started_in.is_dir(), "{runs:?}: {started_in:?}");
    }
}

/// Says which folder the calls of whoever is given it start in.
#[derive(Default)]
struct LookRound(Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>);

#[async_trait::async_trait]
impl Tool for LookRound {
    fn name(&self) -> &str {
        "look_round"
    }
    fn description(&self) -> &str {
        "Say where this is"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        self.0
            .lock()
            .unwrap()
            .push(ctx.working_directory().to_path_buf());
        Ok(serde_json::json!({}))
    }
}

/// Change the attachment between two rounds of the same delegated turn.
struct WithdrawFolder {
    topic: Uuid,
    attachment: Uuid,
    revoke_trust: bool,
}

#[async_trait::async_trait]
impl Tool for WithdrawFolder {
    fn name(&self) -> &str {
        "withdraw_folder"
    }
    fn description(&self) -> &str {
        "Withdraw the test folder"
    }
    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type":"object"})
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        let state = ctx
            .as_any()
            .downcast_ref::<crate::tool_executor::GatewayToolContext>()
            .unwrap()
            .app_state()
            .unwrap();
        let attachments = crate::service::WorkspaceAttachmentService::from_state(state.clone());
        if self.revoke_trust {
            attachments
                .set_trust(
                    self.topic,
                    self.attachment,
                    swage_protocol::client::topic::UpdateWorkspaceTrustRequest {
                        is_trusted: false,
                    },
                )
                .await
                .unwrap();
        } else {
            attachments
                .detach_workspace(self.topic, self.attachment)
                .await
                .unwrap();
        }
        Ok(serde_json::json!({"output":"withdrawn"}))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_subfolder_closes_when_its_source_is_taken_away() {
    withdraw_during_delegation(false, Withdrawal::Close).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_worktree_closes_when_its_source_is_taken_away() {
    withdraw_during_delegation(true, Withdrawal::Close).await;
}

#[derive(Clone, Copy)]
enum Withdrawal {
    Close,
    DetachWithSessionRead,
    DetachOverReadOnlyParent,
    RevokeOverReadOnlyParent,
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_worktree_keeps_only_read_access_when_its_writable_source_is_taken_away() {
    for change in [
        Withdrawal::DetachWithSessionRead,
        Withdrawal::DetachOverReadOnlyParent,
        Withdrawal::RevokeOverReadOnlyParent,
    ] {
        withdraw_during_delegation(true, change).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn delegated_subfolder_keeps_only_read_access_when_its_writable_source_is_taken_away() {
    withdraw_during_delegation(false, Withdrawal::RevokeOverReadOnlyParent).await;
}

async fn withdraw_during_delegation(worktree: bool, change: Withdrawal) {
    let read_remains = !matches!(change, Withdrawal::Close);
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture.path().canonicalize().unwrap().join("project");
    let repo = project.join("repo");
    let subfolder = repo.join("inside");
    std::fs::create_dir_all(&subfolder).unwrap();
    let (cwd, isolation) = if worktree {
        init_test_git_repository(&repo);
        (
            &repo,
            Some(swage_protocol::client::workflow::WorkerIsolation::Worktree),
        )
    } else {
        (&subfolder, None)
    };
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    register_test_agent(storage.as_ref(), "agent-b").await;
    if matches!(
        change,
        Withdrawal::DetachOverReadOnlyParent | Withdrawal::RevokeOverReadOnlyParent
    ) {
        storage
            .create_workspace_attachment(NewWorkspaceAttachment {
                topic_id: topic.id,
                label: "reference".into(),
                path: project.to_string_lossy().into_owned(),
                permissions: vec!["read".into()],
                is_trusted: true,
            })
            .await
            .unwrap();
    }
    let attached = storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "source".into(),
            path: repo.to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .unwrap();
    let parent = storage
        .create_session(NewSession {
            active_workspace_attachment_id: Some(attached.id),
            ..new_session(topic.id)
        })
        .await
        .unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: parent.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("delegate".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let call = |id: &str, name: &str, arguments| {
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
    // A native write checks the file tools' own grants. When the parent
    // still allows reading, exercise the command sandbox's write mount too.
    let writer: Arc<dyn Tool> = if read_remains {
        Arc::new(SandboxedFileTool::new("file_write"))
    } else {
        Arc::new(crate::tool::file_write::FileWriteTool)
    };
    let write = |path| {
        call(
            path,
            "file_write",
            serde_json::json!({"path":path,"content":"marker"}),
        )
    };
    let read = |id| call(id, "file_read", serde_json::json!({"path":"before"}));
    let provider = MultiRoundMockProvider::new(vec![
        write("before"),
        read("first"),
        call("withdraw", "withdraw_folder", serde_json::json!({})),
        write("after"),
        read("second"),
        super::test_support::delegation_answer(),
    ]);
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        sandboxed_turn_config(),
        crate::tool::ToolDispatcher::allow_all(vec![
            writer,
            Arc::new(SandboxedFileTool::new("file_read")),
            Arc::new(WithdrawFolder {
                topic: topic.id,
                attachment: attached.id,
                revoke_trust: matches!(change, Withdrawal::RevokeOverReadOnlyParent),
            }),
        ]),
        None,
        fixture.path().join("swage-home"),
    )
    .with_worktree_root(fixture.path().join("worker-worktrees"))
    .with_test_sandbox();
    if matches!(change, Withdrawal::DetachWithSessionRead) {
        remember_for_test(
            &state,
            location_question(&repo, LocationAccess::Read),
            RememberedFor::Session {
                session_id: parent.id,
            },
        )
        .await;
    }
    let outcome = GatewayDelegationHandler::unlimited_for_tests(state.clone())
        .handle_delegation(
            "agent-b",
            "Work in the given directory",
            None,
            None,
            Some(cwd.to_string_lossy().into_owned()),
            isolation,
            None,
            Some("worker"),
            DispatchContextComposition::default(),
            "place",
            None,
            "gateway",
            turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
        .unwrap();
    let DelegationOutcome::Completed(result) = outcome else {
        panic!("wait-mode worker did not finish");
    };
    let folder = std::path::Path::new(result["working_directory"].as_str().unwrap());
    assert_eq!(
        std::fs::read_to_string(folder.join("before")).unwrap(),
        "marker"
    );
    assert!(!folder.join("after").exists());
    let child = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .unwrap()
        .remove(0);
    if read_remains && worktree {
        check_worker_file_access(&state, child.id, folder).await;
    }
    let thread = storage.list_by_session(child.id).await.unwrap().remove(0);
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    let calls = storage.list_tool_calls_by_turn(turn.id).await.unwrap();
    assert_eq!(calls.len(), 5, "{calls:?}");
    for call in &calls[..3] {
        assert_eq!(call.status.as_deref(), Some("success"), "{call:?}");
    }
    assert_eq!(calls[3].tool, "file_write");
    assert_eq!(calls[4].tool, "file_read");
    assert!(
        matches!(
            calls[3].status.as_deref(),
            Some("refused" | "error" | "waiting")
        ),
        "{calls:?}"
    );
    if read_remains {
        let events = storage.list_audit_events().await.unwrap();
        let changed = events
            .iter()
            .find(|event| event.event_kind == "sandbox_policy_changed")
            .expect("the worker lost write access");
        assert_eq!(changed.session_id, Some(child.id));
        assert_eq!(changed.entity_id, turn.id.to_string());
        assert_eq!(calls[4].status.as_deref(), Some("success"), "{calls:?}");
    } else {
        assert!(
            matches!(
                calls[4].status.as_deref(),
                Some("refused" | "error" | "waiting")
            ),
            "{calls:?}"
        );
    }
    assert_eq!(
        calls[4]
            .result
            .as_deref()
            .unwrap_or_default()
            .contains("marker"),
        read_remains
    );
}

/// Use the delegated child's recorded session for local and paired calls.
/// The device should receive only the read.
async fn check_worker_file_access(state: &AppState, session_id: Uuid, folder: &std::path::Path) {
    use swage_tool::dispatch::ToolExecutionStrategy;
    let config = sandboxed_turn_config();
    let tools =
        crate::startup::workspace_tools(&config, crate::tool::shell::ShellEnvironment::Inherited);
    let device = crate::device::RegisteredDevice {
        device_id: "laptop".into(),
        label: None,
        kind: crate::device::DeviceKind::AttachedDevice,
        shared_token_secret_ref: None,
        workspace_root: folder.to_owned(),
        workspace_roots: vec![folder.to_owned()],
        capabilities: tools.iter().map(|tool| tool.name().to_owned()).collect(),
        registered_at: chrono::Utc::now(),
    };
    let executor = |device| {
        crate::tool_executor::GatewayExecutionStrategy::new(
            None,
            mpsc::unbounded_channel().0,
            device,
            state.secret_manager.clone(),
            state.storage.clone(),
            Some(state.clone()),
        )
        .with_working_folder_from(Some(crate::turn::ToolRootSource::WorkerPlacement))
        .with_call_policy(swage_tool::session_policy::TurnCallPolicy {
            session: crate::turn::session_policy(&config),
            attendance: crate::turn::TurnAttendance::Unattended,
            sandboxed: false,
        })
    };
    let mut ctx = swage_tool::context::MockToolContext::new("agent-b", session_id.to_string());
    ctx.working_directory = folder.to_owned();
    let paired = executor(Some(device));
    let local = executor(None);
    let received = crate::device::tests::operations_received(state, "laptop", async {
        use serde_json::json;
        use swage_protocol::client::conversation::ToolExecution;
        let tool = |name: &str| {
            tools
                .iter()
                .find(|tool| tool.name() == name)
                .unwrap()
                .as_ref()
        };
        paired
            .execute(
                tool("file_read"),
                "file_read",
                &json!({"path":"before"}),
                &ctx,
            )
            .await
            .unwrap();
        let write = json!({"path":"after","content":"marker"});
        let refused = local
            .execute(tool("file_write"), "file_write", &write, &ctx)
            .await
            .unwrap_err();
        assert_eq!(refused.execution(), ToolExecution::refused());
        assert!(!folder.join("after").exists());

        let edit = json!({
            "changes": [{
                "path": "before",
                "edits": [{"type":"replace", "old_text":"marker", "new_text":"changed"}]
            }]
        });
        for (name, args) in [
            ("file_write", write),
            ("file_edit", edit),
            ("shell", json!({"command":"touch after"})),
        ] {
            let refused = paired
                .execute(tool(name), name, &args, &ctx)
                .await
                .unwrap_err();
            assert_eq!(refused.execution(), ToolExecution::refused(), "{name}");
        }
    })
    .await;
    assert_eq!(received.len(), 1);
    assert_eq!(received[0].0, "file_read");
}
