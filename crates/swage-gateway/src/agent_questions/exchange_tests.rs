//! An agent asks, the person answers, and the agent goes on: whole turns, from
//! the message that starts one to what the conversation shows of it.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use futures::FutureExt;
use serde_json::{Value, json};
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_protocol::client::agent_question::{
    AgentQuestion, PersonAnswer, QuestionProgress, RespondToQuestion,
};
use swage_provider::LlmProvider;
use swage_storage::{
    MessageOrigin, NewThread, SessionStore, SqliteStorage, Storage, ThreadStore, TopicStore,
    TurnState, agent_questions::Scope,
};
use tokio::sync::{Mutex, Notify, mpsc};
use uuid::Uuid;

use super::words::{Refusal, TOOL, refusal};
use crate::{
    config_change::RouteCaller,
    error::{Json, Path},
    handlers::agent_questions::respond,
    state::AppState,
    subscription::SubscriptionState,
    test_support::{MultiRoundMockProvider, SwageHomeGuard, sandboxed_turn_config},
    tool::ask_person::AskPersonTool,
};

/// Work that goes on until the test lets it finish.
struct Measure(Arc<Notify>);

#[async_trait::async_trait]
impl swage_tool::tool::Tool for Measure {
    fn name(&self) -> &str {
        "measure"
    }
    fn description(&self) -> &str {
        "Measure the sample"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    // The test and this tool share the notification in memory.
    fn requires_device_execution(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _: Value,
        _: &dyn swage_tool::context::ToolContext,
    ) -> Result<Value, swage_core::ToolError> {
        self.0.notified().await;
        Ok(json!({"width": 32}))
    }
}

/// A model whose reply to one request, counted from zero, waits until the test
/// lets it come.
struct Held {
    model: MultiRoundMockProvider,
    at: Option<usize>,
    asked: AtomicUsize,
    reached: Notify,
    let_go: Arc<Notify>,
}

#[async_trait::async_trait]
impl LlmProvider for Held {
    fn model_id(&self) -> &str {
        self.model.model_id()
    }
    async fn complete(
        &self,
        asked: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.model.complete(asked).await
    }
    async fn complete_with_tools(
        &self,
        asked: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.model.complete_with_tools(asked).await
    }
    fn stream(
        &self,
        asked: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        let reply = self.model.stream(asked);
        if self.at != Some(self.asked.fetch_add(1, Ordering::SeqCst)) {
            return reply;
        }
        self.reached.notify_one();
        let let_go = Arc::clone(&self.let_go);
        Box::pin(
            async move {
                let_go.notified().await;
                reply
            }
            .flatten_stream(),
        )
    }
}

struct Conversation {
    state: AppState,
    store: Arc<SqliteStorage>,
    session: Uuid,
    thread: Uuid,
    measured: Arc<Notify>,
    held: Arc<Held>,
    _home: SwageHomeGuard,
}

fn says(text: &str) -> Vec<StreamChunk> {
    vec![StreamChunk::Delta {
        content: text.into(),
    }]
}

fn calls(name: &str, arguments: Value) -> Vec<StreamChunk> {
    vec![StreamChunk::ToolUse {
        call_id: Uuid::new_v4().to_string(),
        name: name.into(),
        arguments,
    }]
}

fn asks(question: &str, wait: bool) -> Vec<StreamChunk> {
    let options = json!([
        {"label": "Oak", "description": "Darkens with age."},
        {"label": "Ash", "description": "Stays pale."},
    ]);
    calls(
        TOOL,
        json!({"ask": [{"question": question, "wait": wait, "options": options}]}),
    )
}

impl Conversation {
    /// A conversation whose model answers its requests with `rounds`.
    async fn with(rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self::held_at(None, rounds).await
    }

    async fn held_at(at: Option<usize>, rounds: Vec<Vec<StreamChunk>>) -> Self {
        let held = Arc::new(Held {
            model: MultiRoundMockProvider::new(rounds),
            at,
            asked: AtomicUsize::new(0),
            reached: Notify::new(),
            let_go: Arc::new(Notify::new()),
        });
        let home = SwageHomeGuard::isolate();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let general = storage.general_scope().await.unwrap();
        let session = storage
            .create_session(swage_storage::fixtures::new_session(general.id))
            .await
            .unwrap()
            .id;
        let thread = ThreadStore::create(
            &*storage,
            NewThread {
                session_id: session,
                agent_id: "gateway".into(),
            },
        )
        .await
        .unwrap()
        .id;
        let measured = Arc::new(Notify::new());
        let state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn Storage>,
            Arc::clone(&storage) as Arc<dyn TopicStore>,
            Arc::clone(&held) as Arc<dyn LlmProvider>,
            sandboxed_turn_config(),
            crate::tool::ToolDispatcher::allow_all(vec![
                Arc::new(AskPersonTool) as Arc<dyn swage_tool::tool::Tool>,
                Arc::new(Measure(Arc::clone(&measured))),
            ]),
            None,
        )
        .with_test_sandbox();
        Self {
            state,
            store: storage,
            session,
            thread,
            measured,
            held,
            _home: home,
        }
    }

    async fn send(&self, text: &str) {
        self.send_to(self.thread, text).await;
    }

    async fn send_to(&self, thread: Uuid, text: &str) {
        self.send_with(json!({"content": text, "thread_id": thread}))
            .await;
    }

    /// Write to the agent at work, for it to read next.
    async fn send_steer(&self, text: &str) {
        let turns = self.state.storage.list_turns_by_thread(self.thread);
        let turn = turns.await.unwrap().pop().unwrap().id;
        self.send_with(json!({"content": text, "steer_turn_id": turn}))
            .await;
    }

    async fn send_with(&self, mut message: Value) {
        message["type"] = json!("send_message");
        let (tx, mut refused) = mpsc::unbounded_channel();
        crate::websocket::dispatch_client_message(
            &message.to_string(),
            &self.state,
            self.session,
            tx,
            Arc::new(Mutex::new(SubscriptionState::new(true))),
        )
        .await;
        assert!(refused.try_recv().is_err(), "the message was refused");
    }

    /// A chat linked to the conversation.
    async fn link_a_chat(&self) {
        let general = self.state.topic_store.general_scope().await.unwrap();
        self.state
            .storage
            .upsert_channel_link(swage_storage::NewChannelLink {
                integration: "dev_dm".into(),
                account: "local".into(),
                conversation: "home".into(),
                topic_id: general.id,
                agent_id: "gateway".into(),
                session_id: Some(self.session),
                home_target: None,
            })
            .await
            .unwrap();
    }

    async fn write_in_the_chat(&self, text: &str) {
        crate::channel_gateway::handle_dev_dm_inbound(
            &self.state,
            crate::channel_gateway::DevDmInboundRequest {
                account: "local".into(),
                user_id: "home".into(),
                text: text.into(),
                routing: Default::default(),
            },
        )
        .await
        .unwrap();
    }

    /// What the chat has been sent.
    async fn chat_reads(&self) -> Vec<String> {
        let sent = self.state.storage.list_delivery_records().await.unwrap();
        sent.into_iter().map(|sent| sent.content).collect()
    }

    /// The agent is at a piece of work that [`Self::measured`] ends.
    async fn at_work(&self) {
        self.comes_to("the next piece of work", async || {
            let turns = self.state.storage.list_turns_by_thread(self.thread);
            let turn = turns.await.unwrap().pop()?;
            let made = self.state.storage.list_tool_calls_by_turn(turn.id);
            let made = made.await.unwrap();
            made.into_iter().find(|call| call.tool == "measure")
        })
        .await;
    }

    async fn comes_to<T>(&self, what: &str, look: impl AsyncFn() -> Option<T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Some(found) = look().await {
                    return found;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never came to: {what}"))
    }

    async fn questions(&self) -> Vec<AgentQuestion> {
        let rows = self
            .state
            .storage
            .agent_questions(Scope::Thread(self.thread))
            .await
            .unwrap();
        rows.into_iter().map(|row| row.view).collect()
    }

    async fn first_question(&self) -> AgentQuestion {
        self.comes_to("a question", async || self.questions().await.pop())
            .await
    }

    async fn answer(&self, question: &AgentQuestion, answer: PersonAnswer) {
        let send = RespondToQuestion::Send {
            revision: question.revision,
            answer,
        };
        let _answered = respond(
            State(self.state.clone()),
            RouteCaller::PERSON,
            Path(question.id),
            Json(send),
        )
        .await
        .unwrap();
    }

    /// The replies of the first `count` turns, once all of them have ended.
    async fn replies(&self, count: usize) -> Vec<String> {
        self.comes_to("the turns' ends", async || {
            // The record of a turn is whole once it has let the conversation go.
            let ownership = self.state.turn_ownership.session(self.session);
            if ownership.holder().await.is_some() {
                return None;
            }
            let turns = self
                .state
                .storage
                .list_turns_by_thread(self.thread)
                .await
                .unwrap();
            let ended = turns.iter().all(|turn| turn.state == TurnState::Completed);
            (ended && turns.len() == count).then(|| {
                turns
                    .into_iter()
                    .map(|turn| turn.assistant_response.unwrap_or_default())
                    .collect()
            })
        })
        .await
    }

    /// What the model was sent, request by request, in each turn.
    async fn requests(&self) -> Vec<Vec<Vec<ChatMessage>>> {
        let turns = self
            .state
            .storage
            .list_turns_by_thread(self.thread)
            .await
            .unwrap();
        let mut sent = Vec::new();
        for turn in turns {
            let report = self.state.storage.get_snapshot(turn.id).await.unwrap();
            let report: Value = serde_json::from_str(&report.unwrap()).unwrap();
            let requests = report["provider_visible"]["requests"].as_array().unwrap();
            sent.push(
                requests
                    .iter()
                    .map(|request| {
                        serde_json::from_value(request["request"]["body"]["messages"].clone())
                            .unwrap()
                    })
                    .collect(),
            );
        }
        sent
    }

    /// What the conversation shows as the person's own messages.
    async fn person_reads(&self) -> Vec<String> {
        let messages = self
            .state
            .storage
            .list_messages_by_thread(self.thread)
            .await
            .unwrap();
        messages
            .into_iter()
            .filter(|message| message.origin == MessageOrigin::User)
            .map(|message| message.for_person().content)
            .collect()
    }
}

fn last(messages: &[ChatMessage]) -> String {
    serde_json::to_string(messages.last().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_the_agent_waited_for_comes_back_to_the_call_and_nowhere_else() {
    let talk = Conversation::with(vec![asks("Which wood?", true), says("Ash it is.")]).await;
    talk.send("Build the shelf").await;
    let question = talk.first_question().await;
    assert!(question.waiting);
    talk.answer(&question, PersonAnswer::Choices { indices: vec![1] })
        .await;
    assert_eq!(talk.replies(1).await, ["Ash it is."]);
    let requests = talk.requests().await.remove(0);
    assert_eq!(requests.len(), 2);
    let result = last(&requests[1]);
    assert!(result.contains("Which wood?") && result.contains("Ash"));
    assert_eq!(talk.person_reads().await, ["Build the shelf"]);
    let owed = talk.state.storage.agent_questions(Scope::PendingDelivery);
    assert!(owed.await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn work_goes_on_beside_an_optional_question_and_its_answer_joins_it() {
    let talk = Conversation::with(vec![
        asks("Which wood?", false),
        calls("measure", json!({})),
        says("Built in oak."),
    ])
    .await;
    talk.send("Build the shelf").await;
    let question = talk.first_question().await;
    assert!(!question.waiting);
    // The agent is at its next piece of work while the question stands.
    talk.at_work().await;
    talk.answer(
        &question,
        PersonAnswer::Text {
            text: "Whatever is in the shed".into(),
        },
    )
    .await;
    talk.measured.notify_one();
    assert_eq!(talk.replies(1).await, ["Built in oak."]);
    let requests = talk.requests().await.remove(0);
    // Answered, so nothing is left to bring up at the end.
    assert_eq!(requests.len(), 3);
    assert!(last(&requests[2]).contains("Whatever is in the shed"));
    // The person reads their answer, not what is written round it for the agent.
    assert_eq!(
        talk.person_reads().await,
        [
            "Build the shelf",
            "Answering “Which wood?”\n\nWhatever is in the shed"
        ]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_left_as_it_is_goes_when_the_agent_stops_and_the_reply_stands() {
    let talk = Conversation::with(vec![
        asks("Which wood?", false),
        says("The shelf is up."),
        says("Nothing more."),
    ])
    .await;
    talk.send("Build the shelf").await;
    assert_eq!(talk.replies(1).await, ["The shelf is up."]);
    let requests = talk.requests().await.remove(0);
    assert_eq!(requests.len(), 3);
    assert!(last(&requests[2]).contains("Which wood?"));
    let questions = talk.questions().await;
    // Gone from what waits for the person, and still there to be read.
    assert_eq!(questions.len(), 1);
    assert_eq!(questions[0].progress, QuestionProgress::Unanswered);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_made_to_wait_at_the_end_starts_the_agent_again_with_its_answer() {
    let talk = Conversation::with(vec![
        asks("Which wood?", false),
        says("The shelf is up in pine for now."),
        calls(
            TOOL,
            json!({"change": [{"id": "q1", "question": "Which wood for the final shelf?", "wait": true}]}),
        ),
        says("I have left that open."),
        says("Remade in ash."),
    ])
    .await;
    talk.send("Build the shelf").await;
    assert_eq!(talk.replies(1).await, ["The shelf is up in pine for now."]);
    let question = talk.first_question().await;
    assert!(question.waiting);
    assert_eq!(question.wording.question, "Which wood for the final shelf?");
    assert_eq!(question.wording.suggestions.len(), 2);
    talk.answer(&question, PersonAnswer::Choices { indices: vec![1] })
        .await;
    assert_eq!(
        talk.replies(2).await,
        ["The shelf is up in pine for now.", "Remade in ash."]
    );
    assert!(last(&talk.requests().await[1][0]).contains("Ash"));
    assert_eq!(
        talk.person_reads().await,
        [
            "Build the shelf",
            "Answering “Which wood for the final shelf?”\n\nAsh"
        ]
    );
}

/// A question left waiting is one the next turn can take up, and an agent
/// that does so has the answer in that call, whether or not it says again that
/// the question waits.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_an_earlier_turn_left_waiting_holds_the_call_that_changes_it() {
    let changed = json!({"id": "q1", "question": "Which wood for the taller shelf?"});
    let mut said_again = changed.clone();
    said_again["wait"] = json!(true);
    for change in [changed, said_again] {
        let talk = Conversation::with(vec![
            asks("Which wood?", false),
            says("The shelf is up."),
            calls(TOOL, json!({"change": [{"id": "q1", "wait": true}]})),
            says(""),
            calls(TOOL, json!({"change": [change]})),
            says("Taller, in ash."),
        ])
        .await;
        talk.send("Build the shelf").await;
        assert_eq!(talk.replies(1).await, ["The shelf is up."]);
        talk.send("Make it taller").await;
        let question = talk
            .comes_to("the changed question", async || {
                let question = talk.questions().await.pop()?;
                (question.revision == 2).then_some(question)
            })
            .await;
        assert!(question.waiting);
        talk.answer(&question, PersonAnswer::Choices { indices: vec![1] })
            .await;
        // One turn, which had its answer before it wrote its reply.
        assert_eq!(
            talk.replies(2).await,
            ["The shelf is up.", "Taller, in ash."]
        );
        let requests = talk.requests().await.remove(1);
        assert_eq!(requests.len(), 2);
        assert!(last(&requests[1]).contains("Ash"));
        assert_eq!(
            talk.person_reads().await,
            ["Build the shelf", "Make it taller"]
        );
    }
}

/// The agent is looking at what it left open when the person writes. It has
/// work again, so a question it then waits for holds the turn as any does.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_while_the_agent_settles_its_questions_lets_it_wait_for_an_answer_again() {
    let new = |question: &str| json!({"question": question, "wait": false});
    let talk = Conversation::held_at(
        Some(2),
        vec![
            calls(TOOL, json!({"ask": [new("Which wood?"), new("How high?")]})),
            says("The shelf is up."),
            calls(
                TOOL,
                json!({"change": [{"id": "q1", "question": "Which wood next time?"}]}),
            ),
            asks("Which wood for the higher shelf?", true),
            says(" Raised, in ash."),
        ],
    )
    .await;
    talk.send("Build the shelf").await;
    talk.held.reached.notified().await;
    let height = talk.questions().await.remove(1);
    talk.answer(
        &height,
        PersonAnswer::Text {
            text: "Two metres".into(),
        },
    )
    .await;
    talk.held.let_go.notify_one();
    let wood = talk
        .comes_to("the new question", async || {
            talk.questions().await.into_iter().nth(2)
        })
        .await;
    assert!(wood.waiting);
    talk.answer(&wood, PersonAnswer::Choices { indices: vec![1] })
        .await;
    assert_eq!(talk.replies(1).await, ["The shelf is up. Raised, in ash."]);
    let requests = talk.requests().await.remove(0);
    assert_eq!(requests.len(), 5);
    assert!(last(&requests[3]).contains("Two metres"));
    assert!(last(&requests[4]).contains("Ash"));
}

/// The person writes in place of answering, and the agent that waits reads it.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_sent_in_place_of_an_answer_reaches_the_agent_that_waits() {
    let talk = Conversation::with(vec![
        asks("Which wood?", true),
        says("Painted instead."),
        says(""),
    ])
    .await;
    talk.send("Build the shelf").await;
    talk.first_question().await;
    talk.send("Paint the old one").await;
    assert_eq!(talk.replies(1).await, ["Painted instead."]);
    let requests = talk.requests().await.remove(0);
    assert!(last(&requests[1]).contains("Paint the old one"));
}

/// The agent waited for this question after it was shown it, and the person's
/// message ended that wait. So it says again what becomes of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_a_message_let_go_is_shown_again_as_the_agent_finishes() {
    let talk = Conversation::with(vec![
        asks("Which wood?", false),
        says("The shelf is up."),
        calls("measure", json!({})),
        calls(TOOL, json!({"change": [{"id": "q1", "wait": true}]})),
        says(" Painted."),
        calls(TOOL, json!({"change": [{"id": "q1", "wait": true}]})),
        says(""),
    ])
    .await;
    talk.measured.notify_one();
    talk.send("Build the shelf").await;
    talk.comes_to("the wait", async || {
        talk.first_question().await.waiting.then_some(())
    })
    .await;
    talk.send("Paint the old one").await;
    assert_eq!(talk.replies(1).await, ["The shelf is up. Painted."]);
    let question = talk.first_question().await;
    assert!(question.waiting && question.progress == QuestionProgress::Open);
}

/// How an agent is asked to settle its questions can be varied, and the
/// record says what a session was given. One never asked holds no choice.
#[tokio::test(flavor = "multi_thread")]
async fn the_record_says_how_an_agent_was_asked_to_settle_its_questions() {
    use crate::experimentation::LOCATION_OPEN_QUESTIONS_REQUEST;
    use swage_config::model::ExperimentLocationConfig;

    let talk = Conversation::with(vec![
        says("Measured."),
        asks("Which wood?", false),
        says("Built."),
        says(""),
        asks("Which colour?", false),
        says("Painted."),
        says(""),
    ])
    .await;
    talk.state
        .runtime_config
        .write()
        .unwrap()
        .experimentation
        .locations
        .insert(
            LOCATION_OPEN_QUESTIONS_REQUEST.into(),
            ExperimentLocationConfig {
                enabled: true,
                forced_variant: Some("authored".into()),
            },
        );

    talk.send("Measure the wall").await;
    assert_eq!(talk.replies(1).await, ["Measured."]);
    talk.send("Build the shelf").await;
    assert_eq!(talk.replies(2).await, ["Measured.", "Built."]);
    talk.send("Paint it").await;
    assert_eq!(talk.replies(3).await, ["Measured.", "Built.", "Painted."]);

    let recorded = talk
        .state
        .storage
        .list_audit_events_by_session(talk.session)
        .await
        .unwrap();
    let choices: Vec<_> = recorded
        .iter()
        .filter(|event| event.entity_id == LOCATION_OPEN_QUESTIONS_REQUEST)
        .collect();
    assert_eq!(choices.len(), 1);
    let selection = &choices[0].metadata;
    assert_eq!(selection["variant"], "authored");
    assert_eq!(selection["reason"], "forced");
    assert_eq!(
        selection["turn_id"],
        json!(talk.questions().await[0].turn_id)
    );
}

/// What the person writes to another agent of the conversation is no word to
/// the one that asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_another_thread_leaves_the_question_waiting() {
    let talk = Conversation::with(vec![
        asks("Which wood?", true),
        says("Built in ash."),
        says("Swept."),
    ])
    .await;
    let other = ThreadStore::create(
        &*talk.state.storage,
        NewThread {
            session_id: talk.session,
            agent_id: "gateway".into(),
        },
    )
    .await
    .unwrap()
    .id;
    talk.send("Build the shelf").await;
    let wood = talk.first_question().await;
    talk.send_to(other, "Sweep the floor").await;
    assert!(talk.first_question().await.waiting);
    talk.answer(&wood, PersonAnswer::Choices { indices: vec![1] })
        .await;
    assert_eq!(talk.replies(1).await, ["Built in ash."]);
    let requests = talk.requests().await.remove(0);
    assert!(last(&requests[1]).contains("Ash"));
}

/// A linked chat's message has a turn of its own, so the agent stops waiting
/// and the message comes next.
#[tokio::test(flavor = "multi_thread")]
async fn a_linked_chats_message_does_not_wait_behind_a_question() {
    let talk = Conversation::with(vec![
        asks("Which wood?", true),
        says("The shelf can wait."),
        says(""),
        says("Painted."),
    ])
    .await;
    talk.link_a_chat().await;
    talk.send("Build the shelf").await;
    talk.first_question().await;
    talk.write_in_the_chat("Paint the old one").await;
    assert_eq!(talk.replies(2).await, ["The shelf can wait.", "Painted."]);
    let requests = talk.requests().await.remove(1);
    assert!(last(&requests[0]).contains("Paint the old one"));
}

/// A chat answers a question of a turn that was started in the browser. What
/// the turn goes on to say is the chat's to hear as well, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_chat_that_answers_a_turn_at_work_gets_its_reply() {
    for waits in [true, false] {
        let mut rounds = vec![asks("Which wood?", waits)];
        if !waits {
            rounds.push(calls("measure", json!({})));
        }
        rounds.push(says("Ash it is."));
        let talk = Conversation::with(rounds).await;
        talk.link_a_chat().await;
        talk.send("Build the shelf").await;
        talk.first_question().await;
        let code = talk
            .comes_to("the question in the chat", async || {
                let asked = talk.chat_reads().await.into_iter().next()?;
                let mut words = asked.split_whitespace();
                words.find(|word| word.starts_with("#q")).map(str::to_owned)
            })
            .await;
        if !waits {
            talk.at_work().await;
        }
        talk.write_in_the_chat(&format!("{code} Ash")).await;
        talk.measured.notify_one();
        assert_eq!(talk.replies(1).await, ["Ash it is."]);
        let heard = async || {
            let read = talk.chat_reads().await;
            read.iter().filter(|read| *read == "Ash it is.").count()
        };
        talk.comes_to("the reply in the chat", async || {
            (heard().await > 0).then_some(())
        })
        .await;
        talk.state.drain_sends().await;
        assert_eq!(heard().await, 1);
    }
}

/// A message the agent has read changes nothing about what it asks next.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_asked_after_a_message_is_read_waits_for_its_answer() {
    let talk = Conversation::with(vec![
        calls("measure", json!({})),
        asks("Which colour?", true),
        says("Painted."),
    ])
    .await;
    talk.send("Build the shelf").await;
    talk.at_work().await;
    talk.send_steer("Paint the old one").await;
    talk.measured.notify_one();
    let colour = talk.first_question().await;
    assert!(colour.waiting);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(talk.first_question().await.waiting);
    talk.answer(&colour, PersonAnswer::Choices { indices: vec![1] })
        .await;
    assert_eq!(talk.replies(1).await, ["Painted."]);
    let requests = talk.requests().await.remove(0);
    assert!(last(&requests[1]).contains("Paint the old one"));
}

/// The message came before the question, and the agent has yet to read it. So
/// it comes first, and the question does not keep it waiting.
#[tokio::test(flavor = "multi_thread")]
async fn a_question_asked_before_a_message_is_read_does_not_hold_it_up() {
    let talk = Conversation::held_at(
        Some(0),
        vec![
            asks("Which wood?", true),
            says("Painted instead."),
            says(""),
        ],
    )
    .await;
    talk.send("Build the shelf").await;
    talk.held.reached.notified().await;
    talk.send_steer("Paint the old one").await;
    talk.held.let_go.notify_one();
    assert_eq!(talk.replies(1).await, ["Painted instead."]);
    let requests = talk.requests().await.remove(0);
    let read = serde_json::to_string(&requests[1]).unwrap();
    assert!(read.contains("Paint the old one"));
}

/// A chat's message comes next, after the work the agent is at. What the
/// agent then asks does not keep it waiting.
#[tokio::test(flavor = "multi_thread")]
async fn a_chats_message_is_not_kept_behind_a_question_asked_after_it() {
    let talk = Conversation::with(vec![
        calls("measure", json!({})),
        asks("Which wood?", true),
        says("The shelf can wait."),
        says(""),
        says("Painted."),
    ])
    .await;
    talk.link_a_chat().await;
    talk.send("Build the shelf").await;
    talk.at_work().await;
    talk.write_in_the_chat("Paint the old one").await;
    talk.measured.notify_one();
    assert_eq!(talk.replies(2).await, ["The shelf can wait.", "Painted."]);
}

/// The person wrote to work that had ended by the time their message came. It
/// is not for the work going on now, whose questions they had not seen, so
/// each of those waits for its answer and the message comes next.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_to_work_that_has_ended_leaves_what_later_work_asks_waiting() {
    let talk = Conversation::with(vec![
        says("The shelf is up."),
        asks("Which wood?", true),
        asks("Which colour?", true),
        says("The table is done."),
        says("Painted."),
    ])
    .await;
    talk.send("Build the shelf").await;
    talk.replies(1).await;
    let turns = talk.state.storage.list_turns_by_thread(talk.thread);
    let shelf = turns.await.unwrap().remove(0).id;
    talk.send("Build a table").await;
    let asked = async |text: &str| {
        talk.comes_to(text, async || {
            let mut asked = talk.questions().await.into_iter();
            asked.find(|question| question.wording.question == text)
        })
        .await
    };
    for (sends, text) in [(true, "Which wood?"), (false, "Which colour?")] {
        let question = asked(text).await;
        if sends {
            let late = json!({"content": "Paint the shelf", "steer_turn_id": shelf});
            talk.send_with(late).await;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(asked(text).await.waiting, "{text}");
        talk.answer(&question, PersonAnswer::Choices { indices: vec![1] })
            .await;
    }
    let replies = ["The shelf is up.", "The table is done.", "Painted."];
    assert_eq!(talk.replies(3).await, replies);
}

/// The person chose to have this message wait its turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_message_put_in_the_queue_leaves_the_question_waiting() {
    let talk = Conversation::with(vec![
        asks("Which wood?", true),
        says("Ash it is."),
        says("Swept."),
    ])
    .await;
    talk.send("Build the shelf").await;
    let wood = talk.first_question().await;
    talk.send_with(json!({"content": "Sweep up", "queue_only": true}))
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(talk.first_question().await.waiting);
    talk.answer(&wood, PersonAnswer::Choices { indices: vec![1] })
        .await;
    assert_eq!(talk.replies(2).await, ["Ash it is.", "Swept."]);
}

/// The person answers the wording in front of them while the agent changes it.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_crosses_a_change_says_which_wording_it_was_given_to() {
    let talk = Conversation::with(vec![
        asks("Which wood?", true),
        calls(
            TOOL,
            json!({"ask": [{"question": "Which finish?", "wait": false}]}),
        ),
        calls(
            TOOL,
            json!({"change": [{"id": "q2", "question": "Which varnish?", "wait": true}]}),
        ),
        says("Done."),
    ])
    .await;
    talk.send("Build the shelf").await;
    let wood = talk.first_question().await;
    talk.answer(&wood, PersonAnswer::UseJudgement).await;
    let varnish = talk
        .comes_to("the changed question", async || {
            talk.questions().await.pop().filter(|q| q.revision == 2)
        })
        .await;
    assert!(varnish.waiting);
    let seen_before = AgentQuestion {
        revision: 1,
        ..varnish
    };
    talk.answer(
        &seen_before,
        PersonAnswer::Text {
            text: "Matt".into(),
        },
    )
    .await;
    assert_eq!(talk.replies(1).await, ["Done."]);
    let requests = talk.requests().await.remove(0);
    let result = last(&requests[3]);
    for told in ["Matt", "Which finish?", "Which varnish?"] {
        assert!(result.contains(told), "{told} is not in {result}");
    }
}

/// The person's time limit ends a wait, and the question goes with the turn.
/// An agent that returns to it in a later turn hears that the time ran out,
/// not that it may ask the same thing again.
#[tokio::test(flavor = "multi_thread")]
async fn changing_a_question_whose_time_ran_out_does_not_invite_another_wait() {
    let talk = Conversation::with(vec![
        asks("Which wood?", true),
        says("Built in oak."),
        calls(TOOL, json!({"change": [{"id": "q1", "wait": true}]})),
        says("Oak it stays."),
    ])
    .await;
    talk.send("Build the shelf").await;
    assert!(talk.first_question().await.waiting);
    let passed = talk.store.with_conn(|conn| {
        conn.execute(
            "UPDATE agent_questions
             SET record = json_set(record, '$.view.deadline', '2020-01-01T00:00:00Z')",
            [],
        )
    });
    assert_eq!(passed.await.unwrap(), 1);
    crate::service::announce_session_updated(&talk.state.broadcast, talk.session);
    assert_eq!(talk.replies(1).await, ["Built in oak."]);
    talk.send("Is it done?").await;
    assert_eq!(talk.replies(2).await[1], "Oak it stays.");
    let requests = talk.requests().await.remove(1);
    let told = last(&requests[1]);
    let refused = serde_json::to_string(&refusal(&Refusal::RanOut("q1"))).unwrap();
    assert!(told.contains(refused.trim_matches('"')), "{told}");
    let [question] = talk.questions().await.try_into().unwrap();
    assert!(question.timed_out && question.progress == QuestionProgress::Unanswered);
}

/// A call that cannot be applied changes nothing, and the agent can put it
/// right.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_with_a_fault_is_refused_whole() {
    let option = |label: &str| json!({"label": label, "description": "One of them."});
    let faults = [
        json!({}),
        json!({"ask": [{"question": " ", "wait": false}]}),
        json!({"ask": [{"question": "Which?", "wait": false, "options": [option("A"), option("A")]}]}),
        json!({"ask": [{"question": "Which?", "wait": false, "options": [option("")]}]}),
        json!({"ask": [{"question": "Which?", "wait": false}], "withdraw": ["q9"]}),
        json!({"ask": [{"question": "Which?", "wait": false}], "withdraw": ["the first"]}),
    ];
    let mut rounds: Vec<_> = faults
        .iter()
        .map(|call| calls(TOOL, call.clone()))
        .collect();
    rounds.push(says("Done."));
    let talk = Conversation::with(rounds).await;
    talk.send("Build the shelf").await;
    assert_eq!(talk.replies(1).await, ["Done."]);
    assert!(talk.questions().await.is_empty());
    let turn = talk
        .state
        .storage
        .list_turns_by_thread(talk.thread)
        .await
        .unwrap()
        .remove(0);
    let made = talk
        .state
        .storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .unwrap();
    assert_eq!(made.len(), faults.len());
    assert!(
        made.iter()
            .all(|call| call.status.as_deref() == Some("error"))
    );
}
