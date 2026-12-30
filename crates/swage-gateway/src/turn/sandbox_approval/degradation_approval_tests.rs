use std::sync::Arc;

use swage_protocol::client::question::RememberedFor;
use swage_storage::model::NewTurn;

use super::*;

use crate::test_support::make_state_with_session;
use crate::turn::test_support::remember_for_test;

#[tokio::test]
async fn sandbox_degradation_approval_uses_resolved_hitl_settings() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: threads[0].id,
            agent_id: "gateway".to_string(),
            state: TurnState::Pending,
            user_input: Some("hello".to_string()),
            parent_turn_id: None,
        })
        .await
        .unwrap();

    let mut turn_config = state.config.clone();
    turn_config.runtime.hitl.timeout = Some(7);
    turn_config.runtime.hitl.timeout_policy = swage_core::ApprovalTimeoutPolicy::Interrupt;
    let mut signals = state.broadcast.subscribe();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel_token = CancellationToken::new();
    let approval_channels = Arc::clone(&state.approval_channels);
    let state_for_task = state.clone();
    let task = tokio::spawn(async move {
        request_sandbox_degradation_approval(
            &state_for_task,
            SandboxDegradationApprovalRequest {
                config: &turn_config,
                ws_tx: &tx,
                session_id,
                turn_id: turn.id,
                agent_id: "gateway",
                prompt: "Sandbox setup failed. Approve unsandboxed execution?".to_string(),
                context: serde_json::json!({ "degradation": "unsandboxed_execution" }),
                cancel_token: &cancel_token,
                handed_on: None,
            },
        )
        .await
    });

    let approval_id = match rx.recv().await.expect("approval event should be sent") {
        ServerEvent::ApprovalRequired {
            approval_id,
            timeout_policy,
            ..
        } => {
            assert_eq!(timeout_policy, "interrupt");
            approval_id
        }
        other => panic!("expected ApprovalRequired, got: {other:?}"),
    };

    let approval = state
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .expect("approval should be stored");
    assert_eq!(
        approval.timeout_policy,
        swage_core::ApprovalTimeoutPolicy::Interrupt
    );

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

    let outcome = task
        .await
        .expect("approval task should finish")
        .expect("approval should succeed");
    assert_eq!(outcome, SandboxDegradationApproval::Approved);
    // Views of running work hear the request arrive and its answer.
    let session_signals = std::iter::from_fn(|| signals.try_recv().ok())
        .filter(|event| matches!(event, ServerEvent::SessionUpdated { session_id: id } if *id == session_id))
        .count();
    assert_eq!(
        session_signals, 2,
        "one signal for the request, one for its answer"
    );
}

#[tokio::test]
async fn running_unsandboxed_is_not_asked_again_in_a_session_that_allowed_it() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: threads[0].id,
            agent_id: "gateway".to_string(),
            state: TurnState::Pending,
            user_input: Some("hello".to_string()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    remember_for_test(
        &state,
        QuestionSubject::Unsandboxed,
        RememberedFor::Session { session_id },
    )
    .await;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let outcome = request_sandbox_degradation_approval(
        &state,
        SandboxDegradationApprovalRequest {
            config: &state.config,
            ws_tx: &tx,
            session_id,
            turn_id: turn.id,
            agent_id: "gateway",
            prompt: "Sandbox setup failed. Approve unsandboxed execution?".to_string(),
            context: serde_json::json!({ "degradation": "unsandboxed_execution" }),
            cancel_token: &CancellationToken::new(),
            handed_on: None,
        },
    )
    .await
    .expect("the remembered answer settles the question");

    assert_eq!(outcome, SandboxDegradationApproval::Approved);
    assert!(rx.try_recv().is_err(), "no question is put to the person");
    assert!(state.storage.list_all_pending().await.unwrap().is_empty());
}

#[tokio::test]
async fn sandbox_degradation_rejection_refuses_the_attended_fallback() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: threads[0].id,
            agent_id: "gateway".to_string(),
            state: TurnState::Pending,
            user_input: Some("hello".to_string()),
            parent_turn_id: None,
        })
        .await
        .unwrap();

    let turn_config = state.config.clone();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel_token = CancellationToken::new();
    let approval_channels = Arc::clone(&state.approval_channels);
    let state_for_task = state.clone();
    let task = tokio::spawn(async move {
        request_sandbox_degradation_approval(
            &state_for_task,
            SandboxDegradationApprovalRequest {
                config: &turn_config,
                ws_tx: &tx,
                session_id,
                turn_id: turn.id,
                agent_id: "gateway",
                prompt: "Sandbox setup failed. Approve unsandboxed execution?".to_string(),
                context: serde_json::json!({ "degradation": "unsandboxed_execution" }),
                cancel_token: &cancel_token,
                handed_on: None,
            },
        )
        .await
    });

    let approval_id = match rx.recv().await.expect("approval event should be sent") {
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
            decision: swage_agent::approval::ApprovalDecisionValue::Rejected,
            scope: swage_agent::approval::AnswerScope::Once,
            reason: Some("Keep isolation mandatory".into()),
        })
        .expect("rejection should be delivered");

    let outcome = task
        .await
        .expect("approval task should finish")
        .expect("rejection should be a resolved approval outcome");
    assert_eq!(outcome, SandboxDegradationApproval::Rejected);
}

#[tokio::test]
async fn sandbox_degradation_approval_preserves_cancelled_wait() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: threads[0].id,
            agent_id: "gateway".to_string(),
            state: TurnState::Pending,
            user_input: Some("hello".to_string()),
            parent_turn_id: None,
        })
        .await
        .unwrap();

    let turn_config = state.config.clone();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel_token = CancellationToken::new();
    let cancel_for_task = cancel_token.clone();
    let state_for_task = state.clone();
    let task = tokio::spawn(async move {
        request_sandbox_degradation_approval(
            &state_for_task,
            SandboxDegradationApprovalRequest {
                config: &turn_config,
                ws_tx: &tx,
                session_id,
                turn_id: turn.id,
                agent_id: "gateway",
                prompt: "Sandbox setup failed. Approve unsandboxed execution?".to_string(),
                context: serde_json::json!({ "degradation": "unsandboxed_execution" }),
                cancel_token: &cancel_for_task,
                handed_on: None,
            },
        )
        .await
    });

    match rx.recv().await.expect("approval event should be sent") {
        ServerEvent::ApprovalRequired { .. } => {}
        other => panic!("expected ApprovalRequired, got: {other:?}"),
    }

    cancel_token.cancel();

    let outcome = task
        .await
        .expect("approval task should finish")
        .expect("approval should complete as cancelled");
    assert_eq!(outcome, SandboxDegradationApproval::Cancelled);

    let stored_turn = state
        .storage
        .get_turn(turn.id)
        .await
        .unwrap()
        .expect("turn should exist");
    assert_eq!(stored_turn.state, TurnState::AwaitingApproval);
}

#[tokio::test]
async fn sandbox_degradation_timeout_interrupts_and_cleans_channel() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: threads[0].id,
            agent_id: "gateway".to_string(),
            state: TurnState::Pending,
            user_input: Some("hello".to_string()),
            parent_turn_id: None,
        })
        .await
        .unwrap();

    let mut turn_config = state.config.clone();
    turn_config.runtime.hitl.timeout = Some(0);
    turn_config.runtime.hitl.timeout_policy = ApprovalTimeoutPolicy::Interrupt;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel_token = CancellationToken::new();
    let state_for_task = state.clone();
    let task = tokio::spawn(async move {
        request_sandbox_degradation_approval(
            &state_for_task,
            SandboxDegradationApprovalRequest {
                config: &turn_config,
                ws_tx: &tx,
                session_id,
                turn_id: turn.id,
                agent_id: "gateway",
                prompt: "Sandbox setup failed. Approve unsandboxed execution?".to_string(),
                context: serde_json::json!({ "degradation": "unsandboxed_execution" }),
                cancel_token: &cancel_token,
                handed_on: None,
            },
        )
        .await
    });

    let approval_id = match rx.recv().await.expect("approval event should be sent") {
        ServerEvent::ApprovalRequired { approval_id, .. } => approval_id,
        other => panic!("expected ApprovalRequired, got: {other:?}"),
    };

    let outcome = task
        .await
        .expect("approval task should finish")
        .expect("approval should complete as interrupted");
    assert_eq!(outcome, SandboxDegradationApproval::Interrupted);

    assert!(
        state
            .approval_channels
            .lock()
            .unwrap()
            .get(&approval_id)
            .is_none(),
        "timed-out degradation approvals must not leave stale decision channels"
    );
    let approval = state
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .expect("approval should exist");
    assert_eq!(approval.state, ApprovalState::Expired);
}

#[tokio::test]
async fn let_go_supersedes_unsandboxed_wait_even_under_interrupt_policy() {
    let (state, session_id) = make_state_with_session(vec![]).await;
    let threads = state.storage.list_by_session(session_id).await.unwrap();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: threads[0].id,
            agent_id: "gateway".to_string(),
            state: TurnState::Pending,
            user_input: Some("hello".to_string()),
            parent_turn_id: None,
        })
        .await
        .unwrap();

    let mut turn_config = state.config.clone();
    turn_config.runtime.hitl.timeout = Some(60);
    turn_config.runtime.hitl.timeout_policy = ApprovalTimeoutPolicy::Interrupt;

    let (tx, mut rx) = mpsc::unbounded_channel();
    let cancel_token = CancellationToken::new();
    let state_for_task = state.clone();
    let task = tokio::spawn(async move {
        request_sandbox_degradation_approval(
            &state_for_task,
            SandboxDegradationApprovalRequest {
                config: &turn_config,
                ws_tx: &tx,
                session_id,
                turn_id: turn.id,
                agent_id: "gateway",
                prompt: "Sandbox setup failed. Approve unsandboxed execution?".to_string(),
                context: serde_json::json!({ "degradation": "unsandboxed_execution" }),
                cancel_token: &cancel_token,
                handed_on: None,
            },
        )
        .await
    });

    let approval_id = match rx.recv().await.expect("approval event should be sent") {
        ServerEvent::ApprovalRequired { approval_id, .. } => approval_id,
        other => panic!("expected ApprovalRequired, got: {other:?}"),
    };

    crate::question::waiting::let_go(&state, session_id, turn.id)
        .await
        .unwrap();

    let outcome = task
        .await
        .expect("approval task should finish")
        .expect("superseding should resolve cleanly");
    assert_eq!(outcome, SandboxDegradationApproval::Superseded);

    let approval = state
        .storage
        .get_approval(approval_id)
        .await
        .unwrap()
        .expect("approval should exist");
    assert_eq!(approval.state, ApprovalState::Expired);
    assert_eq!(
        approval.decision_reason.as_deref(),
        Some(swage_agent::approval::SUPERSEDED_BY_MESSAGE)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_question_can_be_answered_as_soon_as_it_is_stored() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let session = swage_storage::SessionStore::create_session(
        storage.as_ref(),
        swage_storage::fixtures::new_session(
            swage_storage::TopicStore::general_scope(storage.as_ref())
                .await
                .unwrap()
                .id,
        ),
    )
    .await
    .unwrap();
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::TopicStore>,
        Arc::new(crate::test_support::MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    let thread = swage_storage::ThreadStore::create(
        storage.as_ref(),
        swage_storage::model::NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let turn = state
        .storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "gateway".into(),
            state: TurnState::Pending,
            user_input: Some("hello".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    crate::test_support::refuse_unanswerable_questions(&storage, &state).await;

    let (tx, _rx) = mpsc::unbounded_channel();
    let cancel_token = CancellationToken::new();
    let asked = request_sandbox_degradation_approval(
        &state,
        SandboxDegradationApprovalRequest {
            config: &state.config,
            ws_tx: &tx,
            session_id: session.id,
            turn_id: turn.id,
            agent_id: "gateway",
            prompt: "Approve unsandboxed execution?".into(),
            context: serde_json::json!({}),
            cancel_token: &cancel_token,
            handed_on: None,
        },
    );
    let answered = async {
        let question = crate::test_support::observe_until(async || {
            state.storage.list_all_pending().await.unwrap().pop()
        })
        .await
        .expect("the question is stored");
        crate::approval_scope::decide_approval(
            &state,
            &question,
            swage_agent::ApprovalDecision {
                alternative: None,
                decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                scope: question.offered[0],
                reason: None,
            },
        )
        .await
        .expect("the answer is taken");
    };
    let (outcome, ()) = tokio::join!(asked, answered);
    assert_eq!(outcome.unwrap(), SandboxDegradationApproval::Approved);
}
