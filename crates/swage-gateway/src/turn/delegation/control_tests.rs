//! An agent waiting for the helpers it sent off, or stopping one of them.

use std::collections::VecDeque;
use std::pin::Pin;

use async_trait::async_trait;
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_hook::{Hook, HookEvent, HookOutcome, HookRegistration, HookRegistry};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, Turn, TurnState};
use swage_storage::store::{
    AgentMessageStore, MessageStore, SessionStore, ThreadStore, ToolCallStore, TopicStore,
    TurnQueueStore, TurnStore,
};
use swage_storage::{MessageOrigin, SqliteStorage};
use tokio::sync::Semaphore;

use super::*;
use crate::subscription::SubscriptionState;
use crate::test_support::{observe_until, register_test_agent, was_given};
use crate::tool::Tool;
use crate::turn::process_turn;

const HELPERS: [(&str, &str, &str); 2] = [
    ("scout", "Measure the shelf", "SHELF-90-WIDE"),
    ("gauge", "Weigh the parcel", "PARCEL-4-KILOS"),
];

/// Runs an agent that makes the calls it is given, one reply after another,
/// and its two helpers, each of which finishes when it is told to.
#[derive(Clone)]
struct TwoHelpers {
    calls: Arc<std::sync::Mutex<VecDeque<(&'static str, Value)>>>,
    may_finish: [Arc<Semaphore>; 2],
}

#[async_trait]
impl LlmProvider for TwoHelpers {
    fn model_id(&self) -> &str {
        "mock-two-helpers"
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unimplemented!("streaming provider only")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let done = || StreamChunk::Done {
            finish_reason: None,
        };
        let says = move |content: &str| {
            stream::iter([
                StreamChunk::Delta {
                    content: content.into(),
                },
                done(),
            ])
        };
        for ((_, task, found), may_finish) in HELPERS.iter().zip(&self.may_finish) {
            if was_given(&request, task) {
                let may_finish = may_finish.clone();
                return Box::pin(
                    stream::once(async move {
                        may_finish.acquire().await.unwrap().forget();
                        says(found)
                    })
                    .flatten(),
                );
            }
        }
        let mut calls = self.calls.lock().unwrap();
        let mut reply = Vec::new();
        // Both helpers are sent off in the one reply.
        while let Some((name, arguments)) = calls.pop_front() {
            reply.push(StreamChunk::ToolUse {
                call_id: format!("call-{}", calls.len()),
                name: name.into(),
                arguments,
            });
            if calls.front().is_none_or(|(next, _)| *next != name) {
                break;
            }
        }
        if reply.is_empty() {
            return Box::pin(says("Noted."));
        }
        reply.push(done());
        Box::pin(stream::iter(reply))
    }
}

/// A conversation whose agent sends both helpers off, then makes one more
/// call.
struct Sent {
    storage: Arc<SqliteStorage>,
    state: AppState,
    model: TwoHelpers,
    session: Uuid,
    thread: Uuid,
}

impl Sent {
    async fn then(call: &'static str, arguments: Value) -> Self {
        Self::under(None, call, arguments).await
    }

    async fn under(hook: Option<Arc<dyn Hook>>, call: &'static str, arguments: Value) -> Self {
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        register_test_agent(storage.as_ref(), "agent-b").await;
        let topic = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(new_session(topic.id))
            .await
            .unwrap()
            .id;
        let thread = NewThread {
            session_id: session,
            agent_id: "gateway".into(),
        };
        let thread = ThreadStore::create(storage.as_ref(), thread)
            .await
            .unwrap()
            .id;
        let sends = HELPERS.map(|(child, task, _)| {
            let arguments = json!({"target_agent": "agent-b", "task": task, "child": child});
            ("delegate", arguments)
        });
        let (mut state, model) = gateway(&storage, sends.into_iter().chain([(call, arguments)]));
        state.hook_registry = hook.map(|hook| {
            let mut hooks = HookRegistry::new();
            hooks.register(HookRegistration::new(hook));
            Arc::new(hooks)
        });
        let sent = Self {
            storage,
            state,
            model,
            session,
            thread,
        };
        sent.starts("How much room is there?");
        sent
    }

    fn starts(&self, message: &'static str) {
        let (state, session, thread) = (self.state.clone(), self.session, self.thread);
        tokio::spawn(async move {
            let (events, _rest) = mpsc::unbounded_channel();
            let _ = process_turn(
                &state,
                session,
                Some(thread),
                message,
                events,
                Arc::new(tokio::sync::Mutex::new(SubscriptionState::new(true))),
                None,
            )
            .await;
        });
    }

    /// Lets the helper that is `which` of the two finish, once it is at work,
    /// and returns when its result is there.
    async fn finishes(&self, which: usize) {
        self.model.may_finish[which].add_permits(1);
        observe_until(async || self.result_of(which).await.map(|_| ()))
            .await
            .expect("the helper gives its result");
    }

    async fn result_of(&self, which: usize) -> Option<swage_storage::AgentMessage> {
        self.storage
            .last_helper_result(self.session, HELPERS[which].0)
            .await
            .unwrap()
    }

    /// The agent's third call, once it has begun.
    async fn call(&self) -> swage_storage::ToolCallRecord {
        observe_until(async || {
            let turns = self.turns().await;
            let calls = match turns.first() {
                Some(turn) => self.storage.list_tool_calls_by_turn(turn.id).await.unwrap(),
                None => Vec::new(),
            };
            calls.into_iter().find(|call| call.tool != "delegate")
        })
        .await
        .expect("the agent makes the call")
    }

    async fn answer(&self) -> Value {
        observe_until(async || self.call().await.result)
            .await
            .map(|answer| serde_json::from_str(&answer).expect("the call answers in JSON"))
            .expect("the call answers")
    }

    async fn turns(&self) -> Vec<Turn> {
        self.storage
            .list_turns_by_thread(self.thread)
            .await
            .unwrap()
    }

    async fn ended(&self, count: usize) -> Vec<Turn> {
        let ended = observe_until(async || {
            let turns = self.turns().await;
            (turns.len() == count && turns.iter().all(|turn| turn.state.is_terminal()))
                .then_some(turns)
        })
        .await;
        match ended {
            Some(turns) => turns,
            None => panic!(
                "{count} turns should have ended: {:?}; still queued: {:?}",
                self.turns()
                    .await
                    .iter()
                    .map(|turn| (&turn.state, &turn.user_input, &turn.failure_message))
                    .collect::<Vec<_>>(),
                self.storage.list_queued_turn_inputs(self.session).await,
            ),
        }
    }

    /// How often the conversation was given what helper `which` found, apart
    /// from the call's own answer.
    async fn given(&self, which: usize) -> usize {
        self.storage
            .list_messages_by_thread(self.thread)
            .await
            .unwrap()
            .into_iter()
            .filter(|message| {
                message.origin == MessageOrigin::Delegation
                    && message.content.contains(HELPERS[which].2)
            })
            .count()
    }

    fn at_work(&self) -> Vec<String> {
        self.state
            .active_helpers
            .list_for_session(self.session)
            .into_iter()
            .filter_map(|helper| helper.child_name)
            .collect()
    }
}

fn gateway(
    storage: &Arc<SqliteStorage>,
    calls: impl Iterator<Item = (&'static str, Value)>,
) -> (AppState, TwoHelpers) {
    let model = TwoHelpers {
        calls: Arc::new(std::sync::Mutex::new(calls.collect())),
        may_finish: std::array::from_fn(|_| Arc::new(Semaphore::new(0))),
    };
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(model.clone()),
        swage_config::ResolvedConfig::default(),
        crate::tool::ToolDispatcher::allow_all(vec![
            Arc::new(swage_tool::delegate::DelegateTool) as Arc<dyn Tool>,
            Arc::new(crate::tool::delegate_control::DelegateWaitTool),
            Arc::new(crate::tool::delegate_control::DelegateStopTool),
        ]),
        None,
    );
    (state, model)
}

/// The helpers in one of the lists that a wait answers with.
fn named(answer: &Value, list: &str) -> Vec<String> {
    let mut names: Vec<_> = answer[list]
        .as_array()
        .unwrap()
        .iter()
        .map(|helper| helper["child_name"].as_str().unwrap().to_owned())
        .collect();
    names.sort_unstable();
    names
}

/// A wait for them all goes on while one is at work, though the other has
/// finished. Its answer is all the agent is given of either.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_for_every_helper_ends_with_the_last_of_them() {
    let sent = Sent::then("delegate_wait", json!({"timeout_ms": 60_000})).await;
    sent.call().await;
    sent.finishes(0).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(sent.call().await.status.is_none(), "one is still at work");

    sent.finishes(1).await;
    let answer = sent.answer().await;
    assert_eq!(named(&answer, "results"), ["gauge", "scout"]);
    assert_eq!(answer["still_running"], json!([]));
    assert_eq!(answer["timed_out"], false);
    for (_, _, found) in HELPERS {
        assert!(answer["results"].to_string().contains(found), "{answer}");
    }
    sent.ended(1).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(sent.turns().await.len(), 1);
    assert_eq!((sent.given(0).await, sent.given(1).await), (0, 0));
}

/// A wait for the first leaves the other at work, and so does one whose time
/// runs out. What the other finds comes by itself afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_that_ends_early_gives_what_there_is_and_leaves_the_rest_at_work() {
    for (arguments, timed_out) in [
        (json!({"wait_for": "any", "timeout_ms": 60_000}), false),
        (json!({"timeout_ms": 1_000}), true),
    ] {
        let sent = Sent::then("delegate_wait", arguments).await;
        sent.call().await;
        sent.finishes(0).await;
        let answer = sent.answer().await;
        assert_eq!(named(&answer, "results"), ["scout"]);
        assert_eq!(named(&answer, "still_running"), ["gauge"]);
        assert_eq!(answer["timed_out"], timed_out);
        assert_eq!(sent.at_work(), ["gauge"]);

        sent.ended(1).await;
        sent.finishes(1).await;
        sent.ended(2).await;
        assert_eq!((sent.given(0).await, sent.given(1).await), (0, 1));
    }
}

/// Stopping one helper leaves the other at work, and that one is heard from.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_one_helper_leaves_the_other_at_work() {
    let sent = Sent::then("delegate_stop", json!({"id": "gauge"})).await;
    assert_eq!(sent.answer().await["stopped"], true);
    sent.ended(1).await;
    observe_until(async || (sent.at_work() == ["scout"]).then_some(()))
        .await
        .expect("only the other is at work");
    observe_until(async || sent.result_of(1).await)
        .await
        .expect("the stopped helper has ended");

    sent.finishes(0).await;
    let turns = sent.ended(2).await;
    assert_eq!(turns[1].state, TurnState::Completed);
    assert_eq!(sent.given(0).await, 1);
    let told: Vec<_> = sent
        .storage
        .list_messages_by_thread(sent.thread)
        .await
        .unwrap()
        .into_iter()
        .filter(|message| message.origin == MessageOrigin::Delegation)
        .collect();
    assert_eq!(told.len(), 1, "nothing comes of the stopped one: {told:?}");
}

/// What a helper found before Swage closed is given once Swage opens again,
/// though the agent was waiting for another helper as well.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_came_during_a_wait_outlives_swage_closing() {
    for in_good_order in [false, true] {
        let sent = Sent::then("delegate_wait", json!({"timeout_ms": 600_000})).await;
        sent.call().await;
        sent.finishes(0).await;
        // The wait has seen it.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(sent.call().await.status.is_none());
        if in_good_order {
            crate::shutdown::shutdown_active_turns(&sent.state).await;
        }

        let (state, model) = gateway(&sent.storage, std::iter::empty());
        crate::shutdown::recover_orphaned_turns_at_startup(&state)
            .await
            .unwrap();
        crate::turn::deliver_waiting_at_startup(&state)
            .await
            .unwrap();
        let again = Sent {
            state,
            model,
            ..sent
        };
        observe_until(async || {
            let turns = again.turns().await;
            let settled = turns.iter().all(|turn| turn.state.is_terminal());
            (settled && again.given(0).await > 0).then_some(())
        })
        .await
        .expect("the agent is given what the helper found");
        assert_eq!(again.given(0).await, 1);
    }
}

/// The person's Stop ends the wait with everything else. What had come in by
/// then is there when they write again.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_came_during_a_wait_outlives_a_stop() {
    let sent = Sent::then("delegate_wait", json!({"timeout_ms": 600_000})).await;
    sent.call().await;
    sent.finishes(0).await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    crate::turn::cancel_turn(&sent.state, sent.session)
        .await
        .unwrap();
    let turns = sent.ended(1).await;
    assert_eq!(turns[0].state, TurnState::Cancelled);

    // What is sent while the stopped turn still lets go would wait in the queue.
    observe_until(async || {
        let conversation = sent.state.turn_ownership.session(sent.session);
        (!conversation.is_held().await).then_some(())
    })
    .await
    .expect("the stopped turn lets the conversation go");
    sent.starts("What do you know so far?");
    sent.ended(2).await;
    assert_eq!(sent.given(0).await, 1);
}

/// A result that a hook keeps from the agent is told of in the wait's answer,
/// by why it was kept and not by what it says.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_says_that_a_result_was_kept_from_the_agent() {
    struct KeepsResults;

    #[async_trait]
    impl Hook for KeepsResults {
        fn name(&self) -> &str {
            "keeps-results"
        }

        async fn execute(&self, event: &HookEvent) -> HookOutcome {
            match event {
                HookEvent::MessageReceive { kind, .. } if kind == "result" => {
                    HookOutcome::Block("quarantined".into())
                }
                _ => HookOutcome::Continue,
            }
        }
    }

    let sent = Sent::under(
        Some(Arc::new(KeepsResults)),
        "delegate_wait",
        json!({"wait_for": "any", "timeout_ms": 60_000}),
    )
    .await;
    sent.call().await;
    sent.finishes(0).await;
    let answer = sent.answer().await;
    assert_eq!(named(&answer, "results"), ["scout"]);
    let said = answer["results"][0]["answer"].as_str().unwrap();
    assert!(said.contains("quarantined"), "{said}");
    assert!(!said.contains(HELPERS[0].2), "{said}");
    sent.ended(1).await;
    let result = sent.result_of(0).await.unwrap();
    assert_eq!(result.status, swage_core::MessageStatus::Failed);
    assert_eq!(result.failure_reason.as_deref(), Some("quarantined"));
}
