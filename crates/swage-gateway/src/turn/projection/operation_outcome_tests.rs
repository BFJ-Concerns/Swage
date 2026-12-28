use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, DispatchContextComposition, ProviderError,
    StreamChunk, ToolCompletionRequest, ToolCompletionResponse, ToolError, ToolReplayPart,
};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, TurnState};
use swage_storage::store::{SessionStore, ThreadStore, ToolCallStore, TopicStore, TurnStore};
use swage_tool::session_policy::TurnAttendance;
use swage_tool::tool::Tool;
use tokio::sync::Mutex;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingMultiRoundProvider, MockProvider, MockStorage, SwageHomeGuard,
    make_state_with_provider_and_root,
};
use crate::turn::{process_turn, process_turn_with_composition};

async fn operation_outcome_turn(
    calls: Vec<(&str, &str, serde_json::Value)>,
) -> (
    Arc<swage_storage::SqliteStorage>,
    Uuid,
    Vec<ServerEvent>,
    Vec<CompletionRequest>,
) {
    // Host tools run unsandboxed here; an unrestricted session runs them
    // without asking.
    let config = swage_config::ResolvedConfig {
        permission_preset: swage_protocol::client::permission::PermissionPreset::Unrestricted,
        ..Default::default()
    };
    Box::pin(operation_outcome_turn_with_config(
        calls,
        config,
        TurnAttendance::Attended,
    ))
    .await
}

async fn operation_outcome_turn_with_config(
    calls: Vec<(&str, &str, serde_json::Value)>,
    mut config: swage_config::ResolvedConfig,
    attendance: TurnAttendance,
) -> (
    Arc<swage_storage::SqliteStorage>,
    Uuid,
    Vec<ServerEvent>,
    Vec<CompletionRequest>,
) {
    // Exercise host tools without depending on an installed sandbox backend.
    config.sandbox.enabled = false;
    let root = SwageHomeGuard::new();
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let mut round: Vec<_> = calls
        .into_iter()
        .map(|(id, name, arguments)| StreamChunk::ToolUse {
            call_id: id.into(),
            name: name.into(),
            arguments,
        })
        .collect();
    round.push(StreamChunk::Done {
        finish_reason: None,
    });
    let (provider, captured) = CapturingMultiRoundProvider::new(vec![
        round,
        vec![
            StreamChunk::Delta {
                content: "Finished".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        config,
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(crate::tool::shell::ShellTool {
                timeout: Duration::from_secs(5),
                max_output_bytes: 4096,
                environment: crate::tool::shell::ShellEnvironment::Inherited,
            }) as Arc<dyn crate::tool::Tool>,
            Arc::new(crate::tool::workflow_run::WorkflowRunTool),
            Arc::new(crate::tool::file_search::FileSearchTool {
                max_output_bytes: 4096,
            }),
            Arc::new(crate::tool::file_list::FileListTool {
                max_output_bytes: 4096,
            }),
            Arc::new(crate::tool::file_read::FileReadTool {
                max_output_bytes: 4096,
            }),
        ]),
        None,
        root.path().to_path_buf(),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn_with_composition(
        &state,
        session.id,
        None,
        "Run the operations".to_string(),
        Some(crate::turn_queue::TurnEventReader::new(
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        attendance,
        DispatchContextComposition::default(),
        None,
    )
    .await
    .unwrap();
    let thread = storage.list_by_session(session.id).await.unwrap()[0].id;
    let turn = storage.list_turns_by_thread(thread).await.unwrap()[0].id;
    let events = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let requests = captured.lock().unwrap().clone();
    (storage, turn, events, requests)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operation_outcome_shell_failure_is_recorded_and_streamed_without_losing_detail() {
    let (storage, turn, events, requests) = operation_outcome_turn(vec![
        (
            "failed-shell",
            "shell",
            serde_json::json!({"command": "sh -c 'echo INTENTIONAL_FAILURE >&2; exit 23'"}),
        ),
        (
            "successful-shell",
            "shell",
            serde_json::json!({"command": "true"}),
        ),
    ])
    .await;
    let calls = storage.list_tool_calls_by_turn(turn).await.unwrap();
    let failure = calls
        .iter()
        .find(|call| call.call_id == "failed-shell")
        .unwrap();
    let result: serde_json::Value = serde_json::from_str(failure.result.as_ref().unwrap()).unwrap();
    assert_eq!(result["exit_code"], 23);
    assert!(result.to_string().contains("INTENTIONAL_FAILURE"));
    // The provider sees the original structured shell result, not a replacement error.
    let model_result = requests[1]
        .messages
        .iter()
        .flat_map(|message| message.tool_replay().unwrap_or_default())
        .find_map(|part| match part {
            ToolReplayPart::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == "failed-shell" => Some((content, is_error)),
            _ => None,
        })
        .unwrap();
    assert!(
        *model_result.1,
        "the model must receive the operation failure flag"
    );
    assert!(model_result.0.contains("INTENTIONAL_FAILURE"));
    assert!(model_result.0.contains("23"));
    assert_eq!(failure.status.as_deref(), Some("error"));
    assert_eq!(
        calls
            .iter()
            .find(|call| call.call_id == "successful-shell")
            .unwrap()
            .status
            .as_deref(),
        Some("success")
    );
    for (id, expected) in [("failed-shell", "error"), ("successful-shell", "success")] {
        assert!(events.iter().any(|event| matches!(event, ServerEvent::ToolEnd { call_id, status, .. } if call_id == id && status == expected)), "missing {expected} ToolEnd for {id}: {events:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn operation_outcome_failed_workflow_is_recorded_and_streamed() {
    let (storage, turn, events, _) = operation_outcome_turn(vec![
        ("failed-workflow", "workflow_run", serde_json::json!({"source": "return await agent('work', { task: 'nonexistent-outcome-task' });", "wait": true})),
        ("successful-workflow", "workflow_run", serde_json::json!({"source": "return 'done';", "wait": true})),
    ]).await;
    let calls = storage.list_tool_calls_by_turn(turn).await.unwrap();
    let failure = calls
        .iter()
        .find(|call| call.call_id == "failed-workflow")
        .unwrap();
    let result: serde_json::Value = serde_json::from_str(failure.result.as_ref().unwrap()).unwrap();
    assert_eq!(result["state"], "failed");
    assert!(
        result
            .to_string()
            .contains("no task definition 'nonexistent-outcome-task' exists")
    );
    assert_eq!(failure.status.as_deref(), Some("error"));
    let success = calls
        .iter()
        .find(|call| call.call_id == "successful-workflow")
        .unwrap();
    let result: serde_json::Value = serde_json::from_str(success.result.as_ref().unwrap()).unwrap();
    assert_eq!(result["state"], "completed");
    assert_eq!(success.status.as_deref(), Some("success"));
    // Both launches returned their endings. Neither should produce a
    // second report on the thread or during a later recovery scan.
    use swage_storage::store::{MessageStore, WorkflowStore};
    let thread = storage.get_turn(turn).await.unwrap().unwrap().thread_id;
    assert!(
        storage
            .list_messages_by_thread(thread)
            .await
            .unwrap()
            .iter()
            .all(|message| message.workflow_run_id.is_none())
    );
    assert!(
        storage
            .pending_workflow_notices(None, None)
            .await
            .unwrap()
            .is_empty()
    );
    for (id, expected) in [
        ("failed-workflow", "error"),
        ("successful-workflow", "success"),
    ] {
        assert!(events.iter().any(|event| matches!(event, ServerEvent::ToolEnd { call_id, status, .. } if call_id == id && status == expected)), "missing {expected} ToolEnd for {id}: {events:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settlement_signal_termination_is_a_failed_operation() {
    let (storage, turn_id, events, requests) = operation_outcome_turn(vec![(
        "signal",
        "shell",
        serde_json::json!({"command": "kill -TERM $$"}),
    )])
    .await;
    let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
    assert_eq!(
        calls[0].status.as_deref(),
        Some("error"),
        "a signalled process must fail"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::ToolEnd { status, .. } if status == "error"))
    );
    let results: Vec<_> = requests
        .last()
        .unwrap()
        .messages
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .collect();
    assert!(
        results.iter().any(|part| matches!(
            part,
            swage_core::ToolReplayPart::ToolResult { is_error: true, .. }
        )),
        "the model must see failure: {results:?}"
    );
}

#[tokio::test]
async fn settlement_empty_optional_targets_are_validation_failures() {
    let ctx = swage_tool::context::MockToolContext::new("agent", Uuid::new_v4().to_string());
    let workflow = crate::tool::workflow_run::WorkflowRunTool;
    for params in [
        serde_json::json!({"name":""}),
        serde_json::json!({"source":"  "}),
    ] {
        let error = workflow.execute(params, &ctx).await.unwrap_err();
        assert!(
            matches!(error, ToolError::InvalidParameters { ref message, .. } if message.contains("non-empty")),
            "empty workflow target must be rejected before gateway access: {error}"
        );
    }
    for params in [
        serde_json::json!({"name":"saved", "source":null}),
        serde_json::json!({"name":null, "source":"return null;"}),
    ] {
        let error = workflow.execute(params, &ctx).await.unwrap_err();
        assert!(
            matches!(error, ToolError::ExecutionFailed { .. }),
            "an omitted optional target represented by null must reach gateway validation: {error}"
        );
    }
    let scroll = crate::tool::browser::browser_tools(None)
        .into_iter()
        .find(|tool| tool.name() == "browser_act")
        .unwrap();
    let error = scroll
        .execute(serde_json::json!({"action": "scroll", "ref": ""}), &ctx)
        .await
        .unwrap_err();
    assert!(
        matches!(error, ToolError::InvalidParameters { ref message, .. } if message.contains("non-empty")),
        "empty browser ref must be rejected before browser access: {error}"
    );
}

#[tokio::test]
async fn settlement_integrity_failure_keeps_the_live_cause_on_readback() {
    struct FailingRecordProvider {
        storage: Arc<MockStorage>,
        inner: MockProvider,
    }
    #[async_trait]
    impl LlmProvider for FailingRecordProvider {
        fn model_id(&self) -> &str {
            self.inner.model_id()
        }
        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            self.inner.complete(request).await
        }
        async fn complete_with_tools(
            &self,
            request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            self.inner.complete_with_tools(request).await
        }
        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
            // Preparation is complete. Lose a reconstructive write and its
            // degradation record during the actual provider round.
            self.storage.fail_snapshot_writes();
            self.storage.fail_audit_writes();
            self.inner.stream(request)
        }
    }
    let _home = SwageHomeGuard::new();
    let storage = Arc::new(MockStorage::new());
    let provider = FailingRecordProvider {
        storage: storage.clone(),
        inner: MockProvider::new(vec![
            StreamChunk::Delta {
                content: "reply before the recording failure".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]),
    };
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(provider),
        storage.clone(),
        Some(_home.path().to_path_buf()),
    )
    .await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Reply",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let reason = events
        .iter()
        .find_map(|event| match event {
            ServerEvent::Error { code, message } if code == "turn_record_lost" => Some(message),
            _ => None,
        })
        .expect("a real recording failure must reach the client");
    let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(turn.state, TurnState::Failed);
    assert_eq!(
        turn.failure_message.as_ref(),
        Some(reason),
        "record-integrity failure must keep its live explanation"
    );
    let poll = crate::handlers::turns::get_turn(
        axum::extract::State(state.clone()),
        crate::error::Path(turn.id),
    )
    .await
    .unwrap();
    let body = axum::body::to_bytes(poll.into_body(), usize::MAX)
        .await
        .unwrap();
    let poll: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(poll["failure_message"], *reason);
    let history = crate::service::ConversationService::new(
        Arc::clone(&state.storage),
        Arc::clone(&state.topic_store),
    )
    .get_conversation(session_id)
    .await
    .unwrap();
    assert!(
        history
            .messages
            .iter()
            .any(|message| message.failure_message.as_ref() == Some(reason)),
        "history must keep the recording failure cause"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settlement_preflight_refusal_agrees_in_record_event_and_model_result() {
    let (storage, turn, events, requests) = operation_outcome_turn(vec![(
        "ambiguous-workflow",
        "workflow_run",
        serde_json::json!({"name":"saved","source":"return null"}),
    )])
    .await;
    let calls = storage.list_tool_calls_by_turn(turn).await.unwrap();
    let call = calls
        .iter()
        .find(|call| call.call_id == "ambiguous-workflow")
        .unwrap();
    let expected = swage_protocol::client::conversation::ToolExecution::refused();
    assert_eq!(
        call.execution,
        Some(expected),
        "stored refusal must not claim work ran"
    );
    assert!(
        events.iter().any(|event| matches!(event,
            ServerEvent::ToolEnd { call_id, execution: Some(execution), .. }
            if call_id == "ambiguous-workflow" && *execution == expected
        )),
        "ToolEnd must carry the same refusal: {events:?}"
    );
    assert!(requests.last().unwrap().messages.iter()
        .flat_map(|message| message.tool_replay().unwrap_or_default())
        .any(|part| matches!(part, ToolReplayPart::ToolResult { call_id, content, is_error: true, .. }
            if call_id == "ambiguous-workflow" && content.contains("provide exactly one of name or source"))),
        "the next provider request must carry the tool's actionable message");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settlement_post_read_rejection_agrees_in_record_event_and_model_result() {
    let refusal = "offset_bytes must be within the file";
    let (storage, turn, events, requests) = operation_outcome_turn(vec![
        (
            "write-text",
            "shell",
            serde_json::json!({"command":"printf 'settlement text' > settlement.txt"}),
        ),
        (
            "reject-offset",
            "file_read",
            serde_json::json!({"path":"settlement.txt","offset_bytes":100}),
        ),
    ])
    .await;
    let calls = storage.list_tool_calls_by_turn(turn).await.unwrap();
    let call = calls
        .iter()
        .find(|call| call.call_id == "reject-offset")
        .unwrap();
    assert!(
        call.result.as_deref().unwrap().contains(refusal),
        "expected a rejection based on the file length: {call:?}"
    );
    let expected = swage_protocol::client::conversation::ToolExecution {
        outcome: swage_protocol::client::conversation::ToolOutcome::Rejected,
        ..swage_protocol::client::conversation::ToolExecution::succeeded()
    };
    assert_eq!(
        call.execution,
        Some(expected),
        "a rejection based on file contents follows a real read"
    );
    assert!(
        events.iter().any(|event| matches!(event,
            ServerEvent::ToolEnd { call_id, execution: Some(execution), .. }
            if call_id == "reject-offset" && *execution == expected
        )),
        "ToolEnd must carry the same post-read rejection: {events:?}"
    );
    assert!(requests.last().unwrap().messages.iter()
        .flat_map(|message| message.tool_replay().unwrap_or_default())
        .any(|part| matches!(part, ToolReplayPart::ToolResult { call_id, content, is_error: true, .. }
            if call_id == "reject-offset" && content.contains(refusal))),
        "the next provider request must carry the file reader's rejection");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settlement_unattended_approval_bypass_keeps_shell_outcomes() {
    let mut config = swage_config::ResolvedConfig::default();
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::RequireApprovalEntry::Simple("shell".into())];
    let (storage, turn, events, requests) = Box::pin(operation_outcome_turn_with_config(
        vec![
            (
                "before",
                "shell",
                serde_json::json!({"command":"printf before"}),
            ),
            (
                "signal",
                "shell",
                serde_json::json!({"command":"kill -TERM $$"}),
            ),
            (
                "after",
                "shell",
                serde_json::json!({"command":"printf after"}),
            ),
        ],
        config,
        TurnAttendance::Unattended,
    ))
    .await;
    let calls = storage.list_tool_calls_by_turn(turn).await.unwrap();
    assert_eq!(calls.len(), 3, "each requested command runs exactly once");
    let replay: Vec<_> = requests
        .last()
        .unwrap()
        .messages
        .iter()
        .flat_map(|message| message.tool_replay().unwrap_or_default())
        .collect();
    for call in calls {
        let failed = call.call_id == "signal";
        let payload: serde_json::Value =
            serde_json::from_str(call.result.as_deref().unwrap()).unwrap();
        assert_eq!(payload["success"], !failed, "real shell result: {call:?}");
        if failed {
            assert!(
                payload["exit_code"].is_null(),
                "a signal is not an exit code: {payload}"
            );
        }
        let expected = if failed {
            swage_protocol::client::conversation::ToolExecution::failed()
        } else {
            swage_protocol::client::conversation::ToolExecution::succeeded()
        };
        let status = if failed { "error" } else { "success" };
        assert_eq!(
            (call.execution, call.status.as_deref()),
            (Some(expected), Some(status)),
            "approval bypass must preserve the operation's outcome: {call:?}"
        );
        assert!(events.iter().any(|event| matches!(event,
            ServerEvent::ToolEnd { call_id, status: actual_status, execution: Some(execution), .. }
                if call_id == &call.call_id && actual_status == status && *execution == expected
        )), "ToolEnd must agree with storage: {events:?}");
        assert!(
            replay.iter().any(|part| matches!(part,
                ToolReplayPart::ToolResult { call_id, is_error, .. }
                    if call_id == &call.call_id && *is_error == failed
            )),
            "the next provider request must preserve failure: {replay:?}"
        );
    }
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ServerEvent::ApprovalRequired { .. })),
        "unattended execution must not ask for approval"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_timeout_reaches_the_provider_with_partial_output_and_a_recovery_hint() {
    let (storage, turn, events, requests) = operation_outcome_turn(vec![(
        "slow",
        "shell",
        serde_json::json!({
            "command": "printf started; printf waiting >&2; sleep 2; printf finished",
            "timeout_secs": 1
        }),
    )])
    .await;
    let definition = requests[0]
        .tool_definitions
        .iter()
        .find(|tool| tool["name"] == "shell")
        .expect("provider is offered the shell");
    let schema = &definition["parameters"];
    assert_eq!(schema["required"], serde_json::json!(["command"]));
    assert_eq!(schema["properties"]["timeout_secs"]["maximum"], 3600);
    let calls = storage.list_tool_calls_by_turn(turn).await.unwrap();
    let result: serde_json::Value =
        serde_json::from_str(calls[0].result.as_deref().unwrap()).unwrap();
    assert_eq!(result["timed_out"], true, "{result}");
    assert_eq!(result["timeout_secs"], 1);
    assert_eq!(result["success"], false);
    assert!(result["exit_code"].is_null());
    assert_eq!(result["output"], "started\nstderr: waiting");
    assert!(
        result["diagnostic"]
            .as_str()
            .unwrap()
            .contains("timeout_secs")
    );
    assert_eq!(
        calls[0].execution,
        Some(swage_protocol::client::conversation::ToolExecution::failed())
    );
    assert!(events.iter().any(|event| matches!(event,
        ServerEvent::ToolEnd { call_id, status, .. } if call_id == "slow" && status == "error")));
    assert!(requests[1].messages.iter()
        .flat_map(|message| message.tool_replay().unwrap_or_default())
        .any(|part| matches!(part, ToolReplayPart::ToolResult { call_id, content, is_error: true, .. }
            if call_id == "slow" && content.contains("started") && content.contains("waiting")
                && content.contains("timeout_secs") && content.contains("timed out"))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_pages_and_continuations_reach_the_provider_before_replay_compaction() {
    use serde_json::json;
    let (storage, turn, _, requests) = operation_outcome_turn(vec![
        (
            "prepare",
            "shell",
            json!({"command":"mkdir notes && printf '%3000smarker\\nsecond marker\\n' ' ' > notes/example.txt"}),
        ),
        ("names", "file_list", json!({"glob":"notes/*.txt","max_output_bytes":5})),
        (
            "hits",
            "file_search",
            json!({"pattern":"marker","glob":"notes/*.txt","max_output_bytes":3030,"timeout_secs":90}),
        ),
        (
            "read",
            "file_read",
            json!({"path":"notes/example.txt","start_line":2,"line_count":1}),
        ),
    ])
    .await;
    let calls = storage.list_tool_calls_by_turn(turn).await.unwrap();
    for (id, tool, field) in [
        ("names", "file_list", "glob"),
        ("hits", "file_search", "files_only"),
        ("read", "file_read", "line_count"),
    ] {
        let definition = requests[0]
            .tool_definitions
            .iter()
            .find(|def| def["name"] == tool)
            .unwrap();
        assert!(definition["parameters"]["properties"][field].is_object());
        let record = calls.iter().find(|call| call.call_id == id).unwrap();
        let value: serde_json::Value =
            serde_json::from_str(record.result.as_deref().unwrap()).unwrap();
        if id == "read" {
            assert_eq!(value["output"], "second marker\n");
        } else {
            let expected = if id == "hits" { 3030 } else { 5 };
            assert_eq!(value["next_offset_bytes"], expected, "{value}");
            assert_eq!(value["follow_up"]["arguments"]["glob"], "notes/*.txt");
            assert_eq!(
                value["follow_up"]["arguments"]["max_output_bytes"],
                expected
            );
        }
        let stored = record.result.as_deref().unwrap();
        assert!(
            requests[1]
                .messages
                .iter()
                .flat_map(|message| message.tool_replay().unwrap_or_default())
                .any(|part| matches!(part,
                    ToolReplayPart::ToolResult { call_id, content, is_error: false, .. }
                        if call_id == id && content.contains(stored)
                )),
            "missing result for {id}"
        );
    }
}
