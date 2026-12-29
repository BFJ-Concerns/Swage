use std::sync::atomic::Ordering;
use std::time::Duration;

use swage_core::{StreamChunk, ToolReplayPart};
use swage_protocol::client::question::{
    AnswerScope, LocationAccess, QuestionSubject, RememberedAnswer, RememberedFor,
};
use swage_storage::model::ApprovalRequest;
use swage_storage::store::{ApprovalStore, ThreadStore, ToolCallStore, TurnStore};

use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{
    CapturingMultiRoundProvider, MockProvider, MockStorage, SwageHomeGuard, echo_tool,
    make_state_with_capturing_approval_gated_echo, make_state_with_provider_and_root,
};
use crate::turn::test_support::{location_question, tool_question};

#[tokio::test]
async fn attended_turn_prompts_and_records_rejected_granted_tool_call() {
    let rounds = vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "attended-rejection".into(),
                name: "echo".into(),
                arguments: serde_json::json!({ "text": "must not execute" }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "The operator rejected the call.".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ];
    let (state, session_id, captured) = make_state_with_capturing_approval_gated_echo(rounds).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task_state = state.clone();
    let task = tokio::spawn(async move {
        process_turn(
            &task_state,
            session_id,
            None,
            TurnInput::from("Use echo"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });

    let approval_id = loop {
        match rx.recv().await.expect("attended turn should emit events") {
            ServerEvent::ApprovalRequired { approval_id, .. } => break approval_id,
            _ => continue,
        }
    };
    state
        .approval_channels
        .lock()
        .unwrap()
        .remove(&approval_id)
        .expect("approval decision channel should be registered")
        .send(swage_agent::ApprovalDecision {
            alternative: None,
            decision: swage_agent::approval::ApprovalDecisionValue::Rejected,
            scope: swage_agent::approval::AnswerScope::Once,
            reason: Some("operator declined".into()),
        })
        .expect("rejection should be delivered");
    task.await
        .expect("turn task should finish")
        .expect("rejection should be returned to the model visibly");

    let approval = state
        .storage
        .get_approval(approval_id)
        .await
        .expect("approval lookup")
        .expect("approval row should remain recorded");
    assert_eq!(approval.state, ApprovalState::Rejected);
    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = state.storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let calls = state
        .storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status.as_deref(), Some("rejected"));
    let requests = captured.lock().unwrap();
    let model_feedback = requests
        .last()
        .into_iter()
        .flat_map(|request| &request.messages)
        .filter_map(|message| message.tool_replay())
        .flatten()
        .filter_map(|part| match part {
            ToolReplayPart::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } if call_id == "attended-rejection" => Some((content.as_str(), *is_error)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let expected_feedback =
        "The user denied this tool call. It did not run, and no approval is pending.";
    let stored_model_result = calls[0]
        .model_result
        .as_deref()
        .and_then(|result| serde_json::from_str::<serde_json::Value>(result).ok());
    assert_eq!(
        (
            stored_model_result
                .as_ref()
                .and_then(|result| result["preview"].as_str()),
            model_feedback,
        ),
        (Some(expected_feedback), vec![(expected_feedback, true)]),
        "the stored model result and the next provider request must expose the final user denial"
    );
}

/// Both routes read Pending before either can claim the waiter. The winning
/// settlement is held until the claim has been made, then released for delivery.
async fn concurrent_approval_decisions(websocket: [bool; 2]) {
    use crate::error::{Json, Path};
    use axum::{extract::State, response::IntoResponse};
    use swage_agent::approval::{AnswerScope, ApprovalDecisionValue};

    let storage = Arc::new(MockStorage::new());
    storage.pause_approved_writes.store(true, Ordering::SeqCst);
    let (provider, _) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "race-call".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text": "approved operation"}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let root = tempfile::tempdir().unwrap();
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(provider),
        storage.clone(),
        Some(root.path().to_path_buf()),
    )
    .await;
    let mut config = state.active_config();
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "echo".into(),
        )];
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let task_state = state.clone();
    let turn_task = tokio::spawn(async move {
        process_turn(
            &task_state,
            session_id,
            None,
            TurnInput::from("Use echo"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    let (approval_id, turn_id) = loop {
        if let ServerEvent::ApprovalRequired {
            approval_id,
            owner: swage_protocol::client::question::QuestionOwner::Turn(turn_id),
            ..
        } = rx.recv().await.unwrap()
        {
            break (approval_id, turn_id);
        }
    };
    *storage.approval_read_barrier.lock().unwrap() =
        Some((Arc::new(tokio::sync::Barrier::new(2)), 2));
    let mut decisions = Vec::new();
    for via_websocket in websocket {
        let state = state.clone();
        decisions.push(tokio::spawn(async move {
            if via_websocket {
                let (tx, mut rx) = mpsc::unbounded_channel();
                crate::websocket::dispatch_client_message(
                    &serde_json::json!({"type": "approval_decision", "approval_id": approval_id,
                        "decision": "approved"})
                    .to_string(),
                    &state,
                    session_id,
                    tx,
                    Arc::new(Mutex::new(SubscriptionState::new(true))),
                )
                .await;
                match rx.recv().await.unwrap() {
                    ServerEvent::ApprovalConfirmed { .. } => 200,
                    ServerEvent::ApprovalDecisionError { error, .. }
                        if error == "already_decided" =>
                    {
                        409
                    }
                    other => panic!("unexpected decision response: {other:?}"),
                }
            } else {
                match crate::handlers::approvals::decide_approval(
                    State(state),
                    crate::config_change::RouteCaller::default(),
                    Path(approval_id),
                    Json(crate::handlers::approvals::ApprovalDecisionRequest {
                        answer: swage_agent::ApprovalDecision {
                            alternative: None,
                            decision: ApprovalDecisionValue::Approved,
                            scope: AnswerScope::Once,
                            reason: None,
                        },
                        allow_after_all: false,
                    }),
                )
                .await
                {
                    Ok(response) => response.into_response().status().as_u16(),
                    Err(error) => error.into_response().status().as_u16(),
                }
            }
        }));
    }
    // Both requests read Pending at the barrier. Release the winning storage
    // write before awaiting its response: confirmation now follows settlement.
    storage.approved_write_started.notified().await;
    storage.pause_approved_writes.store(false, Ordering::SeqCst);
    storage.approved_write_release.notify_one();
    let mut statuses = Vec::new();
    for task in decisions {
        statuses.push(task.await.unwrap());
    }
    *storage.approval_read_barrier.lock().unwrap() = None;
    turn_task.await.unwrap().expect("approved turn completes");
    statuses.sort_unstable();
    let approval = storage.get_approval(approval_id).await.unwrap().unwrap();
    let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
    let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
    assert_eq!(
        (
            statuses,
            approval.state,
            turn.state,
            storage.interrupted_turn_writes.load(Ordering::SeqCst),
            calls
                .iter()
                .filter(|call| call.status.as_deref() == Some("success")
                    && call
                        .result
                        .as_deref()
                        .is_some_and(|result| result.contains("approved operation")))
                .count()
        ),
        (
            vec![200, 409],
            ApprovalState::Approved,
            TurnState::Completed,
            0,
            1
        ),
        "one decision must release exactly one real operation without expiring or interrupting it",
    );
}

#[tokio::test]
async fn approval_scope_concurrent_rest_decisions_release_one_operation() {
    tokio::time::timeout(
        Duration::from_secs(60),
        concurrent_approval_decisions([false, false]),
    )
    .await
    .expect("decision race must finish");
}

#[tokio::test]
async fn approval_scope_concurrent_websocket_decisions_release_one_operation() {
    tokio::time::timeout(
        Duration::from_secs(60),
        concurrent_approval_decisions([true, true]),
    )
    .await
    .expect("decision race must finish");
}

#[tokio::test]
async fn approval_scope_concurrent_rest_and_websocket_decisions_release_one_operation() {
    tokio::time::timeout(
        Duration::from_secs(60),
        concurrent_approval_decisions([false, true]),
    )
    .await
    .expect("decision race must finish");
}

/// The same barrier holds either the gateway's settlement or the agent's
/// settlement, depending on the delivery ordering. The timeout writer wins
/// while the receiver is still live; no wall-clock scheduling is involved.
async fn approval_scope_deadline_race(websocket: bool, scope: swage_agent::approval::AnswerScope) {
    use crate::error::{Json, Path};
    use axum::{extract::State, response::IntoResponse};
    use swage_agent::approval::ApprovalDecisionValue;

    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(MockProvider::new(vec![])),
        storage.clone(),
        Some(root.path().to_path_buf()),
    )
    .await;
    let thread = storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::AwaitingApproval,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let path = root.path().join("outside").to_string_lossy().into_owned();
    let approval = storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
            agent_id: "gateway".into(),
            subject: QuestionSubject::Location {
                path,
                access: LocationAccess::Write,
            },
            offered: vec![
                AnswerScope::Once,
                AnswerScope::Session,
                AnswerScope::Topic,
                AnswerScope::Everywhere,
            ],
            tool_name: Some("file_write".into()),
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow writing?".into(),
            context: None,
            timeout_at: Some(chrono::Utc::now() + chrono::Duration::minutes(5)),
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
            place: None,
        })
        .await
        .unwrap();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    state
        .approval_channels
        .lock()
        .unwrap()
        .insert(approval.id, sender.into());
    storage.pause_approved_writes.store(true, Ordering::SeqCst);
    let agent_storage = storage.clone();
    let agent = tokio::spawn(async move {
        if receiver.await.is_ok() {
            agent_storage
                .update_approval_state(approval.id, ApprovalState::Approved, None)
                .await
                .unwrap();
        }
    });
    let decision_state = state.clone();
    let decision = tokio::spawn(async move {
        if websocket {
            let (tx, mut rx) = mpsc::unbounded_channel();
            crate::websocket::dispatch_client_message(
                &serde_json::json!({"type":"approval_decision", "approval_id":approval.id, "decision":"approved", "scope":scope}).to_string(),
                &decision_state, session_id, tx, Arc::new(Mutex::new(SubscriptionState::new(true))),
            ).await;
            match rx.recv().await.unwrap() {
                ServerEvent::ApprovalConfirmed { .. } => 200,
                ServerEvent::ApprovalDecisionError { error, .. } if error == "already_decided" => {
                    409
                }
                other => panic!("unexpected response: {other:?}"),
            }
        } else {
            match crate::handlers::approvals::decide_approval(
                State(decision_state),
                crate::config_change::RouteCaller::default(),
                Path(approval.id),
                Json(crate::handlers::approvals::ApprovalDecisionRequest {
                    answer: swage_agent::ApprovalDecision {
                        alternative: None,
                        decision: ApprovalDecisionValue::Approved,
                        scope,
                        reason: None,
                    },
                    allow_after_all: false,
                }),
            )
            .await
            {
                Ok(response) => response.into_response().status().as_u16(),
                Err(error) => error.into_response().status().as_u16(),
            }
        }
    });
    storage.approved_write_started.notified().await;
    assert!(
        storage
            .update_approval_state(
                approval.id,
                ApprovalState::Expired,
                Some("approval timed out")
            )
            .await
            .unwrap()
    );
    storage.pause_approved_writes.store(false, Ordering::SeqCst);
    storage.approved_write_release.notify_one();
    let status = decision.await.unwrap();
    agent.await.unwrap();
    let row = storage.get_approval(approval.id).await.unwrap().unwrap();
    let remembered = storage.db.lock().await.remembered_answers.len();
    assert_eq!(
        (row.state, remembered, status),
        (ApprovalState::Expired, 0, 409),
        "expiry must win without remembering an answer or confirming the decision"
    );
}

/// A question waiting in a session with no topic, raised as the turn's gate
/// raises it: with the answers its subject offers there.
async fn waiting_question(
    subject: QuestionSubject,
) -> (
    AppState,
    Arc<MockStorage>,
    Uuid,
    ApprovalRequest,
    tokio::sync::oneshot::Receiver<swage_agent::ApprovalDecision>,
    tempfile::TempDir,
) {
    let root = tempfile::tempdir().unwrap();
    let storage = Arc::new(MockStorage::new());
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(MockProvider::new(vec![])),
        storage.clone(),
        Some(root.path().to_path_buf()),
    )
    .await;
    let thread = storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::AwaitingApproval,
            user_input: None,
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let place = crate::question::question_place(&state, session_id)
        .await
        .unwrap();
    assert_eq!(place.topic_id, None, "the fixture's session has no topic");
    let approval = storage
        .create_approval(NewApprovalRequest {
            alternatives: Vec::new(),
            owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
            agent_id: "gateway".into(),
            offered: subject.offered_scopes(&place),
            subject,
            tool_name: Some("file_read".into()),
            tool_arguments: None,
            hook_name: None,
            prompt: "Allow?".into(),
            context: None,
            timeout_at: Some(chrono::Utc::now() + chrono::Duration::minutes(5)),
            timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
            place: None,
        })
        .await
        .unwrap();
    let (sender, receiver) = tokio::sync::oneshot::channel();
    state
        .approval_channels
        .lock()
        .unwrap()
        .insert(approval.id, sender.into());
    (state, storage, session_id, approval, receiver, root)
}

#[tokio::test]
async fn an_answer_the_question_does_not_offer_is_refused_and_the_question_stays_open() {
    use crate::error::{Json, Path};
    use axum::extract::State;

    let (state, storage, _session_id, approval, _receiver, _root) =
        waiting_question(tool_question("shell")).await;

    let Err(refused) = crate::handlers::approvals::decide_approval(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(approval.id),
        Json(crate::handlers::approvals::ApprovalDecisionRequest {
            answer: swage_agent::ApprovalDecision {
                alternative: None,
                decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                scope: AnswerScope::Topic,
                reason: None,
            },
            allow_after_all: false,
        }),
    )
    .await
    else {
        panic!("an answer for a topic was accepted in a session with no topic");
    };
    assert!(
        refused.message().contains("does not offer"),
        "{}",
        refused.message()
    );
    assert_eq!(
        storage
            .get_approval(approval.id)
            .await
            .unwrap()
            .unwrap()
            .state,
        ApprovalState::Pending
    );
    assert!(storage.db.lock().await.remembered_answers.is_empty());

    crate::handlers::approvals::decide_approval(
        State(state),
        crate::config_change::RouteCaller::default(),
        Path(approval.id),
        Json(crate::handlers::approvals::ApprovalDecisionRequest {
            answer: swage_agent::ApprovalDecision {
                alternative: None,
                decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                scope: AnswerScope::Session,
                reason: None,
            },
            allow_after_all: false,
        }),
    )
    .await
    .expect("the refused answer left the question open for one it offers");
}

/// The worked kind, from the question to the remembered answer: a location
/// allowed for reading, for the session, is kept as that and covers nothing
/// else.
#[tokio::test]
async fn a_location_allowed_for_reading_is_remembered_with_that_access_alone() {
    use crate::error::{Json, Path};
    use axum::extract::State;

    let location = std::path::Path::new("/srv/outside");
    let (state, storage, session_id, approval, _receiver, _root) =
        waiting_question(location_question(location, LocationAccess::Read)).await;

    crate::handlers::approvals::decide_approval(
        State(state.clone()),
        crate::config_change::RouteCaller::default(),
        Path(approval.id),
        Json(crate::handlers::approvals::ApprovalDecisionRequest {
            answer: swage_agent::ApprovalDecision {
                alternative: None,
                decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                scope: AnswerScope::Session,
                reason: None,
            },
            allow_after_all: false,
        }),
    )
    .await
    .expect("the answer is taken");

    let kept = storage.db.lock().await.remembered_answers.clone();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].approval_id, Some(approval.id));
    assert_eq!(
        kept[0].answer,
        RememberedAnswer {
            subject: location_question(location, LocationAccess::Read),
            remembered_for: RememberedFor::Session { session_id },
            leaves_out: Vec::new(),
        }
    );

    let answers = crate::question::SessionAnswers::load(&state, session_id).await;
    assert!(answers.cover(&location_question(
        &location.join("notes"),
        LocationAccess::Read
    )));
    assert!(
        !answers.cover(&location_question(location, LocationAccess::Write)),
        "a later write to the location is asked about"
    );
    assert!(
        !answers.cover(&tool_question("shell")),
        "allowing a location leaves a tool's question in place"
    );
    let mut allowed_paths = Vec::new();
    append_remembered_write_locations(&mut allowed_paths, &answers, None);
    assert!(allowed_paths.is_empty());
}

#[tokio::test]
async fn approval_scope_deadline_race_refuses_rest_session_grant() {
    tokio::time::timeout(
        Duration::from_secs(20),
        approval_scope_deadline_race(false, swage_agent::approval::AnswerScope::Session),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn approval_scope_deadline_race_refuses_websocket_session_grant() {
    tokio::time::timeout(
        Duration::from_secs(20),
        approval_scope_deadline_race(true, swage_agent::approval::AnswerScope::Session),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn approval_scope_deadline_race_refuses_rest_topic_file_grant() {
    tokio::time::timeout(
        Duration::from_secs(20),
        approval_scope_deadline_race(false, swage_agent::approval::AnswerScope::Topic),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn approval_scope_deadline_race_refuses_websocket_everywhere_file_grant() {
    tokio::time::timeout(
        Duration::from_secs(20),
        approval_scope_deadline_race(true, swage_agent::approval::AnswerScope::Everywhere),
    )
    .await
    .unwrap();
}

async fn expired_live_waiter(check_turn: bool, websocket: bool) {
    use crate::error::{Json, Path};
    use axum::extract::State;
    let storage = Arc::new(MockStorage::new());
    let root = tempfile::tempdir().unwrap();
    let (provider, _) = CapturingMultiRoundProvider::new(vec![vec![
        StreamChunk::ToolUse {
            call_id: "expired-live".into(),
            name: "echo".into(),
            arguments: serde_json::json!({"text":"must not run"}),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]]);
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(provider),
        storage.clone(),
        Some(root.path().to_path_buf()),
    )
    .await;
    let mut config = state.active_config();
    config.runtime.hitl.timeout_policy = swage_core::ApprovalTimeoutPolicy::Reject;
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "echo".into(),
        )];
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
    );
    let (tx, mut rx) = mpsc::unbounded_channel();
    let turn_state = state.clone();
    let task = tokio::spawn(async move {
        process_turn(
            &turn_state,
            session_id,
            None,
            TurnInput::from("Use echo"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    let (approval_id, turn_id) = loop {
        if let ServerEvent::ApprovalRequired {
            approval_id,
            owner: swage_protocol::client::question::QuestionOwner::Turn(turn_id),
            ..
        } = rx.recv().await.unwrap()
        {
            break (approval_id, turn_id);
        }
    };
    storage
        .db
        .lock()
        .await
        .approvals
        .get_mut(&approval_id)
        .unwrap()
        .timeout_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
    let response_failed = if websocket {
        let (tx, mut rx) = mpsc::unbounded_channel();
        crate::websocket::dispatch_client_message(&serde_json::json!({"type":"approval_decision", "approval_id":approval_id, "decision":"approved", "scope":"everywhere"}).to_string(), &state, session_id, tx, Arc::new(Mutex::new(SubscriptionState::new(true)))).await;
        matches!(
            rx.recv().await,
            Some(ServerEvent::ApprovalDecisionError { .. })
        )
    } else {
        crate::handlers::approvals::decide_approval(
            State(state),
            crate::config_change::RouteCaller::default(),
            Path(approval_id),
            Json(crate::handlers::approvals::ApprovalDecisionRequest {
                answer: swage_agent::ApprovalDecision {
                    alternative: None,
                    decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                    scope: swage_agent::approval::AnswerScope::Topic,
                    reason: None,
                },
                allow_after_all: false,
            }),
        )
        .await
        .is_err()
    };
    assert!(response_failed);
    let _ = task.await.unwrap();
    if check_turn {
        assert_eq!(
            storage.get_turn(turn_id).await.unwrap().unwrap().state,
            TurnState::Completed,
            "expiring a live Reject-policy waiter must continue its turn"
        );
    } else {
        let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
        assert_eq!(
            (
                calls[0].status.as_deref(),
                calls[0]
                    .result
                    .as_deref()
                    .unwrap()
                    .contains("approval timed out")
            ),
            (Some("expired"), true),
            "expired gate must preserve expired tool feedback: {calls:?}"
        );
    }
}

#[tokio::test]
async fn approval_scope_expired_live_waiter_continues_turn() {
    Box::pin(expired_live_waiter(true, false)).await;
}

#[tokio::test]
async fn approval_scope_expired_live_waiter_records_expired_feedback() {
    Box::pin(expired_live_waiter(false, false)).await;
}

#[tokio::test]
async fn settlement_failed_approval_write_is_retryable_on_both_routes() {
    use crate::error::{Json, Path};
    use axum::extract::State;
    use swage_agent::approval::{AnswerScope, ApprovalDecisionValue};
    async fn send(state: AppState, session_id: Uuid, approval_id: Uuid, websocket: bool) -> bool {
        if websocket {
            let (tx, mut rx) = mpsc::unbounded_channel();
            crate::websocket::dispatch_client_message(&serde_json::json!({"type":"approval_decision","approval_id":approval_id,"decision":"approved"}).to_string(), &state, session_id, tx, Arc::new(Mutex::new(SubscriptionState::new(true)))).await;
            matches!(
                rx.recv().await.unwrap(),
                ServerEvent::ApprovalConfirmed { .. }
            )
        } else {
            crate::handlers::approvals::decide_approval(
                State(state),
                crate::config_change::RouteCaller::default(),
                Path(approval_id),
                Json(crate::handlers::approvals::ApprovalDecisionRequest {
                    answer: swage_agent::ApprovalDecision {
                        alternative: None,
                        decision: ApprovalDecisionValue::Approved,
                        scope: AnswerScope::Once,
                        reason: None,
                    },
                    allow_after_all: false,
                }),
            )
            .await
            .is_ok()
        }
    }
    for websocket in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let storage = Arc::new(MockStorage::new());
        let (state, session_id) = make_state_with_provider_and_root(
            Arc::new(MockProvider::new(vec![])),
            storage.clone(),
            Some(root.path().to_path_buf()),
        )
        .await;
        let thread = storage.list_by_session(session_id).await.unwrap().remove(0);
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "gateway".into(),
                state: TurnState::AwaitingApproval,
                user_input: None,
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let approval = storage
            .create_approval(NewApprovalRequest {
                alternatives: Vec::new(),
                owner: swage_protocol::client::question::QuestionOwner::Turn(turn.id),
                agent_id: "gateway".into(),
                subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                    tool: "echo".into(),
                    action: None,
                },
                offered: vec![swage_protocol::client::question::AnswerScope::Once],
                tool_name: Some("echo".into()),
                tool_arguments: None,
                hook_name: None,
                prompt: "Allow echo?".into(),
                context: None,
                timeout_at: Some(chrono::Utc::now() + chrono::Duration::minutes(5)),
                timeout_policy: swage_core::ApprovalTimeoutPolicy::Reject,
                place: None,
            })
            .await
            .unwrap();
        let (sender, mut receiver) = tokio::sync::oneshot::channel();
        state
            .approval_channels
            .lock()
            .unwrap()
            .insert(approval.id, sender.into());
        storage
            .fail_next_approval_write
            .store(true, Ordering::SeqCst);
        assert!(
            !send(state.clone(), session_id, approval.id, websocket).await,
            "failed write must not confirm"
        );
        assert!(
            matches!(
                receiver.try_recv(),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty)
            ),
            "failed settlement must keep the receiver open before its deadline"
        );
        assert!(
            send(state.clone(), session_id, approval.id, websocket).await,
            "retry must settle"
        );
        assert!(receiver.await.unwrap().is_approved());
    }
}

#[tokio::test]
async fn settlement_websocket_expiry_continues_a_reject_policy_turn() {
    Box::pin(expired_live_waiter(true, true)).await;
}

async fn approval_settlement_round_state(root: &std::path::Path) -> (AppState, Uuid) {
    let (provider, _) = CapturingMultiRoundProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "approval-call".into(),
                name: "echo".into(),
                arguments: serde_json::json!({"text":"approved output"}),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Finished".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ]);
    let (state, session_id) = make_state_with_provider_and_root(
        Arc::new(provider),
        Arc::new(MockStorage::new()),
        Some(root.to_path_buf()),
    )
    .await;
    let mut config = state.active_config();
    config.runtime.hitl.timeout = Some(1);
    config.runtime.hitl.timeout_policy = swage_core::ApprovalTimeoutPolicy::Interrupt;
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "echo".into(),
        )];
    state.replace_runtime(
        config,
        state.active_provider(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(echo_tool()) as Arc<dyn crate::tool::Tool>
        ]),
    );
    (state, session_id)
}

#[tokio::test]
async fn interrupt_policy_expiry_records_unexecuted_call_and_timeout_terminal_event() {
    let home = SwageHomeGuard::new();
    let (state, session_id) = approval_settlement_round_state(home.path()).await;
    let (tx, mut rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Use echo",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .unwrap();
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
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
    let conversation =
        crate::service::ConversationService::new(state.storage.clone(), state.topic_store.clone())
            .get_conversation(session_id)
            .await
            .unwrap();
    let expired = conversation.messages.last().unwrap();
    assert_eq!(
        expired.turn_state,
        Some(swage_protocol::client::conversation::TurnState::Interrupted)
    );
    assert!(
        expired
            .failure_message
            .as_deref()
            .is_some_and(|reason| reason.contains("approval timed out"))
    );
    let calls = state
        .storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .unwrap();
    let call = serde_json::to_value(&calls[0]).unwrap();
    let replay = super::history::rebuild_thread_history_messages(&*state.storage, thread.id)
        .await
        .unwrap();
    let mut failures = vec![];
    if turn.state.to_string() != "interrupted" {
        failures.push("turn must remain interrupted");
    }
    if call["status"] != "expired"
        || call["execution"]["stage"] != "not_started"
        || call["execution"]["completion"] != "not_run"
        || call["execution"]["outcome"] != "refused"
        || !calls[0]
            .result
            .as_deref()
            .unwrap_or("")
            .contains("approval timed out")
    {
        failures.push("stored call must be expired and known not executed");
    }
    if !events.iter().any(|e| matches!(e, ServerEvent::ToolEnd { status, result, .. } if status == "expired" && result.to_string().contains("approval timed out"))) {
        failures.push("live ToolEnd must report approval timeout expiry");
    }
    if events.iter().any(|e| matches!(e, ServerEvent::Cancelled { .. })) || !events.iter().any(|e| matches!(e, ServerEvent::Error { message, .. } if message.contains("approval timed out"))) {
        failures.push("live terminal event must name approval timeout, never Stop");
    }
    if !replay.iter().filter_map(ChatMessage::tool_replay).flatten().any(|part| matches!(part,
        swage_core::ToolReplayPart::ToolResult { content, is_error: true, .. } if content.contains("approval timed out") && !content.contains("stopped"))) {
        failures.push("replayed result must name expiry before execution");
    }
    assert!(
        failures.is_empty(),
        "{failures:?}\nstored={call}\nevents={events:?}\nreplay={replay:?}"
    );
}

/// A hook that has every call reviewed, as an installed one may.
struct ReviewEveryCall;

#[async_trait::async_trait]
impl swage_hook::Hook for ReviewEveryCall {
    fn name(&self) -> &str {
        "review-every-call"
    }

    async fn execute(&self, event: &swage_hook::HookEvent) -> swage_hook::HookOutcome {
        match event {
            swage_hook::HookEvent::PreToolUse { .. } => swage_hook::HookOutcome::RequestApproval {
                prompt: "The hook wants this looked at".into(),
                context: None,
                timeout: None,
            },
            _ => swage_hook::HookOutcome::Continue,
        }
    }
}

/// A hook's question about a call that enters a secret names the secret and
/// the page beneath the hook's own words, and a secret the page may not have
/// is refused with no question.
#[tokio::test(flavor = "multi_thread")]
async fn a_hooks_question_names_the_secret_and_none_is_asked_out_of_scope() {
    Box::pin(answer_browser_review(AnswerScope::Once, false)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mark_while_the_browser_answer_is_being_written_ends_even_a_one_off_yes() {
    for scope in [AnswerScope::Once, AnswerScope::Session] {
        Box::pin(answer_browser_review(scope, true)).await;
    }
}

async fn answer_browser_review(scope: AnswerScope, mark_during_write: bool) {
    let _key = crate::secret::tests::with_secret_env().await;
    let storage = Arc::new(MockStorage::new());
    let (mut state, session_id) =
        crate::test_support::make_state_with_storage(vec![], storage.clone()).await;
    let mut references = Vec::new();
    for (name, material_kind) in [("Main key", "provider_key"), ("Library card", "password")] {
        let secret = state
            .secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: name.into(),
                material_kind: material_kind.into(),
                owner_kind: "operator".into(),
                backend_kind: "managed".into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: Some(format!("the value of {name}")),
                details: Default::default(),
                external_reference: None,
            })
            .await
            .unwrap();
        references.push(secret.reference);
    }
    let mut rounds: Vec<_> = references
        .iter()
        .map(|reference| {
            vec![
                StreamChunk::ToolUse {
                    call_id: reference.clone(),
                    name: "secret_echo".into(),
                    arguments: serde_json::json!({ "secret": reference }),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]
        })
        .collect();
    rounds.push(vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    let mut hooks = swage_hook::HookRegistry::new();
    hooks.register(swage_hook::HookRegistration::new(Arc::new(ReviewEveryCall)));
    state.hook_registry = Some(Arc::new(hooks));
    state.replace_runtime(
        state.active_config(),
        Arc::new(crate::test_support::MultiRoundMockProvider::new(rounds)),
        crate::tool::ToolDispatcher::allow_all([
            Arc::new(crate::turn::test_support::SecretEchoTool) as Arc<dyn crate::tool::Tool>,
        ]),
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let task_state = state.clone();
    let task = tokio::spawn(async move {
        process_turn(
            &task_state,
            session_id,
            None,
            TurnInput::from("Sign in"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    let mut asked = Vec::new();
    while let Some(event) = rx.recv().await {
        let ServerEvent::ApprovalRequired {
            approval_id,
            subject,
            prompt,
            ..
        } = event
        else {
            continue;
        };
        let QuestionSubject::Secret { secret_id, .. } = &subject else {
            panic!("wrong question: {subject:?}");
        };
        let id = *secret_id;
        asked.push((subject, prompt));
        storage
            .pause_approved_writes
            .store(mark_during_write, Ordering::SeqCst);
        let answer = crate::handlers::approvals::decide_approval(
            axum::extract::State(state.clone()),
            crate::config_change::RouteCaller::default(),
            crate::error::Path(approval_id),
            crate::error::Json(crate::handlers::approvals::ApprovalDecisionRequest {
                answer: swage_agent::ApprovalDecision {
                    alternative: None,
                    decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                    scope,
                    reason: None,
                },
                allow_after_all: false,
            }),
        );
        let mark = async {
            if mark_during_write {
                storage.approved_write_started.notified().await;
                MarkLogin(state.clone(), id).mark().await;
                storage.pause_approved_writes.store(false, Ordering::SeqCst);
                storage.approved_write_release.notify_one();
            }
        };
        let (result, ()) = Box::pin(tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(Box::pin(answer), mark)
        }))
        .await
        .unwrap();
        if mark_during_write && !scope.is_once() {
            assert!(
                matches!(result, Err(error) if error.status() == axum::http::StatusCode::CONFLICT)
            );
        } else {
            result.expect("the answer was taken");
        }
    }
    task.await.expect("turn task").expect("the turn ends");

    let [(subject, prompt)] = asked.as_slice() else {
        panic!("one secret may go to the page, so one question is asked: {asked:?}");
    };
    assert!(
        matches!(subject, QuestionSubject::Secret { name, site, .. }
            if name == "Library card" && site == "https://example.org"),
        "{subject:?}"
    );
    assert!(
        prompt.starts_with("Let the assistant enter the secret “Library card”")
            && prompt.contains("\n\nThe hook wants this looked at")
            && prompt.contains("https://example.org/"),
        "{prompt}"
    );
    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = state.storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let calls = state
        .storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .unwrap();
    let statuses: Vec<_> = calls.iter().map(|call| call.status.as_deref()).collect();
    assert_eq!(statuses.len(), 2, "{calls:?}");
    assert_eq!(statuses[0], Some("error"));
    assert_eq!(
        statuses[1] == Some("success"),
        !mark_during_write,
        "{calls:?}"
    );
    assert!(storage.every_remembered_answer().await.unwrap().is_empty());
}

/// Marks the login it was made for, as the person would in Settings while the
/// turn goes on.
struct MarkLogin(AppState, Uuid);

#[async_trait::async_trait]
impl crate::tool::Tool for MarkLogin {
    fn name(&self) -> &str {
        "mark_login"
    }

    fn description(&self) -> &str {
        "marks a login"
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({ "type": "object" })
    }

    async fn execute(
        &self,
        _: serde_json::Value,
        _: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        self.mark().await;
        Ok(serde_json::json!({}))
    }
}

impl MarkLogin {
    async fn mark(&self) {
        self.0
            .secret_manager
            .change_secret(
                self.1,
                crate::secret::ChangeSecretRequest {
                    name: "Library card".into(),
                    details: swage_protocol::hosting::LoginDetails {
                        waits_for_yes: true,
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
    }
}

/// A turn begins with the answers kept by then. One forgotten since, as a mark
/// on the login has it, no longer lets the login into the page.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_marked_during_a_turn_is_entered_only_on_a_yes_given_since() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = crate::test_support::sqlite_state_with_session().await;
    state
        .storage
        .create(swage_storage::model::NewThread {
            session_id,
            agent_id: "gateway".into(),
        })
        .await
        .unwrap();
    let card = state
        .secret_manager
        .create_secret(crate::secret::CreateSecretRequest {
            name: "Library card".into(),
            material_kind: "password".into(),
            owner_kind: "operator".into(),
            backend_kind: "managed".into(),
            scope_kind: "global".into(),
            scope_id: None,
            metadata: None,
            value: Some("the-library-password".into()),
            external_reference: None,
            details: Default::default(),
        })
        .await
        .unwrap();
    state
        .storage
        .remember_answer(
            RememberedAnswer {
                subject: QuestionSubject::Secret {
                    secret_id: card.id,
                    name: "Library card".into(),
                    site: "https://example.org".into(),
                },
                remembered_for: RememberedFor::Everywhere,
                leaves_out: Vec::new(),
            },
            None,
        )
        .await
        .unwrap();
    let call = |call_id: &str, name: &str, arguments| {
        vec![
            StreamChunk::ToolUse {
                call_id: call_id.into(),
                name: name.into(),
                arguments,
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]
    };
    let enter = serde_json::json!({ "secret": card.reference });
    let rounds = vec![
        call("before", "secret_echo", enter.clone()),
        call("mark", "mark_login", serde_json::json!({})),
        call("after", "secret_echo", enter),
        vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ],
    ];
    let mut config = state.active_config();
    config.runtime.tools.permissions.require_approval =
        vec![swage_config::model::RequireApprovalEntry::Simple(
            "secret_echo".into(),
        )];
    state.replace_runtime(
        config,
        Arc::new(crate::test_support::MultiRoundMockProvider::new(rounds)),
        crate::tool::ToolDispatcher::allow_all([
            Arc::new(crate::turn::test_support::SecretEchoTool) as Arc<dyn crate::tool::Tool>,
            Arc::new(MarkLogin(state.clone(), card.id)),
        ]),
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let task_state = state.clone();
    let task = tokio::spawn(async move {
        process_turn(
            &task_state,
            session_id,
            None,
            TurnInput::from("Sign in"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    let mut asked = 0;
    while let Some(event) = rx.recv().await {
        let ServerEvent::ApprovalRequired { approval_id, .. } = event else {
            continue;
        };
        asked += 1;
        state
            .approval_channels
            .lock()
            .unwrap()
            .remove(&approval_id)
            .expect("the question waits for an answer")
            .send(swage_agent::ApprovalDecision {
                alternative: None,
                decision: swage_agent::approval::ApprovalDecisionValue::Rejected,
                scope: AnswerScope::Once,
                reason: None,
            })
            .expect("the answer is delivered");
    }
    task.await.expect("turn task").expect("the turn ends");
    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = state.storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let calls = state
        .storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .unwrap();
    let statuses: Vec<_> = calls.iter().map(|call| call.status.as_deref()).collect();
    assert_eq!(asked, 1, "{calls:?}");
    assert_eq!(statuses[..2], [Some("success"); 2], "{calls:?}");
    assert_ne!(statuses[2], Some("success"), "{calls:?}");
}

/// A login marked to wait for the person's yes is asked about as it would be
/// entered, though nothing else reviews the call, and the one beside it that
/// is not marked goes to its own site as it did.
#[tokio::test(flavor = "multi_thread")]
async fn a_marked_login_is_asked_about_before_it_is_entered() {
    let _key = crate::secret::tests::with_secret_env().await;
    let (state, session_id) = crate::test_support::make_state_with_session(vec![]).await;
    let mut rounds = Vec::new();
    for name in ["Bank", "Library card"] {
        let secret = state
            .secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: name.into(),
                material_kind: "password".into(),
                owner_kind: "operator".into(),
                backend_kind: "managed".into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: Some(format!("the value of {name}")),
                external_reference: None,
                details: swage_protocol::hosting::LoginDetails {
                    waits_for_yes: name == "Bank",
                    agents: Some(vec!["gateway".into()]),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        rounds.push(vec![
            StreamChunk::ToolUse {
                call_id: name.into(),
                name: "secret_echo".into(),
                arguments: serde_json::json!({ "secret": secret.reference }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]);
    }
    // Asked again in the same turn, it is asked about again: the no was for
    // the one time.
    rounds.insert(1, rounds[0].clone());
    rounds.push(vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]);
    state.replace_runtime(
        state.active_config(),
        Arc::new(crate::test_support::MultiRoundMockProvider::new(rounds)),
        crate::tool::ToolDispatcher::allow_all([
            Arc::new(crate::turn::test_support::SecretEchoTool) as Arc<dyn crate::tool::Tool>,
        ]),
    );

    let (tx, mut rx) = mpsc::unbounded_channel();
    let task_state = state.clone();
    let task = tokio::spawn(async move {
        process_turn(
            &task_state,
            session_id,
            None,
            TurnInput::from("Sign in"),
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
            None,
        )
        .await
    });
    let mut answers = [
        swage_agent::approval::ApprovalDecisionValue::Rejected,
        swage_agent::approval::ApprovalDecisionValue::Approved,
    ]
    .into_iter();
    while let Some(event) = rx.recv().await {
        let ServerEvent::ApprovalRequired {
            approval_id,
            subject,
            prompt,
            ..
        } = event
        else {
            continue;
        };
        assert!(
            matches!(&subject, QuestionSubject::Secret { name, .. } if name == "Bank"),
            "{subject:?}"
        );
        assert!(
            prompt.starts_with("Let the assistant enter the secret “Bank” on https://example.org?")
                && prompt.contains("This enters the secret"),
            "{prompt}"
        );
        state
            .approval_channels
            .lock()
            .unwrap()
            .remove(&approval_id)
            .expect("the question waits for an answer")
            .send(swage_agent::ApprovalDecision {
                alternative: None,
                decision: answers.next().expect("two questions are asked"),
                scope: AnswerScope::Once,
                reason: None,
            })
            .expect("the answer is delivered");
    }
    task.await.expect("turn task").expect("the turn ends");
    assert!(answers.next().is_none(), "two questions are asked");
    let thread = state.storage.list_by_session(session_id).await.unwrap()[0].clone();
    let turn = state.storage.list_turns_by_thread(thread.id).await.unwrap()[0].clone();
    let calls = state
        .storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .unwrap();
    let statuses: Vec<_> = calls.iter().map(|call| call.status.as_deref()).collect();
    assert_eq!(
        statuses,
        [Some("rejected"), Some("success"), Some("success")],
        "{calls:?}"
    );
}
