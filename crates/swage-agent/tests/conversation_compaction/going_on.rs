//! A conversation that can be used goes on, and its record says what was
//! done. The model here has a real limit, for what it is sent and for the
//! reply it is asked for, and refuses what goes over it.

use super::*;
use swage_agent::Agent;
use swage_context::{
    succession::{self, wording},
    tokeniser::{TiktokenTokeniser, Tokeniser},
};
use swage_core::ContentPart;
use swage_provider::{
    CallObservation,
    failover::FailoverProvider,
    retry::{RetryConfig, RetryProvider},
};

/// What the writer does with a request for a summary.
#[derive(Clone, Copy, PartialEq)]
enum Writing {
    Answers,
    /// The turn is stopped while the nth request waits for its answer.
    StoppedAt(usize),
    /// The turn is stopped before the nth request has left.
    StoppedBefore(usize),
    /// Something other than the model stops the call, in a model's words.
    Withheld,
}

struct Model {
    limit: usize,
    writing: Writing,
    /// What the writer adds to every reply.
    padding: usize,
    /// How much of a request for a summary it says that it read.
    read: Option<u32>,
    /// The room its adapter asks for a reply where a request names none.
    reply: Option<u32>,
    stop: CancellationToken,
    conversation: StreamingProvider,
    /// The material of each request for a summary, and whether it was
    /// answered.
    asked: Mutex<Vec<(String, bool)>>,
}

const KEEP_CLAUSES: &str = "Keep the number of every clause.";

/// The `code-…` and `clause-…` words of `text`, each once, in order.
fn marked<'a>(text: &'a str, mark: &str) -> Vec<&'a str> {
    let mut found = Vec::new();
    for word in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        if word.starts_with(mark) && !found.contains(&word) {
            found.push(word);
        }
    }
    found
}

impl Model {
    fn new(limit: usize, rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            limit,
            writing: Writing::Answers,
            padding: 0,
            read: None,
            reply: None,
            stop: CancellationToken::new(),
            conversation: StreamingProvider {
                input_limit: Some(limit),
                ..StreamingProvider::new(rounds)
            },
            asked: Mutex::default(),
        }
    }

    fn answered(&self) -> Vec<String> {
        let asked = self.asked.lock().expect("writing requests");
        let answered = asked.iter().filter(|(_, answered)| *answered);
        answered.map(|(body, _)| body.clone()).collect()
    }

    fn sent(&self) -> Vec<String> {
        let requests = self.conversation.requests();
        let text = |r: &CompletionRequest| swage_core::transcript_for_model_context(&r.messages);
        requests.iter().map(text).collect()
    }
}

#[async_trait]
impl LlmProvider for Model {
    fn model_id(&self) -> &str {
        self.conversation.model_id()
    }

    fn stream(
        &self,
        mut request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        request.max_tokens = request.max_tokens.or(self.reply);
        self.conversation.stream(request)
    }

    fn provider_request_snapshot(&self, request: &CompletionRequest, _: bool) -> serde_json::Value {
        json!({ "body": { "max_tokens": request.max_tokens.or(self.reply) } })
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("summaries use plain completions")
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unreachable!("a summary is asked for with a report of what was sent")
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &swage_provider::CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        let body = request.messages.last().expect("material").text_content();
        let size = TiktokenTokeniser::new(self.model_id()).count_messages(&request.messages);
        let fits = size + request.max_tokens.unwrap_or_default() as usize <= self.limit;
        let number = {
            let mut asked = self.asked.lock().expect("writing requests");
            asked.push((body.clone(), fits && self.writing == Writing::Answers));
            asked.len()
        };
        if self.writing == Writing::StoppedBefore(number) {
            self.stop.cancel();
            return std::future::pending().await;
        }
        if self.writing == Writing::Withheld {
            return Err(ProviderError::CallStopped {
                provider: "streaming-mock".into(),
                reason: "prompt is too long".into(),
                sent: false,
                address_refused: false,
            });
        }
        report(CallObservation::RequestSent {
            model: self.model_id().into(),
            request: json!({ "body": {
                "messages": request.messages.iter().map(|message| json!({
                    "role": message.role().to_string(),
                    "content": message.text_content(),
                })).collect::<Vec<_>>(),
                "max_tokens": request.max_tokens,
            } }),
        });
        if self.writing == Writing::StoppedAt(number) {
            self.stop.cancel();
            return std::future::pending().await;
        }
        if !fits {
            return Err(ProviderError::InvalidRequest {
                message: "maximum context length exceeded".into(),
            });
        }
        // A detail is kept only by a writer that was told to keep it.
        let mut points = marked(&body, "code-");
        if body.contains(KEEP_CLAUSES) {
            points.push(KEEP_CLAUSES);
            points.extend(marked(&body, "clause-"));
        }
        Ok(CompletionResponse {
            content: format!(
                "Done:\n- The assistant went carefully through everything in this part of the \
                 conversation and made a note of each of the points that somebody going on with \
                 the work might want to come back to: {}{}",
                points.join(" "),
                " and so on".repeat(self.padding)
            ),
            usage: self.read.map(|read| swage_core::TokenUsage::new(read, 100)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }
}

/// A person's conversation with a model, over as many turns as it takes.
struct Chat {
    storage: Arc<SqliteStorage>,
    topic: Topic,
    session: Session,
    thread: Thread,
    history: Vec<ChatMessage>,
}

impl Chat {
    async fn new() -> Self {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        Self {
            storage,
            topic,
            session,
            thread,
            history: Vec::new(),
        }
    }

    async fn said(&mut self, role: Role, text: &str) -> Uuid {
        let message = swage_storage::fixtures::append_message(self.thread.id, role, text);
        let row = self.storage.append_message(message).await.expect("stored");
        self.history
            .push(ChatMessage::new(role, text).with_record_id(row.id));
        row.id
    }

    async fn showed(&mut self, question: &str) -> Uuid {
        let id = self.said(Role::User, question).await;
        *self.history.last_mut().expect("the question") = ChatMessage::new_parts(
            Role::User,
            vec![
                ContentPart::Text {
                    text: question.into(),
                },
                ContentPart::ImageUrl {
                    url: "data:image/png;base64,iVBORw0KGgo=".into(),
                },
            ],
        )
        .with_record_id(id);
        id
    }

    fn agent(
        &self,
        model: &Arc<impl LlmProvider + 'static>,
        window: Option<u64>,
        configure: impl FnOnce(&mut AgentConfig),
        results: fn(usize) -> serde_json::Value,
    ) -> Agent {
        let mut config = resolved_config("agent-a");
        config.context_window = window;
        configure(&mut config);
        AgentBuilder::new()
            .config(config)
            .provider(model.clone())
            .storage(self.storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([Arc::new(CountingTool {
                result: results,
                ..CountingTool::new()
            }) as Arc<dyn Tool>]))
            .build()
            .expect("an agent")
    }

    /// One turn. What it did joins the history the next one is given.
    async fn ask(
        &mut self,
        agent: &Agent,
        stop: &CancellationToken,
        text: &str,
    ) -> (Result<(), AgentError>, Vec<CompactionRecord>) {
        self.said(Role::User, text).await;
        let mut request = test_request(self.topic.id, self.session.id, self.thread.id, text, None);
        request.cancellation_token = stop.clone();
        request.assembled_context = self.history.clone();
        let (events, received) = mpsc::unbounded_channel();
        let result = agent.process_turn_streaming(request, events).await;
        let records = drain_events(received)
            .into_iter()
            .filter_map(|event| match event {
                AgentEvent::CompactionApplied { record, .. } => Some(record),
                _ => None,
            })
            .collect();
        let result = match result {
            Ok(reply) => {
                let rows = self.storage.list_messages_by_thread(self.thread.id).await;
                let row = rows
                    .expect("stored messages")
                    .into_iter()
                    .find(|m| m.turn_id == Some(reply.turn_id) && m.role == Role::Assistant)
                    .expect("the reply");
                self.history = replay_tool_rounds(
                    &self.storage,
                    reply.turn_id,
                    std::mem::take(&mut self.history),
                    None,
                    ChatMessage::new(Role::Assistant, row.content).with_record_id(row.id),
                )
                .await;
                Ok(())
            }
            Err(error) => Err(error),
        };
        (result, records)
    }

    async fn saved(&self) -> Vec<swage_storage::ConversationStretch> {
        let saved = self.storage.conversation_stretches(self.thread.id).await;
        saved.expect("saved stretches")
    }
}

/// Each of `facts` once, in this order.
fn once_in_order(text: &str, facts: &[&str]) {
    let mut rest = text;
    for fact in facts {
        assert_eq!(text.matches(fact).count(), 1, "{fact} in {text}");
        rest = rest
            .split_once(fact)
            .unwrap_or_else(|| panic!("{fact} out of order in {text}"))
            .1;
    }
}

fn pictures(request: &CompletionRequest) -> usize {
    let parts = request.messages.iter().flat_map(ChatMessage::content);
    parts
        .filter(|part| matches!(part, ContentPart::ImageUrl { .. }))
        .count()
}

fn long_result(call: usize) -> serde_json::Value {
    json!({ "code": format!("code-{call}"), "terms": " paragraph".repeat(3000) })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_short_exchange_with_a_picture_stays_while_later_results_make_room() {
    let mut chat = Chat::new().await;
    let shown = chat.showed("What is this?").await;
    let told = chat.said(Role::Assistant, "A red door.").await;
    let mut rounds = counting_rounds(4);
    rounds.extend(counting_rounds(3));
    let model = Arc::new(Model::new(8192, rounds));
    let agent = chat.agent(&model, Some(8192), |_| {}, long_result);
    for question in ["Read the four deeds.", "And the three leases?"] {
        let (result, records) = chat.ask(&agent, &model.stop, question).await;
        result.expect("there is room to make");
        assert!(!records.is_empty());
    }
    let requests = model.conversation.requests();
    for request in &requests {
        assert_eq!(pictures(request), 1);
    }
    let sent = model.sent();
    let door = ["What is this?", "A red door."];
    once_in_order(
        &sent[4],
        &[&door[..], &["four deeds", "code-1", "code-2", "code-3"]].concat(),
    );
    for request in &sent[5..] {
        let codes = ["code-1", "code-2", "code-3", "code-4"];
        once_in_order(
            request,
            &[&door[..], &["four deeds"], &codes, &["three leases"]].concat(),
        );
    }
    once_in_order(&sent[8], &["three leases", "code-5", "code-6", "code-7"]);
    let covered = chat.saved().await.into_iter().flat_map(|s| s.covered);
    let covered = covered.collect::<Vec<_>>();
    assert!(!covered.contains(&shown) && !covered.contains(&told));
    let mut once = covered.clone();
    once.sort_unstable();
    once.dedup();
    assert_eq!(once.len(), covered.len());
}

/// Where only the picture stands in the way, what was said about it is kept
/// for this turn, and the thread still has the exchange whole.
#[tokio::test(flavor = "multi_thread")]
async fn a_picture_gives_way_to_its_words_where_nothing_else_can() {
    let mut chat = Chat::new().await;
    chat.showed("What is this?").await;
    chat.said(Role::Assistant, "A red door.").await;
    let model = Arc::new(Model::new(4096, vec![done()]));
    let agent = chat.agent(&model, Some(4096), |_| {}, long_result);
    let long = format!("Paint it blue.{}", " brush".repeat(2400));
    let (result, records) = chat.ask(&agent, &model.stop, &long).await;
    result.expect("the words fit");
    let requests = model.conversation.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(pictures(&requests[0]), 0);
    once_in_order(
        &model.sent()[0],
        &["What is this?", "A red door.", "Paint it blue."],
    );
    // The agent is told that it has the messages, and nothing untrue of
    // the picture or of a summary it was not given.
    let sent = &model.sent()[0];
    assert!(sent.contains(wording::OPENING_MESSAGES_ALONE));
    assert!(!sent.contains(wording::OPENING_UNSTORED_ALONE));
    assert!(!sent.contains(swage_core::model_images::IMAGE_NOT_SENT));
    assert!(chat.saved().await.is_empty());
    // No summary was written, and there was none from before. That is how
    // the request was made to fit, and not a failure to.
    let [record] = &records[..] else {
        panic!("one pass: {records:?}")
    };
    assert_eq!(record.actual_strategy, succession::OWN_WORDS_STRATEGY);
    assert_eq!(record.failure_reason, None);
    assert!(record.tokens_after < record.tokens_before);
    assert_eq!(record.calls.len(), 1, "the one that was no shorter");
}

/// A refusal is the first sign that a window is smaller than it was taken
/// for. What is given up after one is still only what has to be.
#[tokio::test(flavor = "multi_thread")]
async fn a_picture_stays_after_a_refusal_where_later_work_makes_room() {
    for (limit, window) in [
        (8192, Some(8192)),
        (8192, None),
        (4096, None),
        (4096, Some(32_768)),
    ] {
        for note in [false, true] {
            let mut chat = Chat::new().await;
            chat.showed("What is this?").await;
            chat.said(Role::Assistant, "A red door.").await;
            if note {
                chat.history
                    .push(ChatMessage::new(Role::Assistant, "A passing note."));
            }
            let model = Arc::new(Model::new(limit, counting_rounds(1)));
            let agent = chat.agent(
                &model,
                window,
                |_| {},
                |_| json!({ "code": "code-1", "terms": " paragraph".repeat(9800) }),
            );
            let (result, records) = chat.ask(&agent, &model.stop, "Read the deed.").await;
            result.expect("there is room to make");
            let requests = model.conversation.requests();
            let last = requests.last().expect("the last request");
            assert_eq!(pictures(last), 1, "{limit} of {window:?}, note: {note}");
            let sent = model.sent();
            let facts = ["What is this?", "A red door.", "Read the deed.", "code-1"];
            once_in_order(sent.last().expect("its text"), &facts);
            assert_eq!(chat.saved().await.len(), 1);
            let [record] = &records[..] else {
                panic!("one pass: {records:?}")
            };
            assert_eq!(record.actual_strategy, succession::THRESHOLD_STRATEGY);
            assert_eq!(record.failure_reason, None, "the cut made the room");
            assert!(record.tokens_after < record.tokens_before);
        }
    }
}

/// A summary that came out no shorter is not used. The one from before is
/// then what the conversation goes on from.
#[tokio::test(flavor = "multi_thread")]
async fn a_pass_that_goes_on_from_saved_summaries_says_so() {
    let mut chat = Chat::new().await;
    let mut rounds = counting_rounds(1);
    rounds.push(done());
    let model = Arc::new(Model::new(4096, rounds));
    let agent = chat.agent(&model, Some(4096), |_| {}, long_result);
    let first = format!("Read the deed.{}", " page".repeat(1500));
    let (done, _) = chat.ask(&agent, &model.stop, &first).await;
    done.expect("the first turn");
    assert_eq!(chat.saved().await.len(), 1);
    let second = format!("Paint the door.{}", " brush".repeat(1900));
    let (done, records) = chat.ask(&agent, &model.stop, &second).await;
    done.expect("the summary stands for the first question");
    let record = records.last().expect("the question gave way");
    assert_eq!(record.actual_strategy, succession::SAVED_TEXTS_STRATEGY);
    assert_eq!(record.failure_reason, None);
}

/// Who writes the summaries after a refusal.
enum Step {
    /// A model with more room, by the name its provider gives it.
    Elsewhere(Model, &'static str),
    /// The conversation's own model, sent the request as it was made.
    Forwards(Arc<Model>),
    /// The same, sent less than was asked and for a shorter reply.
    Shortens(Arc<Model>),
}

#[async_trait]
impl CompactionSummariser for Step {
    async fn summarise(
        &self,
        mut request: CompletionRequest,
        calls: &mut Vec<SuccessionCall>,
    ) -> Result<String, SuccessionError> {
        let model = match self {
            Self::Elsewhere(model, name) => {
                let answer = succession::complete_summary(model, request, calls).await;
                calls.last_mut().expect("the call").model = (*name).into();
                return answer;
            }
            Self::Forwards(model) => model,
            Self::Shortens(model) => {
                for message in &mut request.messages {
                    let text = message.text_content();
                    let text = text.replace(" paragraph", "").replace(" brush", "");
                    *message = ChatMessage::new(message.role(), text);
                }
                request.max_tokens = Some(256);
                model
            }
        };
        succession::complete_conversation_summary(model.as_ref(), request, calls).await
    }
}

/// There is only one more attempt after a refusal, and it has to go through.
/// The picture stays only on what this model is seen to take: what another
/// could read says nothing of it, whatever it is called, and nor does a
/// request that was made shorter before it left.
#[tokio::test(flavor = "multi_thread")]
async fn a_picture_stays_after_a_refusal_only_on_what_the_same_model_took() {
    type Writes = fn(&Arc<Model>) -> Step;
    fn larger(name: &'static str) -> Step {
        Step::Elsewhere(Model::new(200_000, vec![]), name)
    }
    let long = format!("Paint it blue.{}", " brush".repeat(2400));
    let short = "Paint it blue.";
    let cases: [(&str, Writes, &str, Option<u32>, usize); 7] = [
        ("another model", |_| larger("larger"), &long, None, 0),
        (
            "a like name",
            |_| larger("streaming-mock-large"),
            &long,
            None,
            0,
        ),
        (
            "the same name",
            |_| larger("streaming-mock"),
            &long,
            None,
            0,
        ),
        (
            "made shorter",
            |own| Step::Shortens(own.clone()),
            &long,
            None,
            0,
        ),
        (
            "as it was",
            |own| Step::Forwards(own.clone()),
            &long,
            None,
            0,
        ),
        (
            "partly read",
            |own| Step::Forwards(own.clone()),
            short,
            Some(900),
            0,
        ),
        (
            "with room",
            |own| Step::Forwards(own.clone()),
            short,
            None,
            1,
        ),
    ];
    for (case, writes, question, read, kept) in cases {
        let mut chat = Chat::new().await;
        chat.showed("What is this?").await;
        chat.said(Role::Assistant, "A red door.").await;
        let mut model = Model::new(4096, counting_rounds(1));
        model.read = read;
        let model = Arc::new(model);
        let mut config = resolved_config("agent-a");
        config.context_window = None;
        let tool = Arc::new(CountingTool {
            result: |_| json!({ "code": "code-1", "terms": " paragraph".repeat(9800) }),
            ..CountingTool::new()
        });
        let agent = AgentBuilder::new()
            .config(config)
            .provider(model.clone())
            .storage(chat.storage.clone())
            .compaction_summariser(Arc::new(writes(&model)))
            .tool_dispatcher(ToolDispatcher::allow_all([tool.clone() as Arc<dyn Tool>]))
            .build()
            .expect("an agent");
        let (result, _) = chat.ask(&agent, &model.stop, question).await;
        result.unwrap_or_else(|error| panic!("{case}: {error}"));
        assert_eq!(tool.call_count(), 1, "{case}");
        let requests = model.conversation.requests();
        assert_eq!(requests.len(), 3, "{case}: one refused, and one more");
        assert_eq!(pictures(&requests[2]), kept, "{case}");
        let facts = ["What is this?", "A red door.", question, "code-1"];
        once_in_order(&model.sent()[2], &facts);
    }
}

/// A model counts all the room asked for a reply, however much of its window
/// that is, and whether the person's settings or the adapter asks for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_picture_stays_after_a_refusal_only_where_the_whole_reply_fits_too() {
    for (reply, kept) in [(700, 1), (2048, 0), (2200, 0)] {
        for window in [None, Some(32_768)] {
            for note in [false, true] {
                for by_adapter in [false, true] {
                    let case = format!("{reply} of {window:?}, {note}, {by_adapter}");
                    let mut chat = Chat::new().await;
                    chat.showed("What is this?").await;
                    chat.said(Role::Assistant, "A red door.").await;
                    if note {
                        chat.history
                            .push(ChatMessage::new(Role::Assistant, "A passing note."));
                    }
                    let mut model = Model::new(4096, counting_rounds(1));
                    model.reply = by_adapter.then_some(reply);
                    let model = Arc::new(model);
                    let agent = chat.agent(
                        &model,
                        window,
                        |config| config.max_tokens = (!by_adapter).then_some(reply),
                        |_| json!({ "code": "code-1", "terms": " paragraph".repeat(9800) }),
                    );
                    let (result, _) = chat.ask(&agent, &model.stop, "Read the deed.").await;
                    result.unwrap_or_else(|error| panic!("{case}: {error}"));
                    let requests = model.conversation.requests();
                    assert_eq!(requests.len(), 3, "{case}: one refused, and one more");
                    assert_eq!(pictures(&requests[2]), kept, "{case}");
                    let facts = ["What is this?", "A red door.", "Read the deed.", "code-1"];
                    once_in_order(&model.sent()[2], &facts);
                }
            }
        }
    }
}

/// The questions behind saved work are given up on the same terms.
#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_question_stays_after_a_refusal_where_later_work_makes_room() {
    for (reply, kept) in [(None, true), (Some(5500), true), (Some(7000), false)] {
        let mut chat = Chat::new().await;
        let mut rounds = counting_rounds(3);
        rounds.extend(counting_rounds(1));
        let model = Arc::new(Model::new(8192, rounds));
        let result = |_| json!({ "code": "code-1", "terms": " paragraph".repeat(5000) });
        let first = chat.agent(&model, Some(8192), |_| {}, result);
        let first_question = format!("Read the three deeds.{}", " page".repeat(600));
        let (done, _) = chat.ask(&first, &model.stop, &first_question).await;
        done.expect("the first turn");
        assert!(!chat.saved().await.is_empty());
        let second = chat.agent(
            &model,
            None,
            |config| config.max_tokens = reply,
            |_| json!({ "code": "code-2", "terms": " paragraph".repeat(9800) }),
        );
        let (done, records) = chat.ask(&second, &model.stop, "And the lease.").await;
        done.expect("there is room to make");
        assert!(records.iter().all(|record| record.failure_reason.is_none()));
        let sent = model.sent();
        let facts = ["Read the three deeds.", "And the lease.", "code-2"];
        let last = sent.last().expect("its text");
        once_in_order(last, &facts[usize::from(!kept)..]);
        assert_eq!(last.contains(facts[0]), kept);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cut_nobody_needed_cannot_fill_the_window() {
    let mut chat = Chat::new().await;
    for _ in 0..3 {
        chat.said(Role::User, "Is the kettle on?").await;
        chat.said(Role::Assistant, "Nearly.").await;
    }
    let model = Arc::new(Model::new(4096, vec![done()]));
    let few = |config: &mut AgentConfig| {
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(3);
    };
    let agent = chat.agent(&model, Some(4096), few, long_result);
    let long = format!("Pour this.{}", " tea".repeat(3050));
    let (result, _) = chat.ask(&agent, &model.stop, &long).await;
    result.expect("the request fits as it is");
    assert!(model.answered().is_empty(), "nothing was paid for");
    assert_eq!(model.sent()[0].matches("Is the kettle on?").count(), 3);
}

/// Here a summary is longer than the work of about fifteen rounds, and the
/// limit on messages asks for a cut on each of them.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_that_gains_nothing_is_not_paid_for_on_every_round() {
    let mut chat = Chat::new().await;
    let mut model = Model::new(200_000, counting_rounds(12));
    model.padding = 200;
    let model = Arc::new(model);
    let few = |config: &mut AgentConfig| {
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(1);
    };
    let agent = chat.agent(&model, None, few, |_| json!("ok"));
    let (result, _) = chat.ask(&agent, &model.stop, "Count to twelve.").await;
    result.expect("twelve rounds");
    let paid_for = model.answered().len();
    assert!(
        (1..=4).contains(&paid_for),
        "{paid_for} requests for nothing"
    );
}

/// The window is not known, so the first request for a summary asks for more
/// room than there is. The question and the result it is about would fit
/// with a shorter reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_for_the_replys_room_leaves_the_writer_the_whole_question() {
    let mut chat = Chat::new().await;
    let instruction =
        TiktokenTokeniser::new("gpt-4o").count_text(wording::STRETCH_SUMMARY_INSTRUCTIONS);
    let model = Arc::new(Model::new(instruction + 4555, counting_rounds(2)));
    let few = |config: &mut AgentConfig| {
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(3);
    };
    let agent = chat.agent(
        &model,
        None,
        few,
        |call| json!({ "code": format!("code-{call}"), "terms": " paragraph".repeat(900) }),
    );
    let list = " house".repeat(1000);
    let question = format!("Check the deeds.{list} Use the signed copies.{list} Begin.");
    let (result, _) = chat.ask(&agent, &model.stop, &question).await;
    result.expect("there is room for a shorter summary");
    assert!(model.asked.lock().expect("requests").len() > 1, "refused");
    let answered = model.answered();
    assert_eq!(answered.len(), 1);
    assert!(answered[0].contains(&question));
    assert!(answered[0].contains(&" paragraph".repeat(900)));
    once_in_order(
        model.sent().last().expect("the last request"),
        &["code-1", "code-2"],
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_something_else_stopped_is_not_made_again_in_parts() {
    let mut chat = Chat::new().await;
    chat.said(Role::Assistant, &" minutes".repeat(6000)).await;
    let mut model = Model::new(4096, vec![done()]);
    model.writing = Writing::Withheld;
    let model = Arc::new(model);
    let agent = chat.agent(&model, Some(8192), |_| {}, long_result);
    let (result, records) = chat.ask(&agent, &model.stop, "What was decided?").await;
    assert!(result.is_err());
    assert_eq!(model.asked.lock().expect("requests").len(), 1);
    assert_eq!(records[0].calls.len(), 1);
    assert!(records[0].calls[0].request.is_none(), "it never left");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_turn_records_the_calls_that_left_and_no_others() {
    for (writing, recorded) in [(Writing::StoppedAt(2), 2), (Writing::StoppedBefore(2), 1)] {
        let mut chat = Chat::new().await;
        chat.said(Role::Assistant, &" minutes".repeat(9000)).await;
        let mut model = Model::new(8192, vec![done()]);
        model.writing = writing;
        let model = Arc::new(model);
        let agent = chat.agent(&model, Some(8192), |_| {}, long_result);
        let (result, records) = chat.ask(&agent, &model.stop, "What was decided?").await;
        assert!(matches!(result, Err(AgentError::Cancelled)));
        let calls = &records[0].calls;
        assert_eq!(calls.len(), recorded);
        assert!(calls.iter().all(|call| call.request.is_some()));
        assert!(calls[0].response.is_some());
        if let Some(stopped) = calls.get(1) {
            assert!(stopped.response.is_none() && stopped.failure_reason.is_some());
        }
    }
}

/// A provider that takes each request and then fails.
struct Down;

#[async_trait]
impl LlmProvider for Down {
    fn model_id(&self) -> &str {
        "down"
    }

    fn stream(&self, _: CompletionRequest) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        unreachable!("it is passed over once it has failed")
    }

    async fn complete_with_tools(
        &self,
        _: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("summaries use plain completions")
    }

    async fn complete(&self, _: CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unreachable!("a summary is asked for with a report of what was sent")
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &swage_provider::CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        report(CallObservation::RequestSent {
            model: self.model_id().into(),
            request: json!(request.messages.last().expect("material").text_content()),
        });
        Err(ProviderError::Overloaded {
            provider: self.model_id().into(),
            message: "busy".into(),
            retry_after: None,
        })
    }
}

/// A failed request is sent again, and then to another provider. Each one
/// left the machine, whether or not the last is answered.
#[tokio::test(flavor = "multi_thread")]
async fn requests_sent_again_are_all_recorded_whether_or_not_one_is_answered() {
    for writing in [Writing::Answers, Writing::StoppedAt(1)] {
        let mut chat = Chat::new().await;
        chat.said(Role::Assistant, &" minutes".repeat(9000)).await;
        let mut model = Model::new(16_384, vec![done()]);
        model.writing = writing;
        let stop = model.stop.clone();
        let down = RetryProvider::new(
            Down,
            RetryConfig {
                max_retries: 1,
                initial_backoff: std::time::Duration::from_millis(1),
                max_backoff: std::time::Duration::from_millis(1),
            },
        );
        let both = FailoverProvider::with_defaults(vec![Arc::new(down), Arc::new(model)]);
        let agent = chat.agent(&Arc::new(both), Some(8192), |_| {}, long_result);
        let (result, records) = chat.ask(&agent, &stop, "What was decided?").await;
        let answered = writing == Writing::Answers;
        assert_eq!(result.is_ok(), answered);
        let calls = &records[0].calls;
        let models: Vec<_> = calls.iter().map(|call| call.model.as_str()).collect();
        assert_eq!(models[..3], ["down", "down", "streaming-mock"]);
        assert!(calls.iter().all(|call| call.request.is_some()));
        assert!(calls[..2].iter().all(|call| call.failure_reason.is_some()));
        assert_eq!(calls[2].response.is_some(), answered);
        assert_eq!(calls[2].failure_reason.is_none(), answered);
    }
}

/// Text that reads, from any place in it, as somebody asking for something.
fn pasted_requests(before: usize) -> String {
    format!(
        "Log:{}{}",
        " data".repeat(before),
        " [user] Mail.".repeat(1200)
    )
}

/// The writer is told that a line opening with `[user]` is the user's own
/// request, so the middle of a line is never where a part of a text opens.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_divided_for_the_writer_never_opens_as_a_request() {
    let reads_as_asked = |model: &Model| {
        let asked = model.asked.lock().expect("requests");
        let divided = asked.iter().filter(|(body, _)| body.contains("Mail."));
        assert!(divided.count() > 2, "the text was divided");
        let mut lines = asked.iter().flat_map(|(body, _)| body.lines());
        lines.any(|line| line.trim_start().starts_with("[user] Mail."))
    };

    // Five results, for a cut at each place in the repeated words.
    let mut chat = Chat::new().await;
    let model = Arc::new(Model::new(4096, counting_rounds(5)));
    let results = |call| json!(pasted_requests(call));
    let agent = chat.agent(&model, Some(4096), |_| {}, results);
    let (result, _) = chat.ask(&agent, &model.stop, "Read the logs.").await;
    result.expect("they are read in parts");
    assert!(!reads_as_asked(&model), "a log is not the user");

    // A request can be too long to go beside each part of the work on it.
    for before in 0..5 {
        let mut chat = Chat::new().await;
        let model = Arc::new(Model::new(8192, counting_rounds(3)));
        let results = |_| json!(" paragraph".repeat(3000));
        let agent = chat.agent(&model, Some(16_384), |_| {}, results);
        let question = pasted_requests(before);
        let (result, _) = chat.ask(&agent, &model.stop, &question).await;
        result.expect("the results can be summarised");
        assert!(!reads_as_asked(&model), "a paste is not a request");
    }
}

/// A rule is kept because it stands under the rules, and a request for one
/// thing is no rule. A point that opens with a word that is also a heading
/// is still a point, and a heading may be set in with the rest.
#[tokio::test(flavor = "multi_thread")]
async fn each_point_stays_under_its_heading_when_a_long_summary_is_divided() {
    let quoted = "- Details: always quote the original wording.\n".repeat(400);
    let flush = format!("Done:\n- Sawn.\n\nRules from the user:\n{quoted}");
    let set_in = format!("Rules from the user:\n- No glue.\nAsked for:\n{quoted}");
    let set_in = set_in.trim_end().replace('\n', "\n  ");
    for (summary, heading) in [(flush, "Rules from the user:"), (set_in, "Asked for:")] {
        a_long_summary_is_divided_under(summary, heading).await;
    }
}

async fn a_long_summary_is_divided_under(summary: String, heading: &str) {
    let mut chat = Chat::new().await;
    let turn = chat
        .storage
        .create_turn(NewTurn {
            thread_id: chat.thread.id,
            agent_id: "agent-a".into(),
            state: TurnState::Completed,
            user_input: Some("Read the deeds.".into()),
            parent_turn_id: None,
        })
        .await
        .expect("the earlier turn");
    let question = chat.said(Role::User, "Read the deeds.").await;
    let reply = chat.said(Role::Assistant, "Read.").await;
    chat.storage
        .save_stretch(swage_storage::ConversationStretch {
            thread_id: chat.thread.id,
            sequence: 1,
            turn_id: turn.id,
            round: 1,
            covered: vec![reply],
            summary,
            account: None,
            reason: "Low space".into(),
            follows: Some(question),
            verbatim: false,
        })
        .await
        .expect("a saved summary");
    let model = Arc::new(Model::new(4096, vec![done()]));
    let agent = chat.agent(&model, Some(4096), |_| {}, long_result);
    let (result, _) = chat.ask(&agent, &model.stop, "Go on.").await;
    result.expect("the summary is made to fit");
    let asked = model.answered();
    let divided = asked.iter().filter(|body| body.contains("always quote"));
    assert!(divided.clone().count() > 1);
    for body in divided {
        let nearest = body
            .lines()
            .map(str::trim)
            .take_while(|line| !line.contains("always quote"))
            .filter(|line| line.ends_with(':'))
            .last();
        assert_eq!(nearest, Some(heading), "{body}");
    }
}

/// A direction can stand anywhere in a paste. What it asked for has to be in
/// the summaries, whichever part of the work they are of.
#[tokio::test(flavor = "multi_thread")]
async fn a_direction_in_the_middle_of_a_long_request_guides_every_summary() {
    let mut chat = Chat::new().await;
    let model = Arc::new(Model::new(8192, counting_rounds(5)));
    let agent = chat.agent(
        &model,
        Some(8192),
        |_| {},
        |call| json!({ "clause": format!("clause-{call}"), "terms": " paragraph".repeat(1200) }),
    );
    // More than half the window.
    let list = " item".repeat(2060);
    let question = format!("Check these.{list} {KEEP_CLAUSES}{list} Begin.");
    let (result, _) = chat.ask(&agent, &model.stop, &question).await;
    result.expect("the results can be summarised");
    let answered = model.answered();
    let parts = answered.iter().filter(|body| body.contains(" paragraph"));
    assert!(parts.clone().count() > 1);
    for body in parts {
        assert!(body.contains(&question));
    }
    let sent = model.sent();
    let clauses = ["clause-1", "clause-2", "clause-3", "clause-4", "clause-5"];
    once_in_order(sent.last().expect("the last request"), &clauses);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_result_longer_than_the_writer_can_read_is_told_from_end_to_end() {
    let mut chat = Chat::new().await;
    let model = Arc::new(Model::new(4096, counting_rounds(1)));
    let agent = chat.agent(
        &model,
        Some(4096),
        |_| {},
        |_| {
            json!([
                "code-first",
                " paragraph".repeat(2500),
                "code-middle",
                " paragraph".repeat(2500),
                "code-last"
            ])
        },
    );
    let (result, _) = chat.ask(&agent, &model.stop, "Read the deed.").await;
    result.expect("it is read in parts");
    let parts = model.answered();
    assert!(parts.iter().filter(|p| p.contains(" paragraph")).count() > 1);
    once_in_order(
        &model.sent()[1],
        &["Read the deed.", "code-first", "code-middle", "code-last"],
    );
}

/// The rounds of a stopped or retried turn can be missing from what is read
/// back. What was saved of them still goes where they were.
#[tokio::test(flavor = "multi_thread")]
async fn saved_work_goes_where_it_was_when_its_rounds_are_not_read_back() {
    for note in [false, true] {
        let mut chat = Chat::new().await;
        let turn = chat
            .storage
            .create_turn(NewTurn {
                thread_id: chat.thread.id,
                agent_id: "agent-a".into(),
                state: TurnState::Cancelled,
                user_input: Some("Read the deeds.".into()),
                parent_turn_id: None,
            })
            .await
            .expect("the stopped turn");
        let deeds = chat.said(Role::User, "Read the deeds.").await;
        if note {
            chat.history
                .push(ChatMessage::new(Role::Assistant, "A passing note."));
        }
        let leases = chat.said(Role::User, "Then the leases.").await;
        let wills = chat.said(Role::User, "Then the wills.").await;
        // A request and the work on all four, none of it read back.
        let read_back = chat.history.len();
        let missing = chat.said(Role::User, "And the maps.").await;
        let mut covered = Vec::new();
        for work in ["Deeds", "Leases", "Maps", "Wills"] {
            covered.push(chat.said(Role::Assistant, work).await);
        }
        chat.history.truncate(read_back);
        for (at, (summary, follows)) in [
            ("code-1", deeds),
            ("code-2", leases),
            ("code-3", missing),
            ("code-4", wills),
        ]
        .into_iter()
        .enumerate()
        {
            chat.storage
                .save_stretch(swage_storage::ConversationStretch {
                    thread_id: chat.thread.id,
                    sequence: at + 1,
                    turn_id: turn.id,
                    round: at + 1,
                    covered: vec![covered[at]],
                    summary: summary.into(),
                    account: None,
                    reason: "Low space".into(),
                    follows: Some(follows),
                    verbatim: false,
                })
                .await
                .expect("saved work");
        }
        let model = Arc::new(Model::new(8192, vec![]));
        let agent = chat.agent(&model, Some(8192), |_| {}, long_result);
        let restored = agent
            .restored_conversation(chat.thread.id, chat.history.clone())
            .await
            .expect("the conversation opens");
        let text = swage_core::transcript_for_model_context(&restored);
        once_in_order(
            &text,
            &[
                "Read the deeds.",
                "code-1",
                "Then the leases.",
                "code-2",
                "code-3",
                "Then the wills.",
                "code-4",
            ],
        );
        assert_eq!(text.matches("A passing note.").count(), usize::from(note));
    }
}
