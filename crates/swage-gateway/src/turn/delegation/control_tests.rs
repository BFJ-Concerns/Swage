//! An agent waiting for the helpers it sent off, or stopping one of them.

use std::collections::VecDeque;
use std::pin::Pin;

use async_trait::async_trait;
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use swage_config::model::RequireApprovalEntry;
use swage_core::message_rendering::render_message_for_model_context;
use swage_core::{
    CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
    ToolCompletionResponse,
};
use swage_hook::{Hook, HookEvent, HookOutcome, HookRegistration, HookRegistry};
use swage_provider::LlmProvider;
use swage_storage::fixtures::new_session;
use swage_storage::model::{NewThread, Turn, TurnState};
use swage_storage::store::{
    AgentMessageStore, ApprovalStore, MessageStore, SessionStore, ThreadStore, ToolCallStore,
    TopicStore, TurnQueueStore, TurnStore,
};
use swage_storage::{MessageOrigin, SqliteStorage};
use tokio::sync::Semaphore;

use super::*;
use crate::subscription::SubscriptionState;
use crate::test_support::{HANG_BOUND, observe_until, register_test_agent, was_given};
use crate::tool::Tool;
use crate::turn::process_turn;

const HELPERS: [(&str, &str, &str); 2] = [
    ("scout", "Measure the shelf", "SHELF-90-WIDE"),
    ("gauge", "Weigh the parcel", "PARCEL-4-KILOS"),
];

type Reply = Vec<(&'static str, Value)>;

/// Runs an agent that gives the replies it is told to, each a list of calls,
/// and its two helpers, each of which finishes when it is told to. A reply
/// that sends no helper off is held until the agent may go on.
#[derive(Clone)]
struct TwoHelpers {
    replies: Arc<std::sync::Mutex<VecDeque<Reply>>>,
    /// All that the agent has been given to go by.
    given: Arc<std::sync::Mutex<String>>,
    asked: Arc<Semaphore>,
    may_go_on: Arc<Semaphore>,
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
        let said = request
            .messages
            .iter()
            .map(render_message_for_model_context);
        self.given.lock().unwrap().extend(said);
        let mut replies = self.replies.lock().unwrap();
        let Some(calls) = replies.pop_front() else {
            return Box::pin(says("Noted."));
        };
        let sends_a_helper = calls.iter().any(|(name, _)| *name == "delegate");
        let left = replies.len();
        let reply: Vec<_> = calls
            .into_iter()
            .enumerate()
            .map(|(at, (name, arguments))| StreamChunk::ToolUse {
                call_id: format!("call-{left}-{at}"),
                name: name.into(),
                arguments,
            })
            .chain([done()])
            .collect();
        if sends_a_helper {
            return Box::pin(stream::iter(reply));
        }
        let (asked, may_go_on) = (self.asked.clone(), self.may_go_on.clone());
        Box::pin(
            stream::once(async move {
                asked.add_permits(1);
                may_go_on.acquire().await.unwrap().forget();
                stream::iter(reply)
            })
            .flatten(),
        )
    }
}

/// The call that sends off the helper that is `which` of the two.
fn sends(which: usize) -> (&'static str, Value) {
    let (child, task, _) = HELPERS[which];
    let arguments = json!({"target_agent": "agent-b", "task": task, "child": child});
    ("delegate", arguments)
}

/// The call that sends off the helper that is `which` of the two, and waits
/// for its answer.
fn waits_for(which: usize) -> (&'static str, Value) {
    let (call, mut arguments) = sends(which);
    arguments["completion_mode"] = "wait".into();
    (call, arguments)
}

/// A conversation whose agent sends helpers off and makes other calls.
struct Sent {
    storage: Arc<SqliteStorage>,
    state: AppState,
    model: TwoHelpers,
    session: Uuid,
    thread: Uuid,
}

impl Sent {
    /// Both helpers are at work, and the agent, which was asked for its next
    /// reply while they were, is about to make `call`.
    async fn then(call: &'static str, arguments: Value) -> Self {
        Self::under(None, call, arguments).await
    }

    async fn under(hook: Option<Arc<dyn Hook>>, call: &'static str, arguments: Value) -> Self {
        let replies = vec![vec![sends(0), sends(1)], vec![(call, arguments)]];
        let sent = Self::new(hook, false, replies).await;
        sent.is_asked_again().await;
        sent
    }

    /// An agent that gives `replies`, and is asked about each helper it sends
    /// where the person is to say yes to that.
    async fn new(hook: Option<Arc<dyn Hook>>, asks: bool, replies: Vec<Reply>) -> Self {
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
        let (mut state, model) = gateway(&storage, asks, replies);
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

    /// The agent has been asked for a reply that it holds.
    async fn is_asked_again(&self) {
        tokio::time::timeout(HANG_BOUND, self.model.asked.acquire())
            .await
            .expect("the agent is asked again")
            .unwrap()
            .forget();
    }

    /// Lets the agent give the reply it holds, and returns once the call in it
    /// has looked at what there is and waits for a helper.
    async fn waits(&self) {
        self.model.may_go_on.add_permits(1);
        observe_until(async || self.state.active_helpers.is_waited_for().then_some(()))
            .await
            .expect("the agent waits");
        assert!(self.call().await.status.is_none(), "it still waits");
    }

    /// The person says yes to `count` questions, each put once the one before
    /// it is answered.
    async fn says_yes(&self, count: usize) {
        for _ in 0..count {
            let question = self.is_asked().await;
            let yes = swage_agent::ApprovalDecision {
                alternative: None,
                decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                scope: swage_agent::approval::AnswerScope::Once,
                reason: None,
            };
            let taken = crate::approval_scope::decide_approval(&self.state, &question, yes).await;
            assert!(taken.is_ok(), "the answer is taken");
        }
    }

    /// The question the person has been asked.
    async fn is_asked(&self) -> swage_storage::ApprovalRequest {
        observe_until(async || {
            let asked = self.storage.list_pending_by_session(self.session).await;
            asked.unwrap().pop()
        })
        .await
        .expect("the person is asked")
    }

    /// Returns once `count` helpers that the agent waits for are at work, with
    /// which of the two the first is.
    async fn waits_for_helpers(&self, count: usize) -> usize {
        observe_until(async || {
            let mut at_work = Vec::new();
            for turn in self.turns().await {
                at_work.extend(self.storage.list_child_turns(turn.id).await.unwrap());
            }
            at_work.retain(|child| child.state == TurnState::Processing);
            let task = at_work.first()?.user_input.clone()?;
            (at_work.len() == count).then(|| usize::from(task.contains(HELPERS[1].1)))
        })
        .await
        .expect("the helpers are at work")
    }

    /// Swage closes, in good order or not, and opens again.
    async fn reopened(self, in_good_order: bool) -> Self {
        if in_good_order {
            crate::shutdown::shutdown_active_turns(&self.state).await;
        }
        let (state, model) = gateway(&self.storage, false, Vec::new());
        crate::shutdown::recover_orphaned_turns_at_startup(&state)
            .await
            .unwrap();
        crate::shutdown::recover_expired_approvals(self.storage.as_ref())
            .await
            .unwrap();
        crate::turn::deliver_waiting_at_startup(&state)
            .await
            .unwrap();
        crate::turn_queue::drain_queues_at_startup(&state)
            .await
            .unwrap();
        Self {
            state,
            model,
            ..self
        }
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
            .last_helper_result(self.thread, HELPERS[which].0)
            .await
            .unwrap()
    }

    /// The agent's first call that sends no helper, once it has begun.
    async fn call(&self) -> swage_storage::ToolCallRecord {
        self.nth_call(0).await
    }

    async fn nth_call(&self, which: usize) -> swage_storage::ToolCallRecord {
        observe_until(async || {
            let mut calls = Vec::new();
            for turn in self.turns().await {
                calls.extend(self.storage.list_tool_calls_by_turn(turn.id).await.unwrap());
            }
            calls
                .into_iter()
                .filter(|call| call.tool != "delegate")
                .nth(which)
        })
        .await
        .expect("the agent makes the call")
    }

    async fn answer(&self) -> Value {
        self.nth_answer(0).await
    }

    async fn nth_answer(&self, which: usize) -> Value {
        observe_until(async || self.nth_call(which).await.result)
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

    /// The turn that ended has let the conversation go.
    async fn is_let_go(&self) {
        observe_until(async || {
            let conversation = self.state.turn_ownership.session(self.session);
            (!conversation.is_held().await).then_some(())
        })
        .await
        .expect("the turn lets the conversation go");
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
    asks: bool,
    replies: Vec<Reply>,
) -> (AppState, TwoHelpers) {
    let model = TwoHelpers {
        replies: Arc::new(std::sync::Mutex::new(replies.into())),
        given: Arc::default(),
        asked: Arc::new(Semaphore::new(0)),
        may_go_on: Arc::new(Semaphore::new(0)),
        may_finish: std::array::from_fn(|_| Arc::new(Semaphore::new(0))),
    };
    let asked_about = asks.then(|| RequireApprovalEntry::Simple("delegate".into()));
    let config =
        crate::fixtures::unsandboxed_config_with_approvals(asked_about.into_iter().collect());
    let state = AppState::for_test(
        storage.clone(),
        storage.clone(),
        Arc::new(model.clone()),
        config,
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
    sent.waits().await;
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
        sent.waits().await;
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
    sent.model.may_go_on.add_permits(1);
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

/// The agent waits for both helpers, and has the first one's answer to come
/// from before its wait began or from during it. The other is still at work.
async fn waiting_with_one_answer_in(before_the_wait: bool) -> Sent {
    let sent = Sent::then("delegate_wait", json!({"timeout_ms": 600_000})).await;
    if before_the_wait {
        sent.finishes(0).await;
        sent.waits().await;
    } else {
        sent.waits().await;
        sent.finishes(0).await;
    }
    assert_eq!(sent.at_work(), ["gauge"]);
    assert!(sent.call().await.status.is_none(), "it waits for the other");
    sent
}

/// What a helper found before Swage closed is given once Swage opens again,
/// though the agent was waiting for another helper as well.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_a_wait_had_in_hand_outlives_swage_closing() {
    for (before_the_wait, in_good_order) in
        [(true, false), (true, true), (false, false), (false, true)]
    {
        let sent = waiting_with_one_answer_in(before_the_wait).await;
        if in_good_order {
            crate::shutdown::shutdown_active_turns(&sent.state).await;
        }

        let (state, model) = gateway(&sent.storage, false, Vec::new());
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

/// The request that the agent's reply answers may be the one that brought it a
/// helper's result. Waiting for that helper gives the result no second time.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_does_not_repeat_what_the_request_before_it_brought() {
    let replies = vec![
        vec![sends(0), sends(1)],
        vec![("delegate_stop", json!({"id": "gauge"}))],
        vec![("delegate_wait", json!({"ids": ["scout"]}))],
    ];
    let sent = Sent::new(None, false, replies).await;
    sent.is_asked_again().await;
    sent.finishes(0).await;
    sent.model.may_go_on.add_permits(1);
    sent.is_asked_again().await;
    let brought = sent
        .model
        .given
        .lock()
        .unwrap()
        .matches(HELPERS[0].2)
        .count();
    assert_eq!(brought, 1, "the request brings the result");
    sent.model.may_go_on.add_permits(1);
    sent.ended(1).await;
    let answer = sent.nth_answer(1).await;
    assert_eq!(answer["results"], json!([]), "{answer}");
    // A streamed call can start before the round's receipt is recorded.
    let route = if answer.get("in_conversation").is_some() {
        "in_conversation"
    } else {
        "already_delivered"
    };
    assert_eq!(named(&answer, route), ["scout"]);
    assert_eq!(sent.given(0).await, 1);
}

/// The person's Stop ends the wait with everything else. What had come in by
/// then is there when they write again.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_a_wait_had_in_hand_outlives_a_stop() {
    for before_the_wait in [true, false] {
        let sent = waiting_with_one_answer_in(before_the_wait).await;
        crate::turn::cancel_turn(&sent.state, sent.session)
            .await
            .unwrap();
        check_answer_after_stop(&sent).await;
    }
}

/// The helper has answered and the wait is about to give the answer when
/// the person stops the turn. The next turn must still get that answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_the_waits_last_hook_leaves_its_answer_for_later() {
    #[derive(Default)]
    struct AfterWait {
        ready: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    #[async_trait]
    impl Hook for AfterWait {
        fn name(&self) -> &str {
            "after-wait"
        }

        async fn execute(&self, event: &HookEvent) -> HookOutcome {
            if matches!(event, HookEvent::PostToolUse { tool_name, .. } if tool_name == "delegate_wait")
            {
                self.ready.notify_one();
                self.resume.notified().await;
            }
            HookOutcome::Continue
        }
    }

    let hook = Arc::new(AfterWait::default());
    let sent = Sent::under(
        Some(hook.clone()),
        "delegate_wait",
        json!({"ids": ["scout"]}),
    )
    .await;
    sent.waits().await;
    sent.finishes(0).await;
    tokio::time::timeout(HANG_BOUND, hook.ready.notified())
        .await
        .expect("the wait has an answer");
    crate::turn::cancel_turn(&sent.state, sent.session)
        .await
        .unwrap();
    hook.resume.notify_one();
    check_answer_after_stop(&sent).await;
}

async fn check_answer_after_stop(sent: &Sent) {
    let turns = sent.ended(1).await;
    assert_eq!(turns[0].state, TurnState::Cancelled);

    // What is sent while the stopped turn still lets go would wait in the
    // queue.
    sent.is_let_go().await;
    sent.starts("What do you know so far?");
    sent.ended(2).await;
    assert_eq!(sent.given(0).await, 1);
}

/// An agent may send helpers off and wait for them, or stop one, in a single
/// reply. The later call finds them, though the person was asked about each.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_finds_the_helpers_sent_off_before_it_in_the_same_reply() {
    for asks in [true, false] {
        let ids = json!(["scout", "gauge"]);
        let wait = ("delegate_wait", json!({"ids": ids, "timeout_ms": 60_000}));
        let sent = Sent::new(None, asks, vec![vec![sends(0), sends(1), wait]]).await;
        if asks {
            sent.says_yes(2).await;
        }
        sent.finishes(0).await;
        sent.finishes(1).await;
        let answer = sent.answer().await;
        assert_eq!(named(&answer, "results"), ["gauge", "scout"], "{answer}");
        sent.ended(1).await;

        let stop = ("delegate_stop", json!({"id": "gauge"}));
        let sent = Sent::new(None, asks, vec![vec![sends(0), sends(1), stop]]).await;
        if asks {
            sent.says_yes(2).await;
        }
        assert_eq!(sent.answer().await["stopped"], true);
    }
}

/// A branch of a conversation has its own helpers. An agent there neither
/// waits for one that another branch sent nor stops it, and that one's answer
/// goes to the branch that sent it.
#[tokio::test(flavor = "multi_thread")]
async fn a_branch_waits_for_its_own_helpers_and_leaves_the_others_alone() {
    let first = Sent::new(None, false, vec![vec![sends(0)]]).await;
    first.ended(1).await;
    first.is_let_go().await;
    let last = first
        .storage
        .list_messages_by_thread(first.thread)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let branch = first
        .storage
        .create_branch(first.thread, last.id, false)
        .await
        .unwrap()
        .child_thread_id;
    first.model.replies.lock().unwrap().extend([
        vec![sends(1)],
        vec![(
            "delegate_wait",
            json!({"ids": ["scout"], "timeout_ms": 600_000}),
        )],
        vec![("delegate_stop", json!({"id": "scout"}))],
        vec![("delegate_wait", json!({"timeout_ms": 600_000}))],
    ]);
    let second = Sent {
        storage: first.storage.clone(),
        state: first.state.clone(),
        model: first.model.clone(),
        session: first.session,
        thread: branch,
    };
    second.starts("And how heavy is the parcel?");
    second.model.may_go_on.add_permits(3);

    let answer = second.nth_answer(0).await;
    assert_eq!(answer["not_found"], json!(["scout"]), "{answer}");
    assert_eq!(answer["still_running"], json!([]));
    // A result offered to the request that asks to wait would
    // already be in the conversation by the time the call runs.
    observe_until(async || second.state.active_helpers.is_waited_for().then_some(()))
        .await
        .expect("the branch waits for its own helper");
    second.finishes(1).await;
    let answer = second.nth_answer(2).await;
    assert_eq!(named(&answer, "results"), ["gauge"]);
    assert_eq!(answer["still_running"], json!([]));
    assert_eq!(answer["timed_out"], false);
    assert_eq!(second.at_work(), ["scout"], "it was not stopped");
    second.ended(2).await;
    second.is_let_go().await;

    first.finishes(0).await;
    first.ended(2).await;
    assert_eq!((first.given(0).await, second.given(0).await), (1, 0));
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
    sent.waits().await;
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

/// An agent may wait for two helpers in one reply, each of which the person is
/// asked about. The question about the second is still good once the first
/// has finished, and the yes to it starts that helper.
#[tokio::test(flavor = "multi_thread")]
async fn a_helper_that_finishes_leaves_the_question_about_the_next_one_open() {
    let sent = Sent::new(None, true, vec![vec![waits_for(0), waits_for(1)]]).await;
    sent.says_yes(1).await;
    let first = sent.waits_for_helpers(1).await;
    let question = sent.is_asked().await;
    sent.finishes(first).await;
    // The call that waited for it ends just after its result is there.
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(sent.is_asked().await.id, question.id);

    sent.says_yes(1).await;
    sent.finishes(1 - first).await;
    let turns = sent.ended(1).await;
    assert_eq!(turns[0].state, TurnState::Completed);
    let calls = sent
        .storage
        .list_tool_calls_by_turn(turns[0].id)
        .await
        .unwrap();
    for (_, _, found) in HELPERS {
        assert!(
            calls.iter().any(|call| call
                .result
                .as_ref()
                .is_some_and(|answer| answer.contains(found))),
            "{calls:?}"
        );
    }
}

/// An agent that waited for a helper when Swage closed is told what became of
/// it when Swage opens again, whatever its reply was doing beside that: it had
/// the other helper's answer, or the person was being asked about the other.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_beside_other_work_outlives_swage_closing() {
    for (asks, in_good_order) in [(false, false), (false, true), (true, false), (true, true)] {
        let sent = Sent::new(None, asks, vec![vec![waits_for(0), waits_for(1)]]).await;
        let cut_off = if asks {
            sent.says_yes(1).await;
            sent.is_asked().await;
            sent.waits_for_helpers(1).await
        } else {
            sent.waits_for_helpers(2).await;
            sent.finishes(0).await;
            sent.waits_for_helpers(1).await
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let sent = sent.reopened(in_good_order).await;
        let turns = sent.ended(2).await;
        assert_eq!(turns[1].state, TurnState::Completed);
        let result = sent.result_of(cut_off).await.expect("it is answered for");
        let why = result.payload["error"].as_str().expect("it did not finish");
        let given = sent.model.given.lock().unwrap().clone();
        assert!(given.contains(why), "{given}");
        if !asks {
            assert!(given.contains(HELPERS[1 - cut_off].2), "{given}");
        }
    }
}

/// A program that runs the loop itself may take back one of the calls that
/// wait for a helper. The turn goes on waiting for the other, and is at work
/// again once that one has answered.
#[tokio::test(flavor = "multi_thread")]
async fn a_wait_that_is_taken_back_leaves_the_other_waiting() {
    struct Answers(Arc<Semaphore>);

    #[async_trait]
    impl DelegationHandler for Answers {
        async fn handle_delegation(
            &self,
            _: &str,
            _: &str,
            _: Option<&str>,
            _: Option<Value>,
            _: Option<String>,
            _: Option<swage_protocol::client::workflow::WorkerIsolation>,
            _: Option<Vec<String>>,
            _: Option<&str>,
            _: swage_core::DispatchContextComposition,
            _: &str,
            _: Option<uuid::Uuid>,
            _: &str,
            _: Uuid,
            _: Uuid,
            cancel_token: CancellationToken,
            _: swage_core::DelegateCompletionMode,
            _: bool,
        ) -> Result<swage_agent::DelegationOutcome, AgentError> {
            tokio::select! {
                () = cancel_token.cancelled() => Err(AgentError::Cancelled),
                _ = self.0.acquire() => Ok(swage_agent::DelegationOutcome::Completed(
                    json!({"response": "done"}),
                )),
            }
        }
    }

    let sent = Sent::new(None, false, Vec::new()).await;
    sent.ended(1).await;
    let topic_id = sent.storage.general_scope().await.unwrap().id;
    let turn = sent
        .storage
        .create_turn(swage_storage::NewTurn {
            thread_id: sent.thread,
            agent_id: "gateway".into(),
            state: TurnState::Processing,
            user_input: Some("How much room is there?".into()),
            parent_turn_id: None,
        })
        .await
        .unwrap();
    let may_answer = Arc::new(Semaphore::new(0));
    let folder = tempfile::tempdir().unwrap();
    let agent = swage_agent::AgentBuilder::new()
        .config(swage_agent::AgentConfig::new("gateway").with_tool_root(
            folder.path(),
            Vec::new(),
            crate::turn::ToolRootSource::ManagedScratch,
        ))
        .provider(Arc::new(sent.model.clone()))
        .storage(sent.storage.clone())
        .tool_dispatcher(crate::tool::ToolDispatcher::allow_all(vec![Arc::new(
            swage_tool::delegate::DelegateTool,
        )
            as Arc<dyn Tool>]))
        .delegation_handler(Arc::new(Answers(may_answer.clone())))
        .build()
        .unwrap();
    let hosted = swage_agent::HostedTurn::new(
        agent,
        swage_agent::context::TurnExecutionContext {
            session_id: sent.session,
            thread_id: sent.thread,
            turn_id: turn.id,
            topic_id: Some(topic_id),
        },
        Vec::new(),
        mpsc::unbounded_channel().0,
        CancellationToken::new(),
    );
    let call = |which: usize| {
        let (name, arguments) = waits_for(which);
        swage_core::ToolCall {
            call_id: format!("call-{which}"),
            name: name.into(),
            arguments,
        }
    };
    let (taken_back, kept) = (call(0), call(1));
    let (take_back, is_taken_back) = tokio::sync::oneshot::channel::<()>();
    let state = async || {
        let turn = sent.storage.get_turn(turn.id).await.unwrap().unwrap();
        (turn.state, turn.waited_helpers)
    };
    let goes = async {
        observe_until(async || (state().await.1 == 2).then_some(()))
            .await
            .expect("both calls wait");
        take_back.send(()).unwrap();
    };
    let other = async {
        let withdrawn = async {
            let _ = is_taken_back.await;
        };
        let answer = hosted.call_tool(&taken_back, 0, withdrawn).await.unwrap();
        assert!(answer.is_error, "{}", answer.content);
        assert_eq!(state().await, (TurnState::Delegating, 1));
        may_answer.add_permits(1);
    };
    let (answer, (), ()) = tokio::join!(
        hosted.call_tool(&kept, 0, std::future::pending()),
        goes,
        other
    );
    assert!(!answer.unwrap().is_error);
    assert_eq!(state().await, (TurnState::Processing, 0));
}

/// A blank name is none: helpers sent off under one are told apart as any
/// unnamed ones are. Spaces around a name are no part of it.
#[tokio::test(flavor = "multi_thread")]
async fn helpers_go_by_the_name_an_agent_can_call_them_by() {
    let called = |which: usize, name: &str| {
        let (call, mut arguments) = sends(which);
        arguments["child"] = name.into();
        (call, arguments)
    };
    let wait = ("delegate_wait", json!({"timeout_ms": 60_000}));
    let sent = Sent::new(
        None,
        false,
        vec![vec![called(0, ""), called(1, "  "), wait]],
    )
    .await;
    sent.model.may_finish[0].add_permits(1);
    sent.model.may_finish[1].add_permits(1);
    let answer = sent.answer().await;
    let results = answer["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{answer}");
    assert!(results.iter().all(|one| one.get("child_name").is_none()));
    let id = |at: usize| results[at]["delegate_message_id"].as_str().unwrap();
    assert_ne!(id(0), id(1));

    let ids = json!({"ids": ["gauge"], "timeout_ms": 60_000});
    let replies = vec![
        vec![
            called(0, " scout "),
            called(1, "gauge\n"),
            ("delegate_wait", ids),
        ],
        vec![("delegate_stop", json!({"id": " scout"}))],
    ];
    let sent = Sent::new(None, false, replies).await;
    sent.finishes(1).await;
    sent.is_asked_again().await;
    sent.model.may_go_on.add_permits(1);
    assert_eq!(named(&sent.nth_answer(0).await, "results"), ["gauge"]);
    let stopped = sent.nth_answer(1).await;
    assert_eq!(stopped["stopped"], true, "{stopped}");
}
