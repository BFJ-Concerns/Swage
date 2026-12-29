use swage_core::{ApprovalTimeoutPolicy, DispatchContextComposition, StreamChunk};
use swage_protocol::client::question::{AnswerScope, QuestionSubject};
use tokio::sync::Mutex;

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    SwageHomeGuard, codex_turn_config, make_state_with_approval_gated_echo, make_state_with_config,
    make_state_with_session, sandboxed_turn_config,
};
use crate::turn::{TurnInput, process_person_turn, process_turn, process_turn_with_composition};

// -----------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------

#[tokio::test]
async fn fresh_codex_turn_completes_without_degraded_execution_opt_in_or_audit() {
    let _guard = SwageHomeGuard::isolate();
    let mut config = codex_turn_config();
    config.sandbox.enabled = true;
    // Asking before changes, a session keeps Codex's sandbox read-only, the
    // folder attached for writing included. This one has no command tool, so
    // Codex is given none.
    config.ask_before_changes = true;
    assert!(!config.sandbox.allow_degraded_execution);
    let (mut state, session_id) = make_state_with_config(Vec::new(), config).await;
    // Codex's commands have no network where one could reach the gateway.
    state.serve_on_port(4180);
    let folder = tempfile::tempdir().unwrap();
    let working_directory = folder.path().canonicalize().unwrap();
    let working_directory = working_directory.to_str().unwrap();
    let topic_id = state.topic_store.general_scope().await.unwrap().id;
    let attachment = state
        .storage
        .create_workspace_attachment(swage_storage::NewWorkspaceAttachment {
            topic_id,
            label: "folder".to_owned(),
            path: working_directory.to_owned(),
            permissions: vec!["read".to_owned(), "write".to_owned()],
            is_trusted: true,
        })
        .await
        .unwrap();
    state
        .storage
        .set_topic_default_workspace(topic_id, Some(attachment.id))
        .await
        .unwrap();

    let (client_side, server_side) = tokio::io::duplex(64 * 1024);
    let (client_read, client_write) = tokio::io::split(client_side);
    let (server_read, server_write) = tokio::io::split(server_side);
    let client = swage_codex::AppServerClient::new(
        client_write,
        client_read,
        std::time::Duration::from_secs(2),
    );
    state.codex_supervisor = swage_codex::AppServerSupervisor::with_client(
        swage_codex::AppServerConfig::codex("/tmp/swage-codex-turn-scenario".into()),
        client,
    );
    let scenario = serde_json::json!({"keepOpen":true,"steps":[
        {
            "receive":{"method":"thread/start","params":{"permissions":"session","config":{
                "features":{"shell_tool":false},
                "permissions":{"session":{
                    "filesystem":{":root":"read",working_directory:"read"},
                    "network":{"enabled":false}
                }}
            }}},
            "send":[{"jsonrpc":"2.0","id":"$request_id","result":{"thread":{"id":"fake-thread"}}}]
        },
        {
            "receive":{"method":"turn/start"},
            "send":[
                {"jsonrpc":"2.0","id":"$request_id","result":{"turn":{"id":"fake-turn"}}},
                {"jsonrpc":"2.0","method":"item/agentMessage/delta","params":{"delta":"done"}},
                {"jsonrpc":"2.0","method":"turn/completed","params":{"turn":{"id":"fake-turn","status":"completed","error":null}}}
            ]
        }
    ]});
    let server = tokio::spawn(async move {
        swage_codex::fake::run_scenario(
            &scenario,
            tokio::io::BufReader::new(server_read),
            server_write,
        )
        .await
    });
    let (tx, mut rx) = mpsc::unbounded_channel();

    process_turn(
        &state,
        session_id,
        None,
        TurnInput::from("Hello Codex"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("a fresh Codex turn should complete under App Server sandbox policy");

    let events: Vec<ServerEvent> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ServerEvent::TurnComplete { .. })),
        "expected a completed Codex turn, got {events:?}"
    );
    let audit_events = state.storage.list_audit_events().await.unwrap();
    assert!(
        audit_events
            .iter()
            .all(|event| event.event_kind != "execution_isolation_degraded"),
        "App Server policy must not be recorded as degraded execution: {audit_events:?}"
    );
    server.abort();
    assert!(
        server
            .await
            .expect_err("fake App Server should be stopped after the turn")
            .is_cancelled()
    );
}

#[tokio::test]
async fn approved_sandbox_fallback_build_failure_clears_active_turn() {
    let (state, session_id) = make_state_with_config(vec![], sandboxed_turn_config()).await;
    state.fail_next_dispatcher_builds(2);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let approval_channels = Arc::clone(&state.approval_channels);
    let state_for_task = state.clone();
    let task = tokio::spawn(async move {
        process_turn(
            &state_for_task,
            session_id,
            None,
            "message".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    let approval_id = match crate::test_support::next_after_the_request(&mut rx)
        .await
        .expect("approval event should be sent")
    {
        ServerEvent::ApprovalRequired { approval_id, .. } => approval_id,
        other => panic!("expected ApprovalRequired, got: {other:?}"),
    };
    approval_channels
        .lock()
        .unwrap()
        .remove(&approval_id)
        .expect("approval channel should be registered")
        .send(swage_agent::ApprovalDecision {
            alternative: None,
            decision: swage_agent::approval::ApprovalDecisionValue::Approved,
            scope: swage_agent::approval::AnswerScope::Once,
            reason: None,
        })
        .expect("approval decision should be delivered");

    let error = task
        .await
        .expect("turn task should finish")
        .expect_err("the injected fallback dispatcher build must fail");
    assert!(
        error
            .to_string()
            .contains("injected dispatcher build failure"),
        "unexpected error: {error}"
    );
    assert!(
        !state.session_is_occupied(session_id).await,
        "fallback dispatcher failure must release the turn guard"
    );
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turns = state.storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns[0].state, TurnState::Failed);
}

#[tokio::test]
async fn approved_sandbox_degradation_resumes_to_tool_approval_and_completion() {
    let rounds = vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "fallback-echo".into(),
                name: "echo".into(),
                arguments: serde_json::json!({ "text": "continued without isolation" }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "The fallback turn completed.".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ];
    let (state, session_id) = make_state_with_approval_gated_echo(rounds).await;
    state.runtime_config.write().unwrap().sandbox.enabled = true;
    state.fail_next_dispatcher_builds(1);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let task_state = state.clone();
    let task = tokio::spawn(async move {
        process_turn(
            &task_state,
            session_id,
            None,
            TurnInput::from("Use echo after accepting degraded execution"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    let mut saw_degradation_approval = false;
    let mut saw_tool_approval = false;
    let mut saw_tool_start = false;
    let mut saw_tool_end = false;
    let mut saw_token = false;
    let mut saw_complete = false;
    while !saw_complete {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .expect("turn should continue emitting events after each approval")
            .expect("turn event channel should stay open until completion");
        match event {
            ServerEvent::ApprovalRequired {
                approval_id,
                subject: QuestionSubject::Unsandboxed,
                offered,
                tool_name,
                ..
            } => {
                assert_eq!(
                    offered,
                    [AnswerScope::Session],
                    "running without the sandbox is answered for the session"
                );
                assert!(
                    !saw_degradation_approval,
                    "the sandbox fallback should require one degradation approval"
                );
                assert_eq!(tool_name, None, "the fallback approval is not a tool call");
                saw_degradation_approval = true;
                state
                    .approval_channels
                    .lock()
                    .unwrap()
                    .remove(&approval_id)
                    .expect("degradation approval channel should be registered")
                    .send(swage_agent::ApprovalDecision {
                        alternative: None,
                        decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                        scope: swage_agent::approval::AnswerScope::Once,
                        reason: None,
                    })
                    .expect("degradation approval should resume the turn");
            }
            ServerEvent::ApprovalRequired {
                approval_id,
                subject: QuestionSubject::ToolCall { .. },
                tool_name,
                ..
            } => {
                assert!(
                    saw_degradation_approval,
                    "ordinary tool approval must follow the accepted degradation approval"
                );
                assert_eq!(tool_name.as_deref(), Some("echo"));
                saw_tool_approval = true;
                state
                    .approval_channels
                    .lock()
                    .unwrap()
                    .remove(&approval_id)
                    .expect("tool approval channel should be registered")
                    .send(swage_agent::ApprovalDecision {
                        alternative: None,
                        decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                        scope: swage_agent::approval::AnswerScope::Once,
                        reason: None,
                    })
                    .expect("tool approval should resume execution");
            }
            ServerEvent::ToolStart { tool, .. } if tool == "echo" => saw_tool_start = true,
            ServerEvent::ToolEnd { tool, status, .. } if tool == "echo" && status == "success" => {
                saw_tool_end = true
            }
            ServerEvent::Token { content } if content.contains("fallback turn completed") => {
                saw_token = true
            }
            ServerEvent::TurnComplete { .. } => saw_complete = true,
            ServerEvent::Error { message, .. } => panic!("fallback turn must not fail: {message}"),
            _ => {}
        }
    }

    task.await
        .expect("turn task should finish")
        .expect("accepted degradation should continue the turn");
    assert!(
        saw_tool_approval,
        "ordinary tool approval should be rendered"
    );
    assert!(saw_tool_start, "approved tool should execute");
    assert!(saw_tool_end, "tool execution should finish successfully");
    assert!(saw_token, "the final assistant output should stream");

    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turn = state
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(turn.state, TurnState::Completed);
    assert_eq!(
        turn.assistant_response.as_deref(),
        Some("The fallback turn completed."),
        "the assistant result should persist after the approved fallback"
    );
    let calls = state
        .storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1, "the approved echo call should persist");
    assert_eq!(calls[0].status.as_deref(), Some("success"));
}

#[tokio::test]
async fn attended_sandbox_failure_records_interactive_attendance() {
    let mut config = swage_config::ResolvedConfig::default();
    config.sandbox.enabled = false;
    let (state, session_id) = make_state_with_config(vec![], config).await;
    state.fail_next_dispatcher_builds(1);

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("disabled sandbox build failure should block the attended turn");

    let audit = state.storage.list_audit_events().await.unwrap();
    assert!(audit.iter().any(|event| {
        event.event_kind == "sandbox_setup_failed"
            && event.metadata["execution_context"] == "interactive turn"
    }));
    assert!(
        audit
            .iter()
            .all(|event| event.event_kind != "execution_isolation_degraded"),
        "a turn that did not run records no degraded execution"
    );
}

/// Every way of running with limits needs the sandbox for them, so each asks.
#[tokio::test]
async fn declined_unsandboxed_start_records_its_failure_without_claiming_execution() {
    use swage_protocol::client::permission::PermissionPreset;
    for preset in [
        PermissionPreset::Workspace,
        PermissionPreset::TakesWhatItNeeds,
        PermissionPreset::UnrestrictedButAsks,
    ] {
        check_a_declined_unsandboxed_start(preset).await;
    }
}

async fn check_a_declined_unsandboxed_start(
    preset: swage_protocol::client::permission::PermissionPreset,
) {
    let mut config = sandboxed_turn_config();
    config.permission_preset = preset;
    let (state, session_id) = make_state_with_config(vec![], config).await;
    state.fail_next_dispatcher_builds(1);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let approval_channels = Arc::clone(&state.approval_channels);
    let state_for_task = state.clone();
    let task = tokio::spawn(async move {
        process_turn(
            &state_for_task,
            session_id,
            None,
            "message".to_string(),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    let approval_id = match crate::test_support::next_after_the_request(&mut rx)
        .await
        .expect("approval event should be sent")
    {
        ServerEvent::ApprovalRequired { approval_id, .. } => approval_id,
        other => panic!("expected ApprovalRequired, got: {other:?}"),
    };
    let before_answer = state.storage.list_audit_events().await.unwrap();
    assert!(
        before_answer
            .iter()
            .all(|event| event.event_kind != "execution_isolation_degraded"),
        "nothing has run without the sandbox before the person answers"
    );
    assert!(
        before_answer
            .iter()
            .any(|event| event.event_kind == "sandbox_setup_failed")
    );
    approval_channels
        .lock()
        .unwrap()
        .remove(&approval_id)
        .expect("approval channel should be registered")
        .send(swage_agent::ApprovalDecision {
            alternative: None,
            decision: swage_agent::approval::ApprovalDecisionValue::Rejected,
            scope: swage_agent::approval::AnswerScope::Once,
            reason: None,
        })
        .expect("approval decision should be delivered");
    task.await
        .expect("turn task should finish")
        .expect_err("a declined unsandboxed start fails the turn");

    let audit = state.storage.list_audit_events().await.unwrap();
    assert!(
        audit
            .iter()
            .all(|event| event.event_kind != "execution_isolation_degraded"),
        "a declined start records no degraded execution"
    );
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turn = state
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(turn.state, TurnState::Failed);
    assert!(
        turn.failure_message
            .as_deref()
            .is_some_and(|message| message.contains("declined")),
        "the failed turn says why it did not run: {:?}",
        turn.failure_message
    );
}

#[tokio::test]
async fn an_unanswered_unsandboxed_question_that_expires_is_not_recorded_as_declined() {
    let mut config = sandboxed_turn_config();
    config.runtime.hitl.timeout = Some(0);
    config.runtime.hitl.timeout_policy = ApprovalTimeoutPolicy::Reject;
    let (state, session_id) = make_state_with_config(vec![], config).await;
    state.fail_next_dispatcher_builds(1);

    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "message".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect_err("an expired question under the reject policy fails the turn");

    let mut expired = false;
    while let Ok(event) = rx.try_recv() {
        expired |= matches!(event, ServerEvent::ApprovalExpired { .. });
    }
    assert!(expired, "the question expired unanswered");
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    let turn = state
        .storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .remove(0);
    assert_eq!(turn.state, TurnState::Failed);
    let message = turn.failure_message.unwrap_or_default();
    assert!(
        !message.contains("declined"),
        "nobody declined an unanswered question: {message}"
    );
    assert!(message.contains("unanswered"), "{message}");
    assert!(
        state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .all(|event| event.event_kind != "execution_isolation_degraded"),
        "nothing ran without the sandbox"
    );
}

#[tokio::test]
async fn unattended_sandbox_failure_records_unattended_attendance() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    state.fail_next_dispatcher_builds(1);
    let (tx, _rx) = mpsc::unbounded_channel();

    process_turn_with_composition(
        &state,
        session_id,
        None,
        "message".to_string(),
        Some(crate::turn_queue::TurnEventReader::new(
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )),
        None,
        None,
        None,
        crate::turn::TurnAuthority::New(None),
        TurnAttendance::Unattended,
        DispatchContextComposition::default(),
        None,
    )
    .await
    .expect_err("unattended degradation should fail closed");

    let audit = state.storage.list_audit_events().await.unwrap();
    assert!(audit.iter().any(|event| {
        event.event_kind == "sandbox_setup_failed"
            && event.metadata["execution_context"] == "unattended turn"
    }));
    assert!(
        audit
            .iter()
            .all(|event| event.event_kind != "execution_isolation_degraded"),
        "a refused unattended turn records no degraded execution"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sandbox_interrupt_expiry_publishes_the_recorded_ending() {
    use swage_storage::{AuditEventFilter, SessionStore, ThreadStore, TopicStore};

    let mut config = sandboxed_turn_config();
    config.runtime.hitl.timeout = Some(0);
    config.runtime.hitl.timeout_policy = ApprovalTimeoutPolicy::Interrupt;
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(swage_storage::fixtures::new_session(topic.id))
        .await
        .unwrap();
    let session_id = session.id;
    ThreadStore::create(
        &*storage,
        swage_storage::model::NewThread {
            session_id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let state = AppState::for_test(
        storage.clone(),
        storage,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        config,
        crate::tool::ToolDispatcher::allow_all([]),
        None,
    );
    state.fail_next_dispatcher_builds(1);
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let client_id = Uuid::new_v4();
    let mut input = TurnInput::text("wait for sandbox approval");
    input.client_id = Some(client_id);
    process_person_turn(&state, session_id, None, input)
        .await
        .unwrap();

    let mut ending = None;
    let mut request = None;
    while let Ok(event) = events.try_recv() {
        match event {
            ServerEvent::Cancelled { .. } => panic!("sandbox expiry published cancellation"),
            ServerEvent::TurnInterrupted {
                turn_id,
                code,
                message,
            } => {
                assert_eq!(code, "approval_timeout");
                assert!(ending.replace((turn_id, message)).is_none());
            }
            ServerEvent::RequestRecorded { message, .. } => {
                assert_eq!(message.client_id, Some(client_id));
                request = Some(message);
            }
            _ => {}
        }
    }
    let (turn_id, explanation) = ending.expect("the interrupted turn must reach the socket");
    let turn = state.storage.get_turn(turn_id).await.unwrap().unwrap();
    assert_eq!(turn.state, TurnState::Interrupted);
    assert_eq!(turn.failure_message.as_deref(), Some(explanation.as_str()));
    let audit = state
        .storage
        .list_audit_events_filtered(AuditEventFilter {
            entity_kind: Some("turn".into()),
            entity_id: Some(turn_id.to_string()),
            event_kind: Some("state_transition".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let interruption = audit
        .iter()
        .find(|event| event.metadata["to_state"] == "interrupted")
        .expect("the sandbox timeout interrupted the turn");
    assert_eq!(interruption.metadata["reason"], explanation);

    let request = request.expect("the recorded request must reach open views");
    assert_eq!(request.turn_id, Some(turn_id));
    assert_eq!(
        request.turn_state,
        crate::service::turn_state_to_wire(&turn.state)
    );
    assert_eq!(
        request.failure_message.as_deref(),
        Some(explanation.as_str())
    );
}

#[tokio::test]
async fn shutdown_during_unsandboxed_approval_reports_gateway_shutdown() {
    let mut config = sandboxed_turn_config();
    config.runtime.hitl.timeout = None;
    let (state, session_id) = make_state_with_config(vec![], config).await;
    state.fail_next_dispatcher_builds(1);
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;
    let turn_state = state.clone();
    let turn = tokio::spawn(async move {
        process_person_turn(
            &turn_state,
            session_id,
            None,
            TurnInput::text("wait for sandbox approval"),
        )
        .await
    });
    let approval_id = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let ServerEvent::ApprovalRequired {
                subject: QuestionSubject::Unsandboxed,
                approval_id,
                ..
            } = events.recv().await.expect("session event")
            {
                break approval_id;
            }
        }
    })
    .await
    .expect("the sandbox question reached the client");
    crate::shutdown::shutdown_active_turns(&state).await;
    turn.await.unwrap().unwrap();

    let question = state
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(question.state, swage_storage::ApprovalState::Expired);
    assert_eq!(
        question.decision_reason.as_deref(),
        Some(crate::shutdown::TURN_SHUTDOWN_REASON)
    );

    let mut ending = None;
    while let Ok(event) = events.try_recv() {
        match event {
            ServerEvent::TurnInterrupted {
                turn_id,
                code,
                message,
            } => {
                assert!(ending.replace((turn_id, code, message)).is_none());
            }
            ServerEvent::Cancelled { .. } => panic!("shutdown published cancellation"),
            _ => {}
        }
    }
    let (turn_id, code, message) = ending.expect("shutdown ending reached the client");
    assert_eq!(code, "gateway_shutdown");
    assert_eq!(message, crate::shutdown::TURN_SHUTDOWN_REASON);
    let recorded = state.storage.get_turn(turn_id).await.unwrap().unwrap();
    assert_eq!(recorded.state, TurnState::Interrupted);
    assert_eq!(recorded.failure_message.as_deref(), Some(message.as_str()));
}

#[tokio::test(flavor = "multi_thread")]
async fn sending_another_message_during_sandbox_approval_lets_turn_go_on() {
    let mut config = sandboxed_turn_config();
    config.runtime.hitl.timeout = Some(60);
    config.runtime.hitl.timeout_policy = ApprovalTimeoutPolicy::Interrupt;
    let chunks = vec![
        StreamChunk::Delta {
            content: "Handled the follow-up message.".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ];
    let (state, session_id) = make_state_with_config(chunks, config).await;
    // Fail only the first dispatcher build so turn 1 asks for unsandboxed
    // approval while the follow-up turn's dispatcher succeeds normally.
    state.fail_next_dispatcher_builds(1);
    let (listener, mut events) = mpsc::unbounded_channel();
    state.listen_to_session(session_id, listener).await;

    let turn_state = state.clone();
    let first_turn = tokio::spawn(async move {
        process_person_turn(
            &turn_state,
            session_id,
            None,
            TurnInput::text("first message waiting on sandbox"),
        )
        .await
    });

    let (approval_id, waiting_turn_id) =
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let ServerEvent::ApprovalRequired {
                    subject: QuestionSubject::Unsandboxed,
                    approval_id,
                    owner: swage_protocol::client::question::QuestionOwner::Turn(turn_id),
                    ..
                } = events.recv().await.expect("session event")
                {
                    break (approval_id, turn_id);
                }
            }
        })
        .await
        .expect("the sandbox question reached the client");

    // Simulate a second message arriving while turn 1 waits on the sandbox
    // question: queue it and let_go the holding turn, as websocket dispatch does.
    let thread = state
        .storage
        .list_by_session(session_id)
        .await
        .unwrap()
        .remove(0);
    crate::turn_queue::queue_input(
        &state,
        session_id,
        thread.id,
        TurnInput::text("second message"),
        Some(waiting_turn_id),
    )
    .await
    .unwrap();
    crate::question::waiting::let_go(&state, session_id, waiting_turn_id)
        .await
        .unwrap();

    first_turn
        .await
        .expect("turn task should join")
        .expect("superseding a sandbox wait must not fail the waiting turn");

    let recorded = state
        .storage
        .get_turn(waiting_turn_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recorded.state,
        TurnState::Completed,
        "superseded sandbox wait should settle cleanly rather than Failed or Interrupted"
    );
    let question = state
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(question.state, swage_storage::ApprovalState::Expired);
    assert_eq!(
        question.decision_reason.as_deref(),
        Some(swage_agent::approval::SUPERSEDED_BY_MESSAGE)
    );

    // Wait for the drained follow-up turn to finish and inspect all events.
    let mut saw_first_complete = false;
    let mut saw_second_complete = false;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !(saw_first_complete && saw_second_complete) {
            match events.recv().await.expect("session event") {
                ServerEvent::TurnFailed {
                    turn_id, message, ..
                } => {
                    panic!("superseded turn must not fail: turn={turn_id}, message={message}");
                }
                ServerEvent::TurnInterrupted {
                    turn_id, message, ..
                } => {
                    panic!("superseded turn must not interrupt: turn={turn_id}, message={message}");
                }
                ServerEvent::TurnComplete { turn_id, .. } => {
                    if turn_id == waiting_turn_id {
                        saw_first_complete = true;
                    } else {
                        saw_second_complete = true;
                    }
                }
                _ => {}
            }
        }
    })
    .await
    .expect("both the superseded turn and the queued follow-up turn should complete");

    assert!(
        state
            .storage
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .all(|event| event.event_kind != "execution_isolation_degraded"),
        "nothing may run outside the sandbox without an affirmative yes"
    );
}
