use std::sync::Arc;

use async_trait::async_trait;
use swage_hook::{Hook, HookEvent, HookOutcome, HookRegistration, HookRegistry};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewSession, NewThread, NewTurn, TurnState};
use swage_storage::store::{MessageStore, SessionStore, ThreadStore, TopicStore, TurnStore};

use super::*;

use crate::test_support::{MockProvider, MockStorage};

#[test]
fn delegation_result_renders_response_and_structured_output() {
    let message = swage_storage::model::AgentMessage {
        topic_id: None,
        expires_at_ms: None,
        id: Uuid::new_v4(),
        sender_agent_id: "researcher".into(),
        recipient_agent_id: "gateway".into(),
        kind: swage_core::MessageKind::Result,
        correlation_id: Some(Uuid::new_v4()),
        payload: serde_json::json!({
            "response": "Gathered 3 sources.",
            "structured_output": {"sources": 3},
            "input_tokens": 10,
            "output_tokens": 20,
        }),
        status: swage_core::MessageStatus::Pending,
        failure_reason: None,
        created_at: chrono::Utc::now(),
        delivered_at: None,
    };

    let rendered = render_delegation_result(&message);
    assert!(rendered.contains("researcher"));
    assert!(rendered.contains("Gathered 3 sources."));
    assert!(rendered.contains("\"sources\": 3"));
}

#[test]
fn delegation_result_renders_failure_and_unknown_shapes() {
    let base = |payload| swage_storage::model::AgentMessage {
        topic_id: None,
        expires_at_ms: None,
        id: Uuid::new_v4(),
        sender_agent_id: "researcher".into(),
        recipient_agent_id: "gateway".into(),
        kind: swage_core::MessageKind::Result,
        correlation_id: None,
        payload,
        status: swage_core::MessageStatus::Pending,
        failure_reason: None,
        created_at: chrono::Utc::now(),
        delivered_at: None,
    };

    let failed = render_delegation_result(&base(serde_json::json!({"error": "budget exhausted"})));
    assert!(failed.contains("failed"));
    assert!(failed.contains("budget exhausted"));

    // An unrecognised payload is still delivered, never dropped.
    let unknown = render_delegation_result(&base(serde_json::json!({"verdict": "unclear"})));
    assert!(unknown.contains("verdict"));
}

/// A child's result is read from its fate, the error before any text it
/// carries: a refusal that carried text reads as refused, a failure as
/// failed, and only a result with no error as completed.
#[tokio::test]
async fn a_delegation_result_reads_its_fate_before_its_text() {
    use swage_core::MessageKind;
    use swage_storage::model::NewAgentMessage;
    use swage_storage::store::AgentMessageStore;

    let storage = MockStorage::new();
    let result = async |mut payload: serde_json::Value| {
        payload["child_name"] = "gauge".into();
        storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "worker".to_string(),
                recipient_agent_id: "lead".to_string(),
                kind: MessageKind::Result,
                correlation_id: Some(Uuid::new_v4()),
                payload,
            })
            .await
            .unwrap()
    };
    let refused = result(serde_json::json!({
        "error": "the delegated agent refused the task",
        "refused": true,
        "response": "I will not do that.",
    }))
    .await;
    let rendered = render_delegation_result(&refused);
    assert!(
        rendered.starts_with(
            "Delegated agent worker (child \"gauge\") refused the task:\nI will not do that."
        ),
        "{rendered}"
    );
    let failed =
        result(serde_json::json!({ "error": "the tool broke", "response": "partial" })).await;
    let rendered = render_delegation_result(&failed);
    assert!(
        rendered.starts_with(
            "Delegated agent worker (child \"gauge\") failed: the tool broke:\npartial"
        ),
        "{rendered}"
    );
    let stopped =
        result(serde_json::json!({ "error": swage_agent::STOPPED_DELEGATE, "stopped": true }))
            .await;
    let rendered = render_delegation_result(&stopped);
    assert!(
        rendered.starts_with("Delegated agent worker (child \"gauge\") was stopped."),
        "{rendered}"
    );
    assert!(!rendered.contains("failed"), "{rendered}");
    let completed = result(serde_json::json!({ "response": "done" })).await;
    assert!(
        render_delegation_result(&completed)
            .starts_with("Delegated agent worker (child \"gauge\") completed:\ndone")
    );
}

/// A child's Result readdressed to its parent's session after a restart is
/// delivered by that session's next turn and by no other session of the
/// same agent: the other session's turn leaves it in the mailbox.
/// A recovered Result names the parent's thread as well as its session: a
/// sibling thread of the same session turning first — a queued message on
/// it drains before the continuation — takes nothing, and the parent's
/// thread takes it.
#[tokio::test]
async fn a_readdressed_result_is_delivered_only_on_the_parents_thread() {
    use swage_core::{MessageKind, MessageStatus};
    use swage_storage::model::NewAgentMessage;
    use swage_storage::store::AgentMessageStore;

    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(NewSession {
            agent_id: "lead".to_string(),
            ..new_session(topic.id)
        })
        .await
        .unwrap();
    let mut threads = Vec::new();
    for _ in 0..2 {
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "lead".to_string(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "lead".to_string(),
                state: TurnState::Pending,
                user_input: Some("next".to_string()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        threads.push((thread.id, turn.id));
    }
    let (parent_thread, parent_turn) = threads[0];
    let (sibling_thread, sibling_turn) = threads[1];
    let delegate = storage
        .create_agent_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "lead".to_string(),
            recipient_agent_id: "scout".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({ "task": "work" }),
        })
        .await
        .unwrap();
    let result = storage
        .create_agent_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "scout".to_string(),
            recipient_agent_id: "lead".to_string(),
            kind: MessageKind::Result,
            correlation_id: Some(delegate.id),
            payload: serde_json::json!({
                "response": "Scouted.",
                "parent_session_id": session.id,
                "parent_thread_id": parent_thread,
            }),
        })
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );

    deliver_detached_results(
        &state,
        session.id,
        "lead",
        sibling_thread,
        DeliveryPoint::Turn(sibling_turn),
    )
    .await
    .unwrap();
    assert!(
        storage
            .list_messages_by_thread(sibling_thread)
            .await
            .unwrap()
            .is_empty(),
        "the sibling thread's turn takes nothing"
    );
    assert_eq!(
        storage
            .get_agent_message(result.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MessageStatus::Pending
    );

    deliver_detached_results(
        &state,
        session.id,
        "lead",
        parent_thread,
        DeliveryPoint::Turn(parent_turn),
    )
    .await
    .unwrap();
    let delivered = storage
        .list_messages_by_thread(parent_thread)
        .await
        .unwrap();
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert!(delivered[0].content.contains("Scouted."));
    assert_eq!(
        storage
            .get_agent_message(result.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MessageStatus::Delivered
    );
}

/// A Result carried from the mailbox into a thread is put to the same
/// delivery hooks as one handed straight to its parent: a receive hook
/// that blocks it fails it with the reason, nothing of it enters the
/// thread, and the thread is told the result was blocked.
#[tokio::test]
async fn a_mailbox_result_a_receive_hook_blocks_is_failed_and_named_not_delivered() {
    use swage_core::{MessageKind, MessageStatus};
    use swage_storage::model::NewAgentMessage;
    use swage_storage::store::AgentMessageStore;

    struct BlockResultReceipt;

    #[async_trait]
    impl Hook for BlockResultReceipt {
        fn name(&self) -> &str {
            "block-result-receipt"
        }

        async fn execute(&self, event: &HookEvent) -> HookOutcome {
            match event {
                HookEvent::MessageReceive { kind, .. } if kind == "result" => {
                    HookOutcome::Block("results from scouts are quarantined".into())
                }
                _ => HookOutcome::Continue,
            }
        }
    }

    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.unwrap();
    let session = storage
        .create_session(NewSession {
            agent_id: "lead".to_string(),
            ..new_session(topic.id)
        })
        .await
        .unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "lead".to_string(),
        },
    )
    .await
    .unwrap();
    let turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "lead".to_string(),
            state: TurnState::Pending,
            user_input: Some("next".to_string()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let delegate = storage
        .create_agent_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "lead".to_string(),
            recipient_agent_id: "scout".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({ "task": "work" }),
        })
        .await
        .unwrap();
    let result = storage
        .create_agent_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "scout".to_string(),
            recipient_agent_id: "lead".to_string(),
            kind: MessageKind::Result,
            correlation_id: Some(delegate.id),
            payload: serde_json::json!({ "response": "The quarantined text." }),
        })
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let mut state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let mut hook_registry = HookRegistry::new();
    hook_registry.register(HookRegistration::new(Arc::new(BlockResultReceipt)));
    state.hook_registry = Some(Arc::new(hook_registry));

    deliver_detached_results(
        &state,
        session.id,
        "lead",
        thread.id,
        DeliveryPoint::Turn(turn.id),
    )
    .await
    .unwrap();

    let delivered = storage.list_messages_by_thread(thread.id).await.unwrap();
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert_eq!(
        delivered[0].origin,
        swage_storage::MessageOrigin::Delegation
    );
    assert!(
        delivered[0].content.contains("scout (task ")
            && delivered[0]
                .content
                .contains("was blocked before delivery (results from scouts are quarantined)"),
        "{}",
        delivered[0].content
    );
    assert!(!delivered[0].content.contains("The quarantined text."));
    let blocked = storage.get_agent_message(result.id).await.unwrap().unwrap();
    assert_eq!(blocked.status, MessageStatus::Failed);
    assert_eq!(
        blocked.failure_reason.as_deref(),
        Some("results from scouts are quarantined")
    );
    // Nothing waits: a second turn delivers nothing more.
    deliver_detached_results(
        &state,
        session.id,
        "lead",
        thread.id,
        DeliveryPoint::Turn(turn.id),
    )
    .await
    .unwrap();
    assert_eq!(
        storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn a_readdressed_result_is_delivered_only_in_the_parents_session() {
    use swage_core::{MessageKind, MessageStatus};
    use swage_storage::model::NewAgentMessage;
    use swage_storage::store::AgentMessageStore;

    let storage = Arc::new(MockStorage::new());
    let topic = storage.general_scope().await.unwrap();
    let mut sessions = Vec::new();
    for _ in 0..2 {
        let session = storage
            .create_session(NewSession {
                agent_id: "lead".to_string(),
                ..new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: "lead".to_string(),
            },
        )
        .await
        .unwrap();
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "lead".to_string(),
                state: TurnState::Pending,
                user_input: Some("next".to_string()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        sessions.push((session.id, thread.id, turn.id));
    }
    let (parent_session, parent_thread, parent_turn) = sessions[0];
    let (other_session, other_thread, other_turn) = sessions[1];
    let delegate = storage
        .create_agent_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "lead".to_string(),
            recipient_agent_id: "scout".to_string(),
            kind: MessageKind::Delegate,
            correlation_id: None,
            payload: serde_json::json!({ "task": "work" }),
        })
        .await
        .unwrap();
    let result = storage
        .create_agent_message(NewAgentMessage {
            topic_id: None,
            lifetime_secs: 86_400,
            sender_agent_id: "scout".to_string(),
            recipient_agent_id: "lead".to_string(),
            kind: MessageKind::Result,
            correlation_id: Some(delegate.id),
            payload: serde_json::json!({
                "response": "Scouted.",
                "parent_session_id": parent_session,
            }),
        })
        .await
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );

    deliver_detached_results(
        &state,
        other_session,
        "lead",
        other_thread,
        DeliveryPoint::Turn(other_turn),
    )
    .await
    .unwrap();
    assert!(
        storage
            .list_messages_by_thread(other_thread)
            .await
            .unwrap()
            .is_empty(),
        "the other session's turn takes nothing"
    );
    assert_eq!(
        storage
            .get_agent_message(result.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MessageStatus::Pending
    );

    deliver_detached_results(
        &state,
        parent_session,
        "lead",
        parent_thread,
        DeliveryPoint::Turn(parent_turn),
    )
    .await
    .unwrap();
    let delivered = storage
        .list_messages_by_thread(parent_thread)
        .await
        .unwrap();
    assert_eq!(delivered.len(), 1, "{delivered:?}");
    assert!(delivered[0].content.contains("Scouted."));
    assert_eq!(
        storage
            .get_agent_message(result.id)
            .await
            .unwrap()
            .unwrap()
            .status,
        MessageStatus::Delivered
    );
}

/// A child's result can arrive well after its turn ended — its end hooks run
/// first — and so after replies delivered in between, while a later turn
/// runs. Wherever it is delivered, its notice is attached to the first of the
/// parent's turns that ended after the child did; one that ended after every
/// ended turn is left to the running turn's end, or stands on its own when
/// nothing runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_late_result_is_attached_to_the_first_reply_that_ended_after_its_child() {
    use swage_core::MessageKind;
    use swage_storage::model::NewAgentMessage;
    use swage_storage::store::AgentMessageStore;

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let new_turn = async |thread_id: Uuid, agent: &str| {
        storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: agent.to_string(),
                state: TurnState::Processing,
                user_input: Some("work".to_string()),
                parent_turn_id: None,
            })
            .await
            .unwrap()
            .id
    };
    let new_thread = async |agent: &str| {
        let session = storage
            .create_session(NewSession {
                agent_id: agent.to_string(),
                ..new_session(topic.id)
            })
            .await
            .unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: agent.to_string(),
            },
        )
        .await
        .unwrap();
        (session.id, thread.id)
    };
    let end = async |turn_id: Uuid| {
        storage
            .update_turn_state(turn_id, TurnState::Completed)
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    };
    let (parent_session, parent_thread) = new_thread("lead").await;
    let first_turn = new_turn(parent_thread, "lead").await;
    let mut children = Vec::new();
    for _ in 0..3 {
        let (_, child_thread) = new_thread("scout").await;
        children.push((child_thread, new_turn(child_thread, "scout").await));
    }
    let [
        (early_thread, early_turn),
        (during_thread, during_turn),
        (after_thread, after_turn),
    ] = children[..]
    else {
        unreachable!()
    };
    let result_of = async |(child_thread, child_turn): (Uuid, Uuid), answer: &str| {
        let delegate = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "lead".to_string(),
                recipient_agent_id: "scout".to_string(),
                kind: MessageKind::Delegate,
                correlation_id: None,
                payload: serde_json::json!({ "task": "work" }),
            })
            .await
            .unwrap();
        storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "scout".to_string(),
                recipient_agent_id: "lead".to_string(),
                kind: MessageKind::Result,
                correlation_id: Some(delegate.id),
                payload: serde_json::json!({
                    "response": answer,
                    "child_thread_id": child_thread,
                    "child_turn_id": child_turn,
                    "parent_session_id": parent_session,
                    "parent_thread_id": parent_thread,
                }),
            })
            .await
            .unwrap();
    };
    let root = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(MockProvider::new(vec![])) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let notice_of = async |answer: &str| {
        let notices: Vec<_> = storage
            .list_messages_by_thread(parent_thread)
            .await
            .unwrap()
            .into_iter()
            .filter(|message| {
                message.origin == swage_storage::MessageOrigin::Delegation
                    && message.content.contains(answer)
            })
            .map(|message| message.turn_id)
            .collect();
        assert!(notices.len() <= 1, "{answer} is reported once: {notices:?}");
        notices.first().copied()
    };

    // While a turn (`follow_up`) is running on the parent thread, `deliver_on_arrival`
    // leaves pending Results in the mailbox so the running turn's RequestInputs
    // delivers them before its next model request rather than silently attaching
    // them to an older ended turn.
    end(early_turn).await;
    end(first_turn).await;
    let follow_up = new_turn(parent_thread, "lead").await;
    new_turn(early_thread, "scout").await;
    end(during_turn).await;
    result_of((early_thread, early_turn), "Early answer.").await;
    result_of((during_thread, during_turn), "During answer.").await;
    deliver_on_arrival(&state, parent_thread).await.unwrap();
    assert_eq!(
        notice_of("Early answer.").await,
        None,
        "a running turn keeps pending results in the mailbox for its next request"
    );
    assert_eq!(
        notice_of("During answer.").await,
        None,
        "a child that ended during the follow-up waits for the turn"
    );

    // Explicitly delivering at `DeliveryPoint::Turn(follow_up)` attaches each
    // pending result to the first reply that ended after its child.
    end(follow_up).await;
    deliver_detached_results(
        &state,
        parent_session,
        "lead",
        parent_thread,
        DeliveryPoint::Turn(follow_up),
    )
    .await
    .unwrap();
    assert_eq!(notice_of("Early answer.").await, Some(Some(first_turn)));
    assert_eq!(notice_of("During answer.").await, Some(Some(follow_up)));

    // On an idle direct conversation, an arriving result queues a wake-up
    // turn rather than standing orphaned without waking the agent. On a
    // person-stopped session, it records a passive notice without waking.
    state.active_helpers.cancel_for_session(parent_session);
    end(after_turn).await;
    result_of((after_thread, after_turn), "After answer.").await;
    deliver_on_arrival(&state, parent_thread).await.unwrap();
    assert_eq!(notice_of("After answer.").await, Some(None));
    deliver_on_arrival(&state, parent_thread).await.unwrap();
    assert_eq!(notice_of("Early answer.").await, Some(Some(first_turn)));
}

#[tokio::test(flavor = "multi_thread")]
async fn workflow_notices_survive_a_stop_and_report_the_ending_once_to_the_starting_thread() {
    use swage_storage::WorkflowStore;
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = async || {
        ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap()
        .id
    };
    let original = thread().await;
    let sibling = thread().await;
    let root = tempfile::tempdir().unwrap();
    let state = AppState::new_with_config_root(
        storage.clone(),
        storage.clone(),
        Arc::new(MockProvider::new(vec![])),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
        root.path().to_path_buf(),
    );
    let mut signals = state.broadcast.subscribe();
    let mut seen = 0;
    for (reply, ending) in [
        (TurnState::Cancelled, "cancelled"),
        (TurnState::Completed, "failed"),
        (TurnState::Completed, "completed"),
    ] {
        let turn = storage
            .create_turn(NewTurn {
                thread_id: original,
                agent_id: session.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some("Research".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let run = storage
            .create_workflow_run_for_turn(
                swage_storage::NewWorkflowRun {
                    dispatching_session_id: Some(session.id),
                    inline_workflow_name: Some("Sweep".into()),
                    args: serde_json::json!({ "question": "Which birds sing at night?" }),
                    ..swage_storage::fixtures::new_workflow_run(topic.id)
                },
                Some(turn.id),
            )
            .await
            .unwrap();
        deliver_workflow_arrivals(&state, Some(run.id)).await;
        assert_eq!(
            storage
                .list_messages_by_thread(original)
                .await
                .unwrap()
                .len(),
            seen
        );
        storage
            .update_turn_state(turn.id, reply.clone())
            .await
            .unwrap();
        deliver_on_arrival(&state, sibling).await.unwrap();
        deliver_detached_results(
            &state,
            session.id,
            &session.agent_id,
            original,
            DeliveryPoint::Turn(turn.id),
        )
        .await
        .unwrap();
        if reply == TurnState::Cancelled {
            seen += 1;
            let messages = storage.list_messages_by_thread(original).await.unwrap();
            let notice = messages.last().unwrap();
            assert_eq!(notice.turn_id, Some(turn.id));
            assert_eq!(notice.workflow_run_id, Some(run.id));
            assert!(notice.content.contains("still in progress"));
            assert_eq!(
                storage
                    .get_workflow_run(run.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                "running"
            );
        }
        assert_eq!(
            storage
                .list_messages_by_thread(original)
                .await
                .unwrap()
                .len(),
            seen
        );
        storage
            .update_workflow_run_state(run.id, ending, None, None, None)
            .await
            .unwrap();
        tokio::join!(
            deliver_workflow_arrivals(&state, None),
            deliver_workflow_arrivals(&state, Some(run.id))
        );
        seen += 1;
        let messages = storage.list_messages_by_thread(original).await.unwrap();
        assert_eq!(messages.len(), seen);
        let notice = messages.last().unwrap();
        assert!(notice.delivered);
        assert_eq!(notice.origin, MessageOrigin::Workflow);
        assert_eq!(notice.workflow_run_id, Some(run.id));
        assert!(notice.content.contains("Sweep: Which birds sing at night?"));
        assert!(!notice.content.contains(&run.id.to_string()));
        // The agent has no link to follow, so it is given the run's id.
        let read =
            crate::turn::history::rebuild_thread_history_messages(storage.as_ref(), original)
                .await
                .unwrap();
        assert!(
            read.last()
                .unwrap()
                .text_content()
                .contains(&run.id.to_string())
        );
        assert_eq!(notice.turn_id, None);
        assert!(notice.content.contains(if ending == "completed" {
            "finished"
        } else {
            ending
        }));
        assert!(std::iter::from_fn(|| signals.try_recv().ok()).any(|event| matches!(event,
            crate::websocket::ServerEvent::MessageAppended { session_id, message }
            if session_id == session.id && message.id == notice.id && message.workflow_run_id == Some(run.id))));
    }
    assert!(
        storage
            .list_messages_by_thread(sibling)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        storage.list_turns_by_thread(original).await.unwrap().len(),
        3
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_ending_before_the_reply_is_reported_unless_its_launch_returned_the_ending() {
    use swage_storage::store::{ToolCallStore, WorkflowStore};
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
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
            state: TurnState::Processing,
            user_input: Some("Compare the reports".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let state = crate::test_support::state(storage.clone());
    let mut expected = Vec::new();
    for (position, (snapshot, ending, owes_notice)) in [
        (Some("running"), "failed", true),
        (Some("parked"), "completed", true),
        (Some("interrupted"), "cancelled", true),
        (Some("parked"), "parked", true),
        (Some("interrupted"), "interrupted", true),
        (Some("failed"), "failed", false),
        (Some("completed"), "completed", false),
        (Some("cancelled"), "cancelled", false),
        (None, "failed", true),
    ]
    .into_iter()
    .enumerate()
    {
        let run = storage
            .create_workflow_run_for_turn(
                swage_storage::NewWorkflowRun {
                    dispatching_session_id: Some(session.id),
                    ..swage_storage::fixtures::new_workflow_run(topic.id)
                },
                Some(turn.id),
            )
            .await
            .unwrap();
        let result = match snapshot {
            Some(state) => serde_json::json!({"id":run.id, "state":state}).to_string(),
            None => "tool stopped before returning a result".to_owned(),
        };
        storage
            .create_tool_call(swage_storage::model::NewToolCall {
                turn_id: turn.id,
                agent_id: session.agent_id.clone(),
                call_id: format!("launch-{position}"),
                tool: "workflow_run".into(),
                arguments: "{}".into(),
                result: Some(result.clone()),
                model_result: Some(result),
                status: Some(
                    if matches!(snapshot, Some("failed") | None) {
                        "error"
                    } else {
                        "success"
                    }
                    .into(),
                ),
                execution: None,
                duration_ms: Some(1),
                truncated: false,
                total_bytes: None,
                provider_round: 1,
                position: position as i32,
                parent_call_id: None,
                display_summary: None,
            })
            .await
            .unwrap();
        storage
            .update_workflow_run_state(run.id, ending, None, None, None)
            .await
            .unwrap();
        // A launch showing the same waiting state did not tell the
        // conversation that this run can never resume.
        if matches!(ending, "parked" | "interrupted") {
            storage.set_workflow_run_terminal_account(run.id, serde_json::json!({
                "ending": {"ending":"interrupted_without_resume", "reason":"source missing"},
                "settled_at": chrono::Utc::now(),
            })).await.unwrap();
        }
        deliver_workflow_arrivals(&state, Some(run.id)).await;
        if owes_notice {
            expected.push(run.id);
        }
    }
    assert!(
        storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .is_empty()
    );
    storage
        .update_turn_state(turn.id, TurnState::Completed)
        .await
        .unwrap();
    deliver_detached_results(
        &state,
        session.id,
        &session.agent_id,
        thread.id,
        DeliveryPoint::Turn(turn.id),
    )
    .await
    .unwrap();
    // A later boot scan must not repeat any of the notices.
    deliver_workflow_arrivals(&state, None).await;
    let mut reported = storage
        .list_messages_by_thread(thread.id)
        .await
        .unwrap()
        .into_iter()
        .map(|message| message.workflow_run_id.unwrap())
        .collect::<Vec<_>>();
    reported.sort();
    expected.sort();
    assert_eq!(reported, expected);
}

/// Holds a message at the inbound hook until told how to answer it.
struct HeldInbound {
    reached: tokio::sync::Notify,
    refuse: tokio::sync::Notify,
}

#[async_trait]
impl Hook for HeldInbound {
    fn name(&self) -> &str {
        "held-inbound"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        if matches!(event, HookEvent::BeforeInbound { .. }) {
            self.reached.notify_one();
            self.refuse.notified().await;
            return HookOutcome::Block("not now".into());
        }
        HookOutcome::Continue
    }
}

/// A run ends while the conversation is preparing its next reply, and that
/// reply never starts. The ending is told as the turn lets the conversation
/// go: nothing else is coming to tell it.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_that_ends_before_a_reply_that_never_starts_is_reported() {
    use swage_storage::WorkflowStore;
    for stopped in [false, true] {
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let topic = storage.general_scope().await.unwrap();
        let session = storage.create_session(new_session(topic.id)).await.unwrap();
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session.id,
                agent_id: session.agent_id.clone(),
            },
        )
        .await
        .unwrap();
        let hook = Arc::new(HeldInbound {
            reached: Default::default(),
            refuse: Default::default(),
        });
        let mut hooks = HookRegistry::new();
        hooks.register(HookRegistration::new(hook.clone()));
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(MockProvider::new(vec![])),
            crate::fixtures::unsandboxed_config_with_approvals(vec![]),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            Some(Arc::new(hooks)),
        );
        let starting = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: session.agent_id.clone(),
                state: TurnState::Processing,
                user_input: Some("Research".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let run = storage
            .create_workflow_run_for_turn(
                swage_storage::NewWorkflowRun {
                    dispatching_session_id: Some(session.id),
                    ..swage_storage::fixtures::new_workflow_run(topic.id)
                },
                Some(starting.id),
            )
            .await
            .unwrap();
        storage
            .update_turn_state(starting.id, TurnState::Completed)
            .await
            .unwrap();

        crate::turn_queue::queue_input(
            &state,
            session.id,
            thread.id,
            crate::turn::TurnInput::text("And then?"),
            None,
        )
        .await
        .unwrap();
        tokio::time::timeout(crate::test_support::HANG_BOUND, hook.reached.notified())
            .await
            .expect("the message reaches the hook");
        storage
            .update_workflow_run_state(run.id, "failed", None, None, None)
            .await
            .unwrap();
        deliver_workflow_arrivals(&state, Some(run.id)).await;
        let told = async || {
            storage
                .list_messages_by_thread(thread.id)
                .await
                .unwrap()
                .into_iter()
                .filter(|message| message.workflow_run_id == Some(run.id))
                .count()
        };
        assert_eq!(told().await, 0, "the reply being prepared comes first");
        if stopped {
            crate::turn::cancel_turn(&state, session.id).await.unwrap();
        } else {
            hook.refuse.notify_one();
        }
        tokio::time::timeout(crate::test_support::HANG_BOUND, async {
            while state.session_is_occupied(session.id).await {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the reply lets the conversation go");
        assert_eq!(told().await, 1, "stopped: {stopped}");
        deliver_workflow_arrivals(&state, None).await;
        assert_eq!(told().await, 1, "stopped: {stopped}");
    }
}

/// A reply stopped before it wrote anything leaves the notice that its run
/// goes on as the only word of it. An open view gets that notice once.
#[tokio::test(flavor = "multi_thread")]
async fn a_reply_stopped_without_text_announces_its_continuing_run_once() {
    use swage_storage::WorkflowStore;
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let polled = Arc::new(tokio::sync::Notify::new());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(crate::test_support::EmptyPendingProvider {
            stream_polled: polled.clone(),
        }),
        crate::fixtures::unsandboxed_config_with_approvals(vec![]),
        crate::tool::ToolDispatcher::allow_all(vec![]),
        None,
    );
    // A connected client is sent both of these over its one connection.
    let mut broadcast = state.broadcast.subscribe();
    let (listener, mut events) = tokio::sync::mpsc::unbounded_channel();
    state.listen_to_session(session.id, listener).await;
    crate::turn_queue::queue_input(
        &state,
        session.id,
        thread.id,
        crate::turn::TurnInput::text("Research"),
        None,
    )
    .await
    .unwrap();
    tokio::time::timeout(crate::test_support::HANG_BOUND, polled.notified())
        .await
        .expect("the reply starts");
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let run = storage
        .create_workflow_run_for_turn(
            swage_storage::NewWorkflowRun {
                dispatching_session_id: Some(session.id),
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            },
            Some(turn.id),
        )
        .await
        .unwrap();
    crate::turn::cancel_turn(&state, session.id).await.unwrap();
    tokio::time::timeout(crate::test_support::HANG_BOUND, async {
        while state.session_is_occupied(session.id).await {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the stopped reply lets the conversation go");

    let mut sent = Vec::new();
    while let Ok(event) = broadcast.try_recv() {
        sent.push(event);
    }
    while let Ok(event) = events.try_recv() {
        sent.push(event);
    }
    let notices = sent
        .iter()
        .filter(|event| {
            matches!(event,
                crate::websocket::ServerEvent::MessageAppended { message, .. }
                    if message.workflow_run_id == Some(run.id))
        })
        .count();
    assert_eq!(notices, 1);
}

/// The store refuses the notice as the run ends. The gateway tries again by
/// itself, and not only at its next start.
#[tokio::test(flavor = "multi_thread")]
async fn a_notice_that_could_not_be_written_is_written_once_the_store_recovers() {
    use swage_storage::WorkflowStore;
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: session.agent_id.clone(),
        },
    )
    .await
    .unwrap();
    let state = crate::test_support::state(storage.clone());
    let starting = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: session.agent_id.clone(),
            state: TurnState::Processing,
            user_input: Some("Research".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let run = storage
        .create_workflow_run_for_turn(
            swage_storage::NewWorkflowRun {
                dispatching_session_id: Some(session.id),
                ..swage_storage::fixtures::new_workflow_run(topic.id)
            },
            Some(starting.id),
        )
        .await
        .unwrap();
    storage
        .update_turn_state(starting.id, TurnState::Completed)
        .await
        .unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let ticking = crate::workflow::spawn_workflow_wake_loop(state.clone(), cancel.clone());
    // Past the scan the loop opens with, which has nothing to deliver.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    storage
        .with_conn(|conn| {
            conn.execute_batch(
                "CREATE TRIGGER no_room BEFORE INSERT ON messages
                 BEGIN SELECT RAISE(ABORT, 'no room'); END;",
            )
        })
        .await
        .unwrap();
    storage
        .update_workflow_run_state(run.id, "completed", None, None, None)
        .await
        .unwrap();
    deliver_workflow_arrivals(&state, Some(run.id)).await;
    storage
        .with_conn(|conn| conn.execute_batch("DROP TRIGGER no_room"))
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the ending reaches the conversation");
    cancel.cancel();
    ticking.await.unwrap();
    assert_eq!(
        storage
            .list_messages_by_thread(thread.id)
            .await
            .unwrap()
            .len(),
        1
    );
}
