use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::{StreamExt, stream};
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, MessageStatus, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, NewTurn, NewWorkspaceAttachment, TurnState};
use swage_storage::store::{
    AgentMessageStore, MessageStore, SessionStore, ThreadStore, TopicStore, TurnStore,
    WorkspaceAttachmentStore,
};
use swage_tool::tool::Tool;
use tokio::sync::{Mutex, Notify};

use super::test_support::{DelegatedMarkerWriteTool, init_test_git_repository};
use super::*;

use crate::subscription::SubscriptionState;
use crate::test_support::{HANG_BOUND, observe_until, register_test_agent};
use crate::turn::process_turn;

// -----------------------------------------------------------------------
// Mock LLM providers
// -----------------------------------------------------------------------

struct DetachedGatedProvider {
    child_started: Arc<Notify>,
    child_release: Arc<Notify>,
    child_answer: String,
    initial_parent_request_seen: AtomicUsize,
    child_round: AtomicUsize,
    captured: Arc<std::sync::Mutex<Vec<String>>>,
}

impl DetachedGatedProvider {
    fn new(
        child_started: Arc<Notify>,
        child_release: Arc<Notify>,
        child_answer: String,
    ) -> (Self, Arc<std::sync::Mutex<Vec<String>>>) {
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Self {
                child_started,
                child_release,
                child_answer,
                initial_parent_request_seen: AtomicUsize::new(0),
                child_round: AtomicUsize::new(0),
                captured: captured.clone(),
            },
            captured,
        )
    }
}

#[async_trait]
impl LlmProvider for DetachedGatedProvider {
    fn model_id(&self) -> &str {
        "mock-detached-gated"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let request_text = request
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n\n");
        self.captured.lock().unwrap().push(request_text.clone());

        if request_text.contains("Delegated Task\n\nSummarise independently") {
            if self.child_round.fetch_add(1, Ordering::SeqCst) == 0 {
                return Box::pin(stream::iter(vec![
                    StreamChunk::ToolUse {
                        call_id: "delegated-marker-write".into(),
                        name: "delegated_marker_write".into(),
                        arguments: serde_json::json!({}),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ]));
            }
            let started = self.child_started.clone();
            let release = self.child_release.clone();
            let child_answer = self.child_answer.clone();
            return Box::pin(stream::unfold(0_u8, move |state| {
                let started = started.clone();
                let release = release.clone();
                let child_answer = child_answer.clone();
                async move {
                    match state {
                        0 => {
                            started.notify_one();
                            release.notified().await;
                            Some((
                                StreamChunk::Delta {
                                    content: child_answer,
                                },
                                1,
                            ))
                        }
                        1 => Some((
                            StreamChunk::Done {
                                finish_reason: None,
                            },
                            2,
                        )),
                        _ => None,
                    }
                }
            }));
        }

        if self
            .initial_parent_request_seen
            .fetch_add(1, Ordering::SeqCst)
            > 0
        {
            return Box::pin(stream::iter(vec![
                StreamChunk::Delta {
                    content: "Parent continued without waiting".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]));
        }

        Box::pin(stream::iter(vec![
            StreamChunk::ToolUse {
                call_id: "delegate-detached".into(),
                name: "delegate".into(),
                arguments: serde_json::json!({
                    "target_agent": "agent-b",
                    "task": "Summarise independently",
                    "completion_mode": "detach",
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn completed_detached_result_reaches_parent_next_turn() {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    register_test_agent(storage.as_ref(), "agent-b").await;
    let session = storage
        .create_session(new_session(topic.id))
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

    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let child_marker = Uuid::new_v4().to_string();
    let (provider, captured_requests) = DetachedGatedProvider::new(
        child_started.clone(),
        child_release.clone(),
        child_marker.clone(),
    );

    let dispatcher =
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn crate::tool::Tool>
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
        session_id,
        None,
        "Delegate independently".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("detached parent turn should complete before child release");

    tokio::time::timeout(HANG_BOUND, child_started.notified())
        .await
        .expect("detached child provider stream should have started");

    let root_turns = state
        .storage
        .list_turns_by_thread(root_thread.id)
        .await
        .expect("list root turns");
    assert_eq!(root_turns.len(), 1, "expected one root turn");
    let root_turn = &root_turns[0];
    assert_eq!(root_turn.state, TurnState::Completed);
    assert_eq!(
        root_turn.assistant_response.as_deref(),
        Some("Parent continued without waiting"),
    );

    let tool_calls = state
        .storage
        .list_tool_calls_by_turn(root_turn.id)
        .await
        .expect("list tool calls");
    let delegate_tool_call = tool_calls
        .iter()
        .find(|call| call.tool == "delegate")
        .expect("delegate tool call should be stored");
    let detached_output: serde_json::Value = serde_json::from_str(
        delegate_tool_call
            .result
            .as_deref()
            .expect("delegate tool result should be stored"),
    )
    .expect("delegate tool result should be JSON");
    // The returned state was sampled when the delegate call returned.
    // The child can still be preparing its turn at that point.
    assert!(
        matches!(
            detached_output["status"].as_str(),
            Some("pending" | "processing")
        ),
        "the delegate returned a nonterminal state: {detached_output}"
    );
    assert_eq!(detached_output["completion_mode"], "detach");
    assert!(
        chrono::DateTime::parse_from_rfc3339(
            detached_output["status_as_of"]
                .as_str()
                .expect("observation time")
        )
        .is_ok()
    );
    assert!(
        detached_output.get("result_delivery").is_none(),
        "no static claim about continued execution may contradict the observed state"
    );

    let delegate_message_id = detached_output["delegate_message_id"]
        .as_str()
        .expect("delegate message id should be a string")
        .parse::<Uuid>()
        .expect("delegate message id should be a uuid");
    let delegate_message = state
        .storage
        .get_agent_message(delegate_message_id)
        .await
        .expect("get delegate message")
        .expect("delegate message should exist");
    assert_eq!(delegate_message.status, MessageStatus::Delivered);
    assert_eq!(
        state
            .storage
            .list_by_correlation(delegate_message_id)
            .await
            .expect("list correlated messages before release")
            .len(),
        0,
        "child result should not exist until the gated provider is released"
    );

    let child_session_id = detached_output["child_session_id"]
        .as_str()
        .expect("child session id should be a string")
        .parse::<Uuid>()
        .expect("child session id should be a uuid");
    let child_threads = state
        .storage
        .list_by_session(child_session_id)
        .await
        .expect("list child threads before release");
    assert_eq!(child_threads.len(), 1, "expected one child thread");
    let child_turns = state
        .storage
        .list_turns_by_thread(child_threads[0].id)
        .await
        .expect("list child turns before release");
    assert_eq!(child_turns.len(), 1, "expected one child turn");
    assert_eq!(
        child_turns[0].state,
        TurnState::Processing,
        "the child is processing once its gated provider stream has started"
    );
    assert!(
        state
            .storage
            .get_snapshot(child_turns[0].id)
            .await
            .expect("read child context snapshot before release")
            .is_some(),
        "delegated assembly snapshot should be persisted before provider execution finishes"
    );

    child_release.notify_one();

    let result_messages = observe_until(async || {
        let messages = state
            .storage
            .list_by_correlation(delegate_message_id)
            .await
            .expect("list correlated messages after release");
        (!messages.is_empty()).then_some(messages)
    })
    .await
    .unwrap_or_default();

    assert_eq!(result_messages.len(), 1, "expected one result message");
    let result_message = &result_messages[0];
    assert_eq!(result_message.payload["response"], child_marker);
    let pre_turn_result_status = result_message.status.clone();

    // On an idle direct conversation, the finished helper wakes a new turn
    // automatically without the person having to write.
    let wake_turn = observe_until(async || {
        if state.turn_ownership.session(session_id).is_held().await {
            return None;
        }
        state
            .storage
            .list_turns_by_thread(root_thread.id)
            .await
            .expect("list root turns")
            .into_iter()
            .find(|turn| turn.id != root_turn.id && turn.state.is_terminal())
    })
    .await
    .expect("an idle parent should automatically wake a follow-up turn for the helper result");
    assert_eq!(wake_turn.state, TurnState::Completed);

    let child_turns = state
        .storage
        .list_turns_by_thread(child_threads[0].id)
        .await
        .expect("list child turns");
    assert_eq!(child_turns.len(), 1, "expected one child turn");
    assert_eq!(child_turns[0].state, TurnState::Completed);
    assert_eq!(child_turns[0].parent_turn_id, Some(root_turn.id));

    {
        let captured = captured_requests.lock().unwrap();
        assert!(
            captured.len() >= 4,
            "expected initial parent, detached child, resumed parent, and wake-turn requests: {captured:?}"
        );
        let wake_turn_request = captured.last().expect("wake-turn provider request");
        assert!(
            wake_turn_request.contains(&child_marker),
            "completed detached result marker {child_marker} absent from parent wake turn while result row status was {pre_turn_result_status:?}; request: {wake_turn_request}"
        );
    }
    let delivered_result = state
        .storage
        .get_agent_message(result_message.id)
        .await
        .expect("get result after parent wake turn")
        .expect("result should still exist");
    assert_eq!(delivered_result.status, MessageStatus::Delivered);
    assert!(delivered_result.delivered_at.is_some());

    // A later person message runs cleanly and never duplicates the notice.
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        None,
        "Follow up after the wake turn".to_string(),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("later user turn should complete");
    let delegation_notices = state
        .storage
        .list_messages_by_thread(root_thread.id)
        .await
        .expect("list root messages")
        .into_iter()
        .filter(|message| {
            message.origin == swage_storage::MessageOrigin::Delegation
                && message.content.contains(&child_marker)
        })
        .count();
    assert_eq!(
        delegation_notices, 1,
        "the helper result should be recorded once"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn detached_delegate_can_be_cancelled_through_active_registry() {
    exercise_detached_cancellation(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn detached_delegate_can_be_stopped_by_its_session() {
    exercise_detached_cancellation(true).await;
}

/// What cuts a delegated agent's work short.
#[derive(Clone, Copy, Debug, PartialEq)]
enum CutShortBy {
    /// The person's Stop, on the agent's own page.
    StopOfTheAgent,
    /// The person's Stop, in the conversation that asked for the work.
    StopOfTheAsker,
    /// A time limit on the asking turn, which cancels it and all it asked for.
    TimeLimit,
    /// The gateway shutting down.
    Shutdown,
}

/// Only a Stop somebody pressed is called one in what the asking
/// conversation is answered with, whichever of the two it was pressed in.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_pressed_stop_is_given_as_the_delegated_agents_ending() {
    for cause in [
        CutShortBy::StopOfTheAgent,
        CutShortBy::StopOfTheAsker,
        CutShortBy::TimeLimit,
        CutShortBy::Shutdown,
    ] {
        let polled = Arc::new(Notify::new());
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::EmptyPendingProvider {
                stream_polled: polled.clone(),
            }),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        register_test_agent(storage.as_ref(), "agent-b").await;
        let topic_id = storage.general_scope().await.unwrap().id;
        let session_id = storage
            .create_session(new_session(topic_id))
            .await
            .unwrap()
            .id;
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap()
        .id;
        let asking = state
            .storage
            .create_turn(NewTurn {
                thread_id: thread,
                agent_id: "gateway".into(),
                state: TurnState::Processing,
                user_input: Some("ask".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap()
            .id;
        let token = CancellationToken::new();
        let _asker = state
            .turn_ownership
            .session(session_id)
            .claim()
            .await
            .unwrap()
            .start(asking, token.clone());

        let answer = tokio::spawn({
            let (state, token) = (state.clone(), token.clone());
            async move {
                let access = crate::turn::TurnAccess::of_test_turn(
                    &state,
                    &swage_agent::config::AgentConfig::new("gateway"),
                );
                GatewayDelegationHandler::new(state, Arc::new(access))
                    .handle_delegation(
                        "agent-b",
                        "Look into it",
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        DispatchContextComposition::default(),
                        "cut-short",
                        "gateway",
                        asking,
                        topic_id,
                        token,
                        DelegateCompletionMode::Wait,
                        false,
                    )
                    .await
            }
        });
        tokio::time::timeout(HANG_BOUND, polled.notified())
            .await
            .expect("the agent is at work");
        let child = state
            .storage
            .list_sessions_by_agent_id("agent-b")
            .await
            .unwrap()[0]
            .id;
        match cause {
            CutShortBy::StopOfTheAgent => crate::turn::cancel_turn(&state, child).await.unwrap(),
            CutShortBy::StopOfTheAsker => {
                crate::turn::cancel_turn(&state, session_id).await.unwrap();
            }
            CutShortBy::TimeLimit => token.cancel(),
            CutShortBy::Shutdown => {
                let _ = state
                    .turn_interruption
                    .set(crate::shutdown::TURN_SHUTDOWN_REASON.to_owned());
                token.cancel();
            }
        }

        let answered = tokio::time::timeout(HANG_BOUND, answer)
            .await
            .expect("the asking turn is answered")
            .unwrap()
            .unwrap();
        let DelegationOutcome::Completed(payload) = answered else {
            panic!("a waited agent answers the call");
        };
        let pressed = matches!(
            cause,
            CutShortBy::StopOfTheAgent | CutShortBy::StopOfTheAsker
        );
        assert_eq!(
            payload.get("stopped").is_some(),
            pressed,
            "{cause:?}: {payload}"
        );
        assert_eq!(
            payload["error"],
            match cause {
                CutShortBy::Shutdown => crate::shutdown::TURN_SHUTDOWN_REASON,
                CutShortBy::TimeLimit => "the delegated agent was ended before it finished",
                _ => swage_agent::STOPPED_DELEGATE,
            },
            "{cause:?}"
        );
    }
}

async fn exercise_detached_cancellation(via_session_stop: bool) {
    let scratch_parent = std::env::var_os("SWAGE_TEST_SCRATCH_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&scratch_parent).expect("create test scratch parent");
    let disposable = || {
        tempfile::Builder::new()
            .prefix("swage-delegated-stop-")
            .tempdir_in(&scratch_parent)
    };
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
            user_input: Some("start detached work".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create parent turn");

    let child_started = Arc::new(Notify::new());
    let child_release = Arc::new(Notify::new());
    let (provider, _captured_requests) = DetachedGatedProvider::new(
        child_started.clone(),
        child_release,
        "Detached child answer".to_string(),
    );
    let placement_fixture = disposable().expect("placement fixture");
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(DelegatedMarkerWriteTool) as Arc<dyn Tool>
        ]),
        None,
        placement_fixture.path().join("swage-home"),
    )
    .with_worktree_root(placement_fixture.path().join("worker-worktrees"));
    let handler = GatewayDelegationHandler::unlimited_for_tests(state.clone());
    let delegated_cwd = disposable().expect("delegated cwd");
    init_test_git_repository(delegated_cwd.path());
    storage
        .create_workspace_attachment(NewWorkspaceAttachment {
            topic_id: topic.id,
            label: "delegated cwd".into(),
            path: delegated_cwd.path().to_string_lossy().into_owned(),
            permissions: vec!["read".into(), "write".into()],
            is_trusted: true,
        })
        .await
        .expect("grant delegated cwd");

    let outcome = handler
        .handle_delegation(
            "agent-b",
            "Summarise independently",
            None,
            None,
            Some(delegated_cwd.path().to_string_lossy().into_owned()),
            Some(swage_protocol::client::workflow::WorkerIsolation::Worktree),
            None,
            None,
            DispatchContextComposition::default(),
            "detached-placement-delegate",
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
        DelegationOutcome::Completed(_) => panic!("expected detached outcome"),
    };

    // The child session is available while the child prepares its turn.
    tokio::time::timeout(std::time::Duration::from_secs(10), child_started.notified())
        .await
        .expect("detached child should enter provider stream");
    let worktree_owner_id = delegate_worktree_owner(parent_turn.id, "detached-placement-delegate");
    let provisioned = state.worktree_host.list_owner(worktree_owner_id).await;
    assert_eq!(provisioned.len(), 1, "cancelled delegate worktree owner");
    let delegated_worktree = provisioned[0].path.clone();
    assert_eq!(
        std::fs::read_to_string(delegated_worktree.join("delegated-marker"))
            .expect("delegated tool should write at the resolved placement"),
        "placed"
    );

    let denied_cwd = disposable().expect("denied cwd");
    let denied = match handler
        .handle_delegation(
            "agent-b",
            "This placement must be rejected",
            None,
            None,
            Some(denied_cwd.path().to_string_lossy().into_owned()),
            None,
            None,
            None,
            DispatchContextComposition::default(),
            "denied-placement-delegate",
            "gateway",
            parent_turn.id,
            topic.id,
            CancellationToken::new(),
            DelegateCompletionMode::Wait,
            false,
        )
        .await
    {
        Err(error) => error,
        Ok(_) => panic!("delegation must not expand the sender's filesystem authority"),
    };
    assert!(
        denied
            .to_string()
            .contains("outside the dispatching context's permitted workspace roots"),
        "unexpected placement rejection: {denied}"
    );

    assert!(
        handler
            .active_delegations
            .cancellation_target(detached.delegate_message_id)
            .await
            .is_some(),
        "detached child should be registered for precise cancellation"
    );

    if via_session_stop {
        assert!(
            crate::turn::cancel_turn(&state, detached.child_session_id)
                .await
                .is_ok(),
            "session stop must reach the detached child's cancellation token"
        );
    } else {
        let cancel = storage
            .create_agent_message(NewAgentMessage {
                topic_id: None,
                lifetime_secs: 86_400,
                sender_agent_id: "gateway".to_string(),
                recipient_agent_id: "agent-b".to_string(),
                kind: swage_core::MessageKind::Cancel,
                correlation_id: Some(detached.delegate_message_id),
                payload: serde_json::json!({}),
            })
            .await
            .expect("create cancel message");
        swage_agent::cancel::handle_cancel(
            storage.as_ref(),
            &cancel,
            Some(&handler.active_delegations),
        )
        .await
        .expect("active-registry cancel should succeed");
    }

    let mut child_turns = Vec::new();
    for _ in 0..20 {
        child_turns = state
            .storage
            .list_turns_by_thread(detached.child_thread_id)
            .await
            .expect("list child turns");
        if child_turns
            .iter()
            .any(|turn| turn.state == TurnState::Cancelled)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    assert_eq!(child_turns.len(), 1, "expected one child turn");
    assert_eq!(child_turns[0].state, TurnState::Cancelled);

    let delegate = state
        .storage
        .get_agent_message(detached.delegate_message_id)
        .await
        .expect("get delegate message")
        .expect("delegate message should exist");
    assert_eq!(delegate.status, MessageStatus::Delivered);
    assert_eq!(
        delegate.payload["placement"]["cwd"],
        delegated_worktree.to_string_lossy().as_ref(),
        "the child's durable delegate record must carry the resolved placement"
    );
    assert_eq!(
        delegate.payload["placement"]["requested_cwd"],
        delegated_cwd.path().to_string_lossy().as_ref()
    );
    assert_eq!(
        delegate.payload["placement"]["owner_id"],
        worktree_owner_id.to_string()
    );

    let mut result_messages = Vec::new();
    for _ in 0..20 {
        result_messages = state
            .storage
            .list_by_correlation(detached.delegate_message_id)
            .await
            .expect("list correlated messages after cancellation");
        if result_messages
            .iter()
            .any(|message| message.kind == swage_core::MessageKind::Result)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let cancellation_results = result_messages
        .iter()
        .filter(|message| message.kind == swage_core::MessageKind::Result)
        .collect::<Vec<_>>();
    assert_eq!(
        cancellation_results.len(),
        1,
        "expected one cancellation result"
    );
    // A message that cancels a delegation is no Stop anybody pressed.
    assert_eq!(
        cancellation_results[0].payload.get("stopped"),
        via_session_stop.then_some(&serde_json::json!(true)),
        "{}",
        cancellation_results[0].payload
    );

    for _ in 0..20 {
        if handler
            .active_delegations
            .cancellation_target(detached.delegate_message_id)
            .await
            .is_none()
        {
            assert_eq!(
                state
                    .worktree_host
                    .list_owner(worktree_owner_id)
                    .await
                    .len(),
                1,
                "cancelled delegation must retain its worktree until shutdown"
            );
            assert!(delegated_worktree.exists());
            state.worktree_host.shutdown(state.storage.as_ref()).await;
            assert!(!delegated_worktree.exists());
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("detached delegation registry entry should be removed after cancellation");
}

// -----------------------------------------------------------------------
// Children that end while their parent's turn is still running
// -----------------------------------------------------------------------

/// A parent that launches one detached child per task in its first round,
/// then signals `parent_closing` and holds its closing round until
/// `parent_release`; each child answers with its own marker once its gate
/// in `child_gates` is released.
struct ScriptedDetachProvider {
    tasks: Vec<&'static str>,
    child_gates: std::collections::HashMap<&'static str, Arc<Notify>>,
    parent_closing: Arc<Notify>,
    parent_release: Arc<Notify>,
    parent_round: AtomicUsize,
}

fn child_marker(task: &str) -> String {
    format!("answer to {task}")
}

#[async_trait]
impl LlmProvider for ScriptedDetachProvider {
    fn model_id(&self) -> &str {
        "mock-scripted-detach"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let request_text = request
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n\n");
        let answer = |content: String| {
            Box::pin(stream::iter(vec![
                StreamChunk::Delta { content },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ])) as Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>>
        };

        if let Some(task) = self
            .tasks
            .iter()
            .find(|task| request_text.contains(&format!("Delegated Task\n\n{task}")))
        {
            let gate = self.child_gates[task].clone();
            let marker = child_marker(task);
            return Box::pin(
                stream::once(async move {
                    gate.notified().await;
                    answer(marker)
                })
                .flatten(),
            );
        }

        match self.parent_round.fetch_add(1, Ordering::SeqCst) {
            0 => {
                let mut chunks: Vec<_> = self
                    .tasks
                    .iter()
                    .enumerate()
                    .map(|(index, task)| StreamChunk::ToolUse {
                        call_id: format!("delegate-{index}"),
                        name: "delegate".into(),
                        arguments: serde_json::json!({
                            "target_agent": "agent-b",
                            "task": task,
                            "completion_mode": "detach",
                        }),
                    })
                    .collect();
                chunks.push(StreamChunk::Done {
                    finish_reason: None,
                });
                Box::pin(stream::iter(chunks))
            }
            1 => {
                self.parent_closing.notify_one();
                let release = self.parent_release.clone();
                Box::pin(
                    stream::once(async move {
                        release.notified().await;
                        answer("The children are under way.".into())
                    })
                    .flatten(),
                )
            }
            _ => answer("Next reply".into()),
        }
    }
}

struct DetachFixture {
    state: AppState,
    _home: tempfile::TempDir,
    session_id: Uuid,
    thread_id: Uuid,
    child_gates: std::collections::HashMap<&'static str, Arc<Notify>>,
    parent_closing: Arc<Notify>,
    parent_release: Arc<Notify>,
}

async fn detach_fixture(tasks: Vec<&'static str>) -> DetachFixture {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    register_test_agent(storage.as_ref(), "agent-b").await;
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
    .expect("create root thread");
    let child_gates: std::collections::HashMap<_, _> = tasks
        .iter()
        .map(|task| (*task, Arc::new(Notify::new())))
        .collect();
    let parent_closing = Arc::new(Notify::new());
    let parent_release = Arc::new(Notify::new());
    let provider = ScriptedDetachProvider {
        tasks,
        child_gates: child_gates.clone(),
        parent_closing: parent_closing.clone(),
        parent_release: parent_release.clone(),
        parent_round: AtomicUsize::new(0),
    };
    let home = tempfile::tempdir().expect("gateway home");
    let state = AppState::new_with_config_root(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
        home.path().join("home"),
    );
    DetachFixture {
        state,
        _home: home,
        session_id: session.id,
        thread_id: thread.id,
        child_gates,
        parent_closing,
        parent_release,
    }
}

impl DetachFixture {
    /// Attach a `turn_end` hook that, for every turn but the parent's, runs
    /// until its plugin's limit stops it and leaves `plugin_hook_failed`.
    async fn attach_slow_end_hook(&self) {
        use swage_protocol::client::turn_graph::{
            HookAttachment, HookMode, HookPoint, StepFiller, TurnGraph,
        };
        let package = self._home.path().join("slow-end-hook");
        std::fs::create_dir(&package).unwrap();
        std::fs::write(
            package.join("plugin.toml"),
            "name = \"slow-end-hook\"\nversion = \"1\"\ndescription = \"Takes its time over a child's end.\"\nscript = \"plugin.js\"\n[[provides.hooks]]\npoint = \"turn_end\"\nmode = \"observe\"\n[limits]\ncontinuous_execution_secs = 5\n",
        )
        .unwrap();
        std::fs::write(
            package.join("plugin.js"),
            format!(
                r#"swage.provide.hook("turn_end", (event) => {{ while (event.sessionId !== "{}") {{}} }});"#,
                self.session_id
            ),
        )
        .unwrap();
        self.state
            .plugins
            .install(&package, &[], None)
            .await
            .unwrap();
        self.state
            .plugins
            .set_enablement("slow-end-hook", None, true, None)
            .await
            .unwrap();
        let mut graph = TurnGraph::shipped();
        for step in &mut graph.steps {
            step.filler = StepFiller::Builtin;
        }
        graph.hooks = vec![HookAttachment {
            plugin: "slow-end-hook".into(),
            point: HookPoint::TurnEnd,
            mode: HookMode::Observe,
            function: None,
            placed_by: None,
        }];
        self.state.turn_graph.propose(graph, None).await.unwrap();
    }

    /// Start a parent turn on its own task; it runs until `parent_release`.
    fn start_turn(
        &self,
        input: &str,
    ) -> tokio::task::JoinHandle<Result<(), swage_core::GatewayError>> {
        let state = self.state.clone();
        let session_id = self.session_id;
        let input = input.to_owned();
        tokio::spawn(async move {
            let (tx, _rx) = mpsc::unbounded_channel();
            process_turn(
                &state,
                session_id,
                None,
                input,
                tx,
                Arc::new(Mutex::new(SubscriptionState::new(true))),
                None,
            )
            .await
        })
    }

    /// Wait until the parent has every launch's answer and is writing its
    /// reply.
    async fn await_parent_closing(&self) {
        tokio::time::timeout(HANG_BOUND, self.parent_closing.notified())
            .await
            .expect("the parent reaches its closing round");
    }

    /// Let the child given `task` answer, and wait until its result waits in
    /// the parent's mailbox or has been delivered.
    async fn end_child(&self, task: &str) {
        self.child_gates[task].notify_one();
        let marker = child_marker(task);
        observe_until(async || {
            let pending = self
                .state
                .storage
                .list_pending_for_agent("gateway")
                .await
                .expect("read the parent's mailbox");
            let delivered = self
                .delegation_notices()
                .await
                .iter()
                .any(|(_, content)| content.contains(&marker));
            (delivered
                || pending
                    .iter()
                    .any(|message| message.payload["response"] == marker.as_str()))
            .then_some(())
        })
        .await
        .unwrap_or_else(|| panic!("the child given {task:?} never ended"));
    }

    /// The notice on the parent's thread that reports the child given `task`.
    async fn notice_of(&self, task: &str) -> swage_storage::model::Message {
        let marker = child_marker(task);
        observe_until(async || {
            self.state
                .storage
                .list_messages_by_thread(self.thread_id)
                .await
                .expect("list parent messages")
                .into_iter()
                .find(|message| {
                    message.origin == swage_storage::MessageOrigin::Delegation
                        && message.content.contains(&marker)
                })
        })
        .await
        .expect("the child is reported")
    }

    /// The hook of [`Self::attach_slow_end_hook`] ran for the child, and
    /// `notice` was recorded before it finished.
    async fn assert_told_before_the_end_hook_finished(
        &self,
        notice: &swage_storage::model::Message,
    ) {
        let hook = observe_until(async || {
            self.state
                .storage
                .list_audit_events()
                .await
                .expect("list audit events")
                .into_iter()
                .find(|event| {
                    event.event_kind == "plugin_hook_failed"
                        && event.session_id != Some(self.session_id)
                })
        })
        .await
        .expect("the child's end hook runs until its limit");
        assert!(
            notice.created_at < hook.created_at,
            "the notice waited for the child's end hook (notice {}, hook stopped {})",
            notice.created_at,
            hook.created_at
        );
    }

    async fn turn_for(&self, input: &str) -> swage_storage::model::Turn {
        self.state
            .storage
            .list_turns_by_thread(self.thread_id)
            .await
            .expect("list parent turns")
            .into_iter()
            .find(|turn| turn.user_input.as_deref() == Some(input))
            .unwrap_or_else(|| panic!("no parent turn for {input:?}"))
    }

    /// The delegation notices on the parent's thread, as (turn, content).
    async fn delegation_notices(&self) -> Vec<(Option<Uuid>, String)> {
        self.state
            .storage
            .list_messages_by_thread(self.thread_id)
            .await
            .expect("list parent messages")
            .into_iter()
            .filter(|message| message.origin == swage_storage::MessageOrigin::Delegation)
            .map(|message| (message.turn_id, message.content))
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_detached_child_that_ends_while_its_parent_works_is_reported_with_the_reply() {
    let task = "Write one alternative heading";
    let fixture = detach_fixture(vec![task]).await;

    let turn = fixture.start_turn("Delegate a heading and answer me");
    fixture.await_parent_closing().await;
    fixture.end_child(task).await;
    fixture.parent_release.notify_one();
    tokio::time::timeout(HANG_BOUND, turn)
        .await
        .expect("the parent turn ends once released")
        .expect("the parent turn task")
        .expect("the parent turn completes");

    let parent_turn = fixture.turn_for("Delegate a heading and answer me").await;
    assert_eq!(parent_turn.state, TurnState::Completed);
    // The reply could give only the launch state ...
    let launch = fixture
        .state
        .storage
        .list_tool_calls_by_turn(parent_turn.id)
        .await
        .expect("list tool calls")
        .into_iter()
        .find(|call| call.tool == "delegate")
        .expect("the delegate call is recorded");
    let launch: serde_json::Value =
        serde_json::from_str(launch.result.as_deref().expect("launch result")).unwrap();
    assert!(
        matches!(launch["status"].as_str(), Some("pending" | "processing")),
        "{launch}"
    );
    // The reply's final request was already in flight when the child ended, so
    // releasing the turn starts an automatic follow-up turn with the child's
    // result once and drains the mailbox.
    let wake_turn = observe_until(async || {
        fixture
            .state
            .storage
            .list_turns_by_thread(fixture.thread_id)
            .await
            .expect("list turns")
            .into_iter()
            .find(|turn| turn.id != parent_turn.id && turn.state.is_terminal())
    })
    .await
    .expect("follow-up turn completes for the helper result");
    let notices = fixture.delegation_notices().await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].0, Some(wake_turn.id));
    assert!(
        notices[0].1.contains(&child_marker(task)) && notices[0].1.contains("completed"),
        "{}",
        notices[0].1
    );
    assert!(
        fixture
            .state
            .storage
            .list_pending_for_agent("gateway")
            .await
            .unwrap()
            .is_empty(),
        "the delivered result no longer waits in the mailbox"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn two_detached_children_that_end_apart_are_each_reported_once_as_soon_as_the_parent_can_be_told()
 {
    let early = "Write the early heading";
    let late = "Write the late heading";
    let fixture = detach_fixture(vec![early, late]).await;

    // The early child ends while the parent is writing its closing reply; the
    // late one is still running when the parent finishes.
    let turn = fixture.start_turn("Delegate two headings");
    fixture.await_parent_closing().await;
    fixture.end_child(early).await;
    fixture.parent_release.notify_one();
    tokio::time::timeout(HANG_BOUND, turn)
        .await
        .expect("the parent turn ends once released")
        .expect("the parent turn task")
        .expect("the parent turn completes");
    let first = fixture.turn_for("Delegate two headings").await;
    let first_wake = observe_until(async || {
        fixture
            .state
            .storage
            .list_turns_by_thread(fixture.thread_id)
            .await
            .expect("list turns")
            .into_iter()
            .find(|turn| turn.id != first.id && turn.state.is_terminal())
    })
    .await
    .expect("early child triggers its wake-up turn");
    let notices = fixture.delegation_notices().await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].0, Some(first_wake.id));
    assert!(notices[0].1.contains(&child_marker(early)), "{notices:?}");

    // The late child ends after that reply, while nothing runs on the
    // parent's thread: it wakes a new turn on its own, and a subsequent
    // person turn reports nothing again.
    fixture.child_gates[late].notify_one();
    let second_wake = observe_until(async || {
        if fixture
            .state
            .turn_ownership
            .session(fixture.session_id)
            .is_held()
            .await
        {
            return None;
        }
        fixture
            .state
            .storage
            .list_turns_by_thread(fixture.thread_id)
            .await
            .expect("list turns")
            .into_iter()
            .find(|turn| {
                turn.id != first.id && turn.id != first_wake.id && turn.state.is_terminal()
            })
    })
    .await
    .expect("late child wakes its own follow-up turn");
    let notices = fixture.delegation_notices().await;
    assert_eq!(notices.len(), 2, "{notices:?}");
    assert_eq!(notices[1].0, Some(second_wake.id));
    assert!(notices[1].1.contains(&child_marker(late)), "{notices:?}");
    let next = fixture.start_turn("What came back?");
    tokio::time::timeout(HANG_BOUND, next)
        .await
        .expect("the next turn ends")
        .expect("the next turn task")
        .expect("the next turn completes");
    assert_eq!(
        fixture.delegation_notices().await.len(),
        2,
        "each child is reported once"
    );
}

/// A delegated middle child that launches a detached grandchild, then holds
/// its closing round until `middle_release`; the grandchild answers once
/// `grand_release` lets it.
struct NestedDetachProvider {
    middle_round: AtomicUsize,
    middle_closing: Arc<Notify>,
    middle_release: Arc<Notify>,
    grand_release: Arc<Notify>,
}

const MIDDLE_TASK: &str = "Launch a helper and report";
const GRAND_TASK: &str = "Help the middle child";

#[async_trait]
impl LlmProvider for NestedDetachProvider {
    fn model_id(&self) -> &str {
        "mock-nested-detach"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let request_text = request
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n\n");
        let answer_after = |gate: Arc<Notify>, content: String| {
            Box::pin(
                stream::once(async move {
                    gate.notified().await;
                    stream::iter(vec![
                        StreamChunk::Delta { content },
                        StreamChunk::Done {
                            finish_reason: None,
                        },
                    ])
                })
                .flatten(),
            ) as Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>>
        };
        if request_text.contains(&format!("Delegated Task\n\n{GRAND_TASK}")) {
            return answer_after(self.grand_release.clone(), child_marker(GRAND_TASK));
        }
        assert!(
            request_text.contains(&format!("Delegated Task\n\n{MIDDLE_TASK}")),
            "only the middle child and its helper call the model: {request_text}"
        );
        match self.middle_round.fetch_add(1, Ordering::SeqCst) {
            0 => Box::pin(stream::iter(vec![
                StreamChunk::ToolUse {
                    call_id: "delegate-grandchild".into(),
                    name: "delegate".into(),
                    arguments: serde_json::json!({
                        "target_agent": "agent-c",
                        "task": GRAND_TASK,
                        "completion_mode": "detach",
                    }),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ])),
            1 => {
                self.middle_closing.notify_one();
                answer_after(
                    self.middle_release.clone(),
                    "The helper is under way.".into(),
                )
            }
            _ => {
                assert!(
                    request_text.contains(&child_marker(GRAND_TASK)),
                    "held delegated turn must receive its grandchild's result before answering: {request_text}"
                );
                Box::pin(stream::iter(vec![
                    StreamChunk::Delta {
                        content: format!("Combined with grandchild: {}", child_marker(GRAND_TASK)),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ]))
            }
        }
    }
}

async fn exercise_nested_detached_ending(mode: DelegateCompletionMode) {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().expect("in-memory storage"));
    let topic = storage.general_scope().await.expect("default topic");
    register_test_agent(storage.as_ref(), "agent-b").await;
    register_test_agent(storage.as_ref(), "agent-c").await;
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
            user_input: Some("delegate to a middle child".to_string()),
            parent_turn_id: None,
        })
        .await
        .expect("create parent turn");
    let middle_closing = Arc::new(Notify::new());
    let middle_release = Arc::new(Notify::new());
    let grand_release = Arc::new(Notify::new());
    let provider = NestedDetachProvider {
        middle_round: AtomicUsize::new(0),
        middle_closing: middle_closing.clone(),
        middle_release: middle_release.clone(),
        grand_release: grand_release.clone(),
    };
    let state = AppState::for_test(
        Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
        Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
        Arc::new(provider) as Arc<dyn LlmProvider>,
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn crate::tool::Tool>
        ]),
        None,
    );

    let handler = GatewayDelegationHandler::unlimited_for_tests(state.clone());
    let delegation = tokio::spawn(async move {
        handler
            .handle_delegation(
                "agent-b",
                MIDDLE_TASK,
                None,
                None,
                None,
                None,
                None,
                None,
                DispatchContextComposition::default(),
                "outer-delegate",
                "gateway",
                parent_turn.id,
                topic.id,
                CancellationToken::new(),
                mode,
                false,
            )
            .await
            .map(|_| ())
    });

    // The grandchild ends while the middle child is still working.
    tokio::time::timeout(HANG_BOUND, middle_closing.notified())
        .await
        .expect("the middle child reaches its closing round");
    grand_release.notify_one();
    let grand_marker = child_marker(GRAND_TASK);
    observe_until(async || {
        state
            .storage
            .list_pending_for_agent("agent-b")
            .await
            .expect("read the middle child's mailbox")
            .iter()
            .any(|message| message.payload["response"] == grand_marker.as_str())
            .then_some(())
    })
    .await
    .expect("the grandchild's result waits while the middle child works");
    middle_release.notify_one();
    tokio::time::timeout(HANG_BOUND, delegation)
        .await
        .expect("the delegation returns")
        .expect("the delegation task")
        .expect("the middle child is delegated");

    let middle_session = storage
        .list_sessions_by_agent_id("agent-b")
        .await
        .expect("list middle sessions")
        .into_iter()
        .next()
        .expect("the middle child's session");
    let middle_thread = storage
        .list_by_session(middle_session.id)
        .await
        .expect("list middle threads")
        .into_iter()
        .next()
        .expect("the middle child's thread");
    let middle_turn = observe_until(async || {
        storage
            .list_turns_by_thread(middle_thread.id)
            .await
            .expect("list middle turns")
            .into_iter()
            .next()
            .filter(|turn| turn.state.is_terminal())
    })
    .await
    .expect("the middle child's turn ends");
    let notices = observe_until(async || {
        let notices: Vec<_> = state
            .storage
            .list_messages_by_thread(middle_thread.id)
            .await
            .expect("list middle messages")
            .into_iter()
            .filter(|message| {
                message.origin == swage_storage::MessageOrigin::Delegation
                    && message.content.contains(&grand_marker)
            })
            .collect();
        (!notices.is_empty()).then_some(notices)
    })
    .await
    .expect("the grandchild's ending is reported to the middle child");
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert_eq!(notices[0].turn_id, Some(middle_turn.id));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_waited_on_childs_detached_child_that_ends_while_it_works_is_reported_with_its_reply() {
    exercise_nested_detached_ending(DelegateCompletionMode::Wait).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_detached_childs_detached_child_that_ends_while_it_works_is_reported_with_its_reply() {
    exercise_nested_detached_ending(DelegateCompletionMode::Detach).await;
}

/// A child's end hooks can run long after its turn is recorded ended. Its
/// result is written before they are told, so a parent that ends meanwhile
/// reports the child with its reply rather than once the hooks are done.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_whose_end_hooks_are_slow_is_reported_with_the_reply_that_followed_its_end() {
    let task = "Write one alternative heading";
    let fixture = detach_fixture(vec![task]).await;
    fixture.attach_slow_end_hook().await;

    let turn = fixture.start_turn("Delegate a heading and answer me");
    fixture.await_parent_closing().await;
    fixture.end_child(task).await;
    fixture.parent_release.notify_one();
    tokio::time::timeout(HANG_BOUND, turn)
        .await
        .expect("the parent turn ends once released")
        .expect("the parent turn task")
        .expect("the parent turn completes");

    let parent_turn = fixture.turn_for("Delegate a heading and answer me").await;
    let notice = fixture.notice_of(task).await;
    assert!(
        notice.turn_id.is_some() && notice.turn_id != Some(parent_turn.id),
        "child ending while final reply was in flight wakes a follow-up turn"
    );
    fixture
        .assert_told_before_the_end_hook_finished(&notice)
        .await;
}

/// A parent that has already replied when its child ends is told as the
/// child's result is written, not once the child's end hooks are done.
#[tokio::test(flavor = "multi_thread")]
async fn a_child_whose_end_hooks_are_slow_is_reported_at_once_to_a_parent_that_has_replied() {
    let task = "Write one alternative heading";
    let fixture = detach_fixture(vec![task]).await;
    fixture.attach_slow_end_hook().await;

    let turn = fixture.start_turn("Delegate a heading and answer me");
    fixture.await_parent_closing().await;
    fixture.parent_release.notify_one();
    tokio::time::timeout(HANG_BOUND, turn)
        .await
        .expect("the parent turn ends once released")
        .expect("the parent turn task")
        .expect("the parent turn completes");
    let parent_turn = fixture.turn_for("Delegate a heading and answer me").await;
    fixture.end_child(task).await;

    let notice = fixture.notice_of(task).await;
    assert!(
        notice.turn_id.is_some() && notice.turn_id != Some(parent_turn.id),
        "the child ended after the reply and woke a follow-up turn"
    );
    fixture
        .assert_told_before_the_end_hook_finished(&notice)
        .await;
}

// -----------------------------------------------------------------------
// Mid-turn arrival, person Stop, concurrency limit, wake cap, and controls
// -----------------------------------------------------------------------

struct GatedHoldTool {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for GatedHoldTool {
    fn name(&self) -> &str {
        "gated_hold"
    }

    fn description(&self) -> &str {
        "Wait until released by the test."
    }

    fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn parameters(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, swage_core::ToolError> {
        self.entered.notify_one();
        self.release.notified().await;
        Ok(serde_json::json!({"done": true}))
    }
}

/// A helper launched with the default `delegate` (no `completion_mode`) runs
/// beside the agent; if it finishes before the parent's next model request,
/// its result enters that request wrapped in the delivered-material frame, is
/// recorded once on that turn, and triggers no duplicate wake-up turn.
#[tokio::test(flavor = "multi_thread")]
async fn detached_result_arriving_mid_turn_reaches_next_model_request_once() {
    struct MidTurnProvider {
        parent_round: AtomicUsize,
        captured_parent: Arc<std::sync::Mutex<Vec<String>>>,
        child_marker: String,
    }

    #[async_trait]
    impl LlmProvider for MidTurnProvider {
        fn model_id(&self) -> &str {
            "mock-mid-turn"
        }
        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unimplemented!()
        }
        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unimplemented!()
        }
        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
            let text = request
                .messages
                .iter()
                .map(ChatMessage::text_content)
                .collect::<Vec<_>>()
                .join("\n\n");
            if text.contains("Delegated Task\n\nFetch background summary") {
                return Box::pin(stream::iter(vec![
                    StreamChunk::Delta {
                        content: self.child_marker.clone(),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ]));
            }
            self.captured_parent
                .lock()
                .unwrap()
                .push(format!("{:?}", request.messages));
            match self.parent_round.fetch_add(1, Ordering::SeqCst) {
                0 => Box::pin(stream::iter(vec![
                    // Omit `completion_mode`: default must detach.
                    StreamChunk::ToolUse {
                        call_id: "del-default".into(),
                        name: "delegate".into(),
                        arguments: serde_json::json!({
                            "target_agent": "agent-b",
                            "task": "Fetch background summary",
                        }),
                    },
                    StreamChunk::ToolUse {
                        call_id: "hold-1".into(),
                        name: "gated_hold".into(),
                        arguments: serde_json::json!({}),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ])),
                _ => Box::pin(stream::iter(vec![
                    StreamChunk::Delta {
                        content: "Incorporated helper result in same turn.".into(),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ])),
            }
        }
    }

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    register_test_agent(storage.as_ref(), "agent-b").await;
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();

    let hold_entered = Arc::new(Notify::new());
    let hold_release = Arc::new(Notify::new());
    let captured_parent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let marker = format!("MID-TURN-{}", Uuid::new_v4());
    let provider = MidTurnProvider {
        parent_round: AtomicUsize::new(0),
        captured_parent: captured_parent.clone(),
        child_marker: marker.clone(),
    };
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>,
            Arc::new(GatedHoldTool {
                entered: hold_entered.clone(),
                release: hold_release.clone(),
            }) as Arc<dyn Tool>,
        ]),
        None,
    );

    let turn_task = {
        let state = state.clone();
        tokio::spawn(async move {
            let (tx, _rx) = mpsc::unbounded_channel();
            process_turn(
                &state,
                session.id,
                None,
                "Launch helper and work beside it",
                tx,
                Arc::new(Mutex::new(SubscriptionState::new(true))),
                None,
            )
            .await
        })
    };

    tokio::time::timeout(HANG_BOUND, hold_entered.notified())
        .await
        .expect("sibling tool entered concurrently with default-detached delegate");
    // Wait until the helper finishes and writes its Result while gated_hold is still running.
    observe_until(async || {
        storage
            .list_pending_for_agent("gateway")
            .await
            .unwrap()
            .iter()
            .any(|msg| msg.payload["response"] == marker.as_str())
            .then_some(())
    })
    .await
    .expect("helper finished while sibling tool was still running");
    hold_release.notify_one();

    tokio::time::timeout(HANG_BOUND, turn_task)
        .await
        .expect("parent turn finishes")
        .unwrap()
        .unwrap();

    let requests = captured_parent.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        2,
        "expected 2 rounds in a single turn: {requests:?}"
    );
    let frame = swage_core::DeliveredMaterialFrame::authored();
    assert!(
        requests[1].contains(&marker) && requests[1].contains(&frame.opening),
        "second round must carry the helper result inside the delivered-material frame: {}",
        requests[1]
    );
    assert!(
        storage
            .list_pending_for_agent("gateway")
            .await
            .unwrap()
            .is_empty(),
        "mailbox Result must be claimed on provider evidence"
    );
    let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
    assert_eq!(turns.len(), 1, "no redundant wake-up turn should start");
    let notices: Vec<_> = storage
        .list_messages_by_thread(thread.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| {
            m.origin == swage_storage::MessageOrigin::Delegation && m.content.contains(&marker)
        })
        .collect();
    assert_eq!(notices.len(), 1, "helper result recorded once: {notices:?}");
    assert_eq!(notices[0].turn_id, Some(turns[0].id));
}

/// Pressing Stop on an idle conversation that still has a running helper
/// cancels the helper and suppresses automatic wake-up until the person sends
/// another message.
#[tokio::test(flavor = "multi_thread")]
async fn person_stop_cancels_active_helpers_and_suppresses_auto_wake_until_next_user_message() {
    let task = "Long helper work";
    let fixture = detach_fixture(vec![task]).await;

    let turn = fixture.start_turn("Start a helper");
    fixture.await_parent_closing().await;
    fixture.parent_release.notify_one();
    tokio::time::timeout(HANG_BOUND, turn)
        .await
        .expect("launching turn ends")
        .unwrap()
        .unwrap();

    assert_eq!(
        fixture
            .state
            .active_helpers
            .list_for_session(fixture.session_id)
            .len(),
        1,
        "helper stays active after launching turn ends"
    );

    crate::turn::cancel_turn(&fixture.state, fixture.session_id)
        .await
        .expect("Stop reaches running helpers even when parent conversation is idle");

    observe_until(async || {
        fixture
            .state
            .active_helpers
            .list_for_session(fixture.session_id)
            .is_empty()
            .then_some(())
    })
    .await
    .expect("stopped helper unregisters");

    // Wait for the cancelled helper's notice to be recorded without starting a wake turn.
    observe_until(async || (!fixture.delegation_notices().await.is_empty()).then_some(()))
        .await
        .expect("stopped helper notice recorded");

    let turns = fixture
        .state
        .storage
        .list_turns_by_thread(fixture.thread_id)
        .await
        .unwrap();
    assert_eq!(
        turns.len(),
        1,
        "person Stop must prevent cancelled helper from waking a new turn"
    );
    assert!(
        fixture
            .state
            .active_helpers
            .is_person_stopped(fixture.session_id)
    );

    // Sending a new person message clears the person-stop guard.
    let next = fixture.start_turn("Resume work");
    tokio::time::timeout(HANG_BOUND, next)
        .await
        .expect("next user turn completes")
        .unwrap()
        .unwrap();
    assert!(
        !fixture
            .state
            .active_helpers
            .is_person_stopped(fixture.session_id)
    );
}

/// When more helpers are launched than the per-session concurrency limit,
/// extra helpers wait for an open slot and are never refused.
#[tokio::test(flavor = "multi_thread")]
async fn concurrency_limit_queues_excess_helpers_without_refusing() {
    struct ConcurrencyProvider {
        parent_round: AtomicUsize,
        in_flight: Arc<AtomicUsize>,
        peak: Arc<AtomicUsize>,
        completed: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl LlmProvider for ConcurrencyProvider {
        fn model_id(&self) -> &str {
            "mock-concurrency"
        }
        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unimplemented!()
        }
        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unimplemented!()
        }
        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
            let text = request
                .messages
                .iter()
                .map(ChatMessage::text_content)
                .collect::<Vec<_>>()
                .join("\n\n");
            if text.contains("Delegated Task\n\nBatch item") {
                let in_flight = self.in_flight.clone();
                let peak = self.peak.clone();
                let completed = self.completed.clone();
                return Box::pin(
                    stream::once(async move {
                        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                        peak.fetch_max(now, Ordering::SeqCst);
                        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                        in_flight.fetch_sub(1, Ordering::SeqCst);
                        completed.fetch_add(1, Ordering::SeqCst);
                        stream::iter(vec![
                            StreamChunk::Delta {
                                content: "item done".into(),
                            },
                            StreamChunk::Done {
                                finish_reason: None,
                            },
                        ])
                    })
                    .flatten(),
                );
            }
            if self.parent_round.fetch_add(1, Ordering::SeqCst) == 0 {
                let mut chunks: Vec<_> = (0..4)
                    .map(|idx| StreamChunk::ToolUse {
                        call_id: format!("batch-{idx}"),
                        name: "delegate".into(),
                        arguments: serde_json::json!({
                            "target_agent": "agent-b",
                            "task": format!("Batch item {idx}"),
                        }),
                    })
                    .collect();
                chunks.push(StreamChunk::Done {
                    finish_reason: None,
                });
                return Box::pin(stream::iter(chunks));
            }
            Box::pin(stream::iter(vec![
                StreamChunk::Delta {
                    content: "Launched all 4.".into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]))
        }
    }

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    register_test_agent(storage.as_ref(), "agent-b").await;
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let _thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();

    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let provider = ConcurrencyProvider {
        parent_round: AtomicUsize::new(0),
        in_flight: in_flight.clone(),
        peak: peak.clone(),
        completed: completed.clone(),
    };
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(provider),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>
        ]),
        None,
    );
    state.active_helpers.set_limit(2);

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        "Run 4 helpers",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("parent launches all 4 without refusing any");

    observe_until(async || (completed.load(Ordering::SeqCst) == 4).then_some(()))
        .await
        .expect("all 4 queued helpers finish");
    assert!(
        peak.load(Ordering::SeqCst) <= 2,
        "concurrency cap must hold peak <= 2, observed {}",
        peak.load(Ordering::SeqCst)
    );
    assert_eq!(
        peak.load(Ordering::SeqCst),
        2,
        "two helpers should actually run concurrently"
    );
}

/// Sends one helper off in each turn until it has sent `sends`, then rests.
/// A helper answers "pong", or fails where `fails`.
struct ChainProvider {
    sends: usize,
    fails: bool,
    launches: Arc<AtomicUsize>,
}

#[async_trait]
impl LlmProvider for ChainProvider {
    fn model_id(&self) -> &str {
        "mock-chain"
    }
    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unimplemented!()
    }
    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!()
    }
    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let says = |content: &str| {
            Box::pin(stream::iter(vec![
                StreamChunk::Delta {
                    content: content.into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]))
        };
        let text = request
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.contains("Delegated Task\n\nPing parent") {
            if self.fails {
                return Box::pin(stream::iter(vec![StreamChunk::Error {
                    message: "no such model".into(),
                }]));
            }
            return says("pong");
        }
        let after_a_call = request
            .messages
            .last()
            .is_some_and(|message| message.tool_replay().is_some());
        let sent = self.launches.load(Ordering::SeqCst);
        if after_a_call || sent == self.sends {
            return says("Resting.");
        }
        self.launches.fetch_add(1, Ordering::SeqCst);
        Box::pin(stream::iter(vec![
            StreamChunk::ToolUse {
                call_id: format!("send-{sent}"),
                name: "delegate".into(),
                arguments: serde_json::json!({
                    "target_agent": "agent-b",
                    "task": "Ping parent",
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]))
    }
}

/// One message from the person to an agent that runs on [`ChainProvider`].
async fn chain_of_helpers(sends: usize, fails: bool) -> (AppState, Uuid, Uuid, Arc<AtomicUsize>) {
    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    register_test_agent(storage.as_ref(), "agent-b").await;
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();
    let launches = Arc::new(AtomicUsize::new(0));
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(ChainProvider {
            sends,
            fails,
            launches: launches.clone(),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>
        ]),
        None,
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        "Start",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the first turn completes");
    (state, session.id, thread.id, launches)
}

/// However many follow each other, helpers that get something done keep the
/// agent going until it has nothing more to send.
#[tokio::test(flavor = "multi_thread")]
async fn helpers_that_get_something_done_keep_the_agent_going() {
    let (state, _, thread_id, _) = chain_of_helpers(14, false).await;
    let turns = observe_until(async || {
        let turns = state.storage.list_turns_by_thread(thread_id).await.unwrap();
        (turns.len() == 15 && turns.iter().all(|turn| turn.state.is_terminal())).then_some(turns)
    })
    .await
    .expect("each result starts the agent again");
    assert!(
        turns
            .iter()
            .all(|turn| turn.state == swage_storage::TurnState::Completed)
    );
}

/// Where nothing the agent sends off works, it is not started for ever, and
/// the conversation says why it rests. The person's next message goes on.
#[tokio::test(flavor = "multi_thread")]
async fn helpers_that_fail_one_after_another_leave_the_agent_resting() {
    let (state, session_id, thread_id, launches) = chain_of_helpers(usize::MAX, true).await;
    let said = observe_until(async || {
        state
            .storage
            .list_messages_by_thread(thread_id)
            .await
            .unwrap()
            .into_iter()
            .find(|message| message.content.contains("was not started again"))
    })
    .await
    .expect("the conversation says that the agent rests");
    assert_eq!(said.origin, swage_storage::MessageOrigin::Delegation);
    assert!(said.content.contains("The last 5 helpers failed"));
    let sent = launches.load(Ordering::SeqCst);
    assert_eq!(sent, 5);

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session_id,
        Some(thread_id),
        "Try once more",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the person's message runs");
    observe_until(async || (launches.load(Ordering::SeqCst) > sent + 1).then_some(()))
        .await
        .expect("a helper that fails after the person's message starts the agent again");
    crate::turn::cancel_turn(&state, session_id).await.ok();
}

/// `delegate_wait` waits for helpers (`any` / `all`), claims their results once
/// without duplicate delivery, reports `already_delivered` and `not_found`,
/// and `delegate_stop` stops one named helper without stopping its sibling or
/// waking a redundant follow-up turn.
#[tokio::test(flavor = "multi_thread")]
async fn delegate_wait_and_delegate_stop_control_detached_helpers() {
    struct ControlProvider {
        parent_round: AtomicUsize,
        fast_release: Arc<Notify>,
        slow_release: Arc<Notify>,
        captured_parent: Arc<std::sync::Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl LlmProvider for ControlProvider {
        fn model_id(&self) -> &str {
            "mock-control"
        }
        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unimplemented!()
        }
        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unimplemented!()
        }
        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
            let text = request
                .messages
                .iter()
                .map(ChatMessage::text_content)
                .collect::<Vec<_>>()
                .join("\n\n");
            if text.contains("Delegated Task\n\nFast helper job") {
                let release = self.fast_release.clone();
                return Box::pin(
                    stream::once(async move {
                        release.notified().await;
                        stream::iter(vec![
                            StreamChunk::Delta {
                                content: "FAST-ANSWER-42".into(),
                            },
                            StreamChunk::Done {
                                finish_reason: None,
                            },
                        ])
                    })
                    .flatten(),
                );
            }
            if text.contains("Delegated Task\n\nSlow helper job") {
                let release = self.slow_release.clone();
                return Box::pin(
                    stream::once(async move {
                        release.notified().await;
                        stream::iter(vec![
                            StreamChunk::Delta {
                                content: "SLOW-NEVER-FINISHED".into(),
                            },
                            StreamChunk::Done {
                                finish_reason: None,
                            },
                        ])
                    })
                    .flatten(),
                );
            }
            self.captured_parent
                .lock()
                .unwrap()
                .push(format!("{:?}", request.messages));
            match self.parent_round.fetch_add(1, Ordering::SeqCst) {
                0 => Box::pin(stream::iter(vec![
                    StreamChunk::ToolUse {
                        call_id: "del-fast".into(),
                        name: "delegate".into(),
                        arguments: serde_json::json!({
                            "target_agent": "agent-b",
                            "task": "Fast helper job",
                            "child": "fast-scout",
                        }),
                    },
                    StreamChunk::ToolUse {
                        call_id: "del-slow".into(),
                        name: "delegate".into(),
                        arguments: serde_json::json!({
                            "target_agent": "agent-b",
                            "task": "Slow helper job",
                            "child": "slow-scout",
                        }),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ])),
                1 => {
                    // Release fast helper now, then wait for any helper to finish.
                    self.fast_release.notify_one();
                    Box::pin(stream::iter(vec![
                        StreamChunk::ToolUse {
                            call_id: "wait-any".into(),
                            name: "delegate_wait".into(),
                            arguments: serde_json::json!({
                                "wait_for": "any",
                                "timeout_ms": 5000,
                            }),
                        },
                        StreamChunk::Done {
                            finish_reason: None,
                        },
                    ]))
                }
                2 => Box::pin(stream::iter(vec![
                    StreamChunk::ToolUse {
                        call_id: "stop-slow".into(),
                        name: "delegate_stop".into(),
                        arguments: serde_json::json!({
                            "id": "slow-scout",
                        }),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ])),
                _ => Box::pin(stream::iter(vec![
                    StreamChunk::Delta {
                        content: "Got fast result and stopped slow helper.".into(),
                    },
                    StreamChunk::Done {
                        finish_reason: None,
                    },
                ])),
            }
        }
    }

    let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
    let topic = storage.general_scope().await.unwrap();
    register_test_agent(storage.as_ref(), "agent-b").await;
    let session = storage.create_session(new_session(topic.id)).await.unwrap();
    let thread = ThreadStore::create(
        &*storage,
        NewThread {
            session_id: session.id,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap();

    let fast_release = Arc::new(Notify::new());
    let slow_release = Arc::new(Notify::new());
    let captured_parent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(ControlProvider {
            parent_round: AtomicUsize::new(0),
            fast_release,
            slow_release,
            captured_parent: captured_parent.clone(),
        }),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>,
            Arc::new(crate::tool::delegate_control::DelegateWaitTool) as Arc<dyn Tool>,
            Arc::new(crate::tool::delegate_control::DelegateStopTool) as Arc<dyn Tool>,
        ]),
        None,
    );

    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        &state,
        session.id,
        None,
        "Run fast and slow helpers",
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("parent turn completes");

    // Verify `delegate_wait` returned FAST-ANSWER-42 framed as delivered material.
    let requests = captured_parent.lock().unwrap().clone();
    assert_eq!(requests.len(), 4, "expected 4 parent rounds: {requests:?}");
    let frame = swage_core::DeliveredMaterialFrame::authored();
    assert!(
        requests[2].contains("FAST-ANSWER-42") && requests[2].contains(&frame.opening),
        "delegate_wait output must carry helper answer inside delivered-material frame: {}",
        requests[2]
    );

    // Wait for slow helper to unregister cleanly after delegate_stop.
    observe_until(async || {
        state
            .active_helpers
            .list_for_session(session.id)
            .is_empty()
            .then_some(())
    })
    .await
    .expect("stopped helper unregisters");

    // Neither the waited helper nor the agent-stopped helper should spawn a
    // redundant follow-up wake turn or leave pending mailbox entries.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        storage.list_turns_by_thread(thread.id).await.unwrap().len(),
        1,
        "no redundant wake-up turn after delegate_wait + delegate_stop"
    );
    assert!(
        storage
            .list_pending_for_agent("gateway")
            .await
            .unwrap()
            .is_empty(),
        "no unclaimed results left in mailbox"
    );
}
