use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::{Stream, StreamExt, stream};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use swage_agent::context::TurnExecutionContext;
use swage_agent::{AgentBuilder, AgentConfig, AgentError, AgentEvent, TurnRequest};
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, FinishReason, ProviderError,
    ProviderResponseWitness, Role, StreamChunk, TokenUsage, ToolCompletionRequest,
    ToolCompletionResponse, ToolError,
};
use swage_hook::{Hook, HookEvent, HookOutcome, HookRegistration, HookRegistry};
use swage_provider::LlmProvider;
use swage_safety::LeakDetector;
use swage_storage::sqlite::SqliteStorage;
use swage_storage::{
    MessageStore, NewSession, NewThread, NewTurn, Session, SessionStore, Thread, ThreadState,
    ThreadStore, ToolCallStore, Topic, TopicStore, TurnState, TurnStore,
};
use swage_tool::dispatch::ToolDispatcher;
use swage_tool::tool::Tool;

struct StreamingProvider {
    input_limit: Option<usize>,
    rounds: Mutex<Vec<Vec<StreamChunk>>>,
    calls: AtomicUsize,
    requests: Mutex<Vec<CompletionRequest>>,
}

impl StreamingProvider {
    fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            input_limit: None,
            rounds: Mutex::new(rounds.into_iter().rev().collect()),
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<CompletionRequest> {
        self.requests
            .lock()
            .expect("mock provider request lock should not be poisoned")
            .clone()
    }
}

struct CompactionStreamingProvider {
    writing_limits: Mutex<Vec<Option<u32>>>,
    stream_rounds: Mutex<Vec<Vec<StreamChunk>>>,
    last_stream_messages: Mutex<Vec<ChatMessage>>,
}

impl CompactionStreamingProvider {
    fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
        Self {
            writing_limits: Mutex::default(),
            stream_rounds: Mutex::new(rounds.into_iter().rev().collect()),
            last_stream_messages: Mutex::new(Vec::new()),
        }
    }

    fn last_stream_message_count(&self) -> usize {
        self.last_stream_messages
            .lock()
            .expect("mock provider message lock should not be poisoned")
            .len()
    }

    fn last_stream_messages(&self) -> Vec<ChatMessage> {
        self.last_stream_messages
            .lock()
            .expect("mock provider message lock should not be poisoned")
            .clone()
    }
}

#[async_trait]
impl LlmProvider for CompactionStreamingProvider {
    fn model_id(&self) -> &str {
        "compaction-streaming-mock"
    }

    fn output_limit(&self, model: &str) -> Option<u32> {
        (model == "adapter-limited").then_some(300)
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.writing_limits
            .lock()
            .expect("summary output limits")
            .push(request.max_tokens);
        Ok(CompletionResponse {
            content: "Done: summary from compacted history".to_string(),
            usage: Some(swage_core::TokenUsage::new(10, 5)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("streaming tests should not call complete_with_tools()")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        *self
            .last_stream_messages
            .lock()
            .expect("mock provider message lock should not be poisoned") = request.messages;
        let chunks = self
            .stream_rounds
            .lock()
            .expect("mock provider stream lock should not be poisoned")
            .pop()
            .expect("mock provider ran out of streaming rounds");
        Box::pin(stream::iter(chunks))
    }
}

struct NativeCountCompactionProvider {
    count_calls: AtomicUsize,
    count_requests: Mutex<Vec<CompletionRequest>>,
    stream_requests: Mutex<Vec<CompletionRequest>>,
}

impl NativeCountCompactionProvider {
    fn new() -> Self {
        Self {
            count_calls: AtomicUsize::new(0),
            count_requests: Mutex::new(Vec::new()),
            stream_requests: Mutex::new(Vec::new()),
        }
    }

    fn count_requests(&self) -> Vec<CompletionRequest> {
        self.count_requests
            .lock()
            .expect("count request lock should not be poisoned")
            .clone()
    }

    fn stream_requests(&self) -> Vec<CompletionRequest> {
        self.stream_requests
            .lock()
            .expect("stream request lock should not be poisoned")
            .clone()
    }
}

#[async_trait]
impl LlmProvider for NativeCountCompactionProvider {
    fn model_id(&self) -> &str {
        "native-count-mock"
    }

    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        self.count_requests
            .lock()
            .expect("count request lock should not be poisoned")
            .push(request.clone());
        if self.count_calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(Some(100_000))
        } else {
            Err(ProviderError::InvalidResponse(
                "transient native count failure".to_string(),
            ))
        }
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        Ok(CompletionResponse {
            content: "Done: brief".to_string(),
            usage: Some(swage_core::TokenUsage::new(1, 1)),
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
            upstream: None,
        })
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("compaction test should not call complete_with_tools")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        self.stream_requests
            .lock()
            .expect("stream request lock should not be poisoned")
            .push(request);
        Box::pin(stream::iter(vec![
            StreamChunk::Delta {
                content: "done".to_string(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ]))
    }
}

#[async_trait]
impl LlmProvider for StreamingProvider {
    fn model_id(&self) -> &str {
        "streaming-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("streaming tests should not call complete()")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("streaming tests should not call complete_with_tools()")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let too_long = self.input_limit.is_some_and(|limit| {
            use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
            let input = TiktokenTokeniser::new(self.model_id()).count_messages(&request.messages);
            input + request.max_tokens.unwrap_or_default() as usize > limit
        });
        self.requests
            .lock()
            .expect("mock provider request lock should not be poisoned")
            .push(request);
        if too_long {
            return Box::pin(stream::iter([StreamChunk::Error {
                message: "maximum context length exceeded".into(),
            }]));
        }
        let chunks = self
            .rounds
            .lock()
            .expect("mock provider stream lock should not be poisoned")
            .pop()
            .expect("mock provider ran out of streaming rounds");
        Box::pin(stream::iter(chunks))
    }
}

struct AppendAfterResponseHook {
    suffix: String,
}

struct TruncatedMetadataTool;

struct CountingTool {
    calls: AtomicUsize,
    result: fn(usize) -> serde_json::Value,
}

impl CountingTool {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
            result: |call| json!({ "call": call }),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        "counting"
    }

    fn description(&self) -> &str {
        "Counts each invocation."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        Ok((self.result)(call))
    }
}

#[async_trait]
impl Tool for TruncatedMetadataTool {
    fn name(&self) -> &str {
        "truncated_metadata"
    }

    fn description(&self) -> &str {
        "Returns a deliberately shortened result."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        Ok(json!({
            "output": "preview",
            "truncated": true,
            "total_bytes": 4096,
            "follow_up": {
                "tool": "truncated_metadata",
                "arguments": {
                    "path": "large.txt",
                    "offset_bytes": 128
                }
            }
        }))
    }
}

#[async_trait]
impl Hook for AppendAfterResponseHook {
    fn name(&self) -> &str {
        "append-after-response"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        match event {
            HookEvent::AfterResponse { content } => {
                HookOutcome::ContinueModified(Box::new(HookEvent::AfterResponse {
                    content: format!("{content}{}", self.suffix),
                }))
            }
            _ => HookOutcome::Continue,
        }
    }
}

async fn setup_conversation(agent_id: &str) -> (Arc<SqliteStorage>, Topic, Session, Thread) {
    let storage = Arc::new(SqliteStorage::in_memory().expect("in-memory sqlite"));
    let topic = TopicStore::general_scope(storage.as_ref())
        .await
        .expect("default topic");
    let session = storage
        .create_session(NewSession {
            agent_id: agent_id.to_string(),
            ..swage_storage::fixtures::new_session(topic.id)
        })
        .await
        .expect("session");
    let thread = ThreadStore::create(
        storage.as_ref(),
        NewThread {
            session_id: session.id,
            agent_id: agent_id.to_string(),
        },
    )
    .await
    .expect("thread");
    (storage, topic, session, thread)
}

fn resolved_config(agent_id: &str) -> AgentConfig {
    AgentConfig::new(agent_id).with_workspace("/tmp/swage-agent-test", vec![])
}

fn test_request(
    topic_id: Uuid,
    session_id: Uuid,
    thread_id: Uuid,
    user_message: &str,
    existing_turn_id: Option<Uuid>,
) -> TurnRequest {
    TurnRequest {
        effort: None,
        execution: TurnExecutionContext {
            session_id,
            thread_id,
            turn_id: Uuid::new_v4(),
            topic_id: Some(topic_id),
        },
        user_message: user_message.to_string(),
        assembled_context: vec![ChatMessage::new(Role::User, user_message)],
        compaction_focus: None,
        parent_turn_id: None,
        existing_turn_id,
        cancellation_token: CancellationToken::new(),
        provider_withdrawal: None,
    }
}

fn drain_events(mut rx: mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_turn_continues_past_ten_tool_rounds() {
    const TOOL_ROUNDS: usize = 25;

    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let mut rounds = (1..=TOOL_ROUNDS)
        .map(|round| {
            vec![
                StreamChunk::ToolUse {
                    call_id: format!("call-{round}"),
                    name: "counting".into(),
                    arguments: json!({}),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ]
        })
        .collect::<Vec<_>>();
    rounds.push(vec![
        StreamChunk::Delta {
            content: "All twenty-five tool calls completed successfully.".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]);
    let provider = Arc::new(StreamingProvider::new(rounds));
    let counting_tool = Arc::new(CountingTool::new());
    let dispatcher = ToolDispatcher::allow_all([counting_tool.clone() as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Keep counting", None),
            event_tx,
        )
        .await
        .expect("streaming turn should continue until the provider stops calling tools");

    assert_eq!(provider.call_count(), TOOL_ROUNDS + 1);
    assert_eq!(counting_tool.call_count(), TOOL_ROUNDS);
    assert_eq!(
        outbound.response,
        "All twenty-five tool calls completed successfully."
    );

    let tool_calls = storage
        .list_tool_calls_by_turn(outbound.turn_id)
        .await
        .expect("tool calls");
    assert_eq!(tool_calls.len(), TOOL_ROUNDS);
    let turns = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turn list");
    assert_eq!(turns[0].state, TurnState::Completed);
}

/// A final round that returns no text after tool rounds is answered with the
/// closing-account request, once, with the tools still offered: the reply is
/// the account that round gives, never the interim narration alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_empty_final_round_after_tools_is_asked_for_a_closing_account() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "Next I'll update the queue risks. ".into(),
            },
            StreamChunk::ToolUse {
                call_id: "call-1".into(),
                name: "counting".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        }],
        vec![
            StreamChunk::Delta {
                content: "Done: the queue risks are updated; the budget module is unchanged."
                    .into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]));
    let counting_tool = Arc::new(CountingTool::new());
    let dispatcher = ToolDispatcher::allow_all([counting_tool.clone() as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(
                topic.id,
                session.id,
                thread.id,
                "Update the queue risks",
                None,
            ),
            event_tx,
        )
        .await
        .expect("the turn settles on the closing round");

    assert_eq!(
        provider.call_count(),
        3,
        "one closing round after the empty one"
    );
    let requests = provider.requests();
    let closing = requests[2]
        .messages
        .last()
        .expect("the closing request is the last message");
    assert_eq!(closing.role(), Role::User);
    assert_eq!(
        closing.text_content(),
        swage_agent::closing_account::CLOSING_ACCOUNT_REQUEST
    );
    assert!(
        !requests[2].tool_definitions.is_empty(),
        "the tools stay offered on the closing round"
    );
    assert_eq!(
        outbound.response,
        "Next I'll update the queue risks. Done: the queue risks are updated; the budget module is unchanged."
    );
    let turns = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turn list");
    assert_eq!(turns[0].state, TurnState::Completed);
}

/// The closing request is made once: a second empty round settles the turn,
/// its reply stating that no account was given rather than ending on the
/// narration.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_empty_round_settles_with_the_statement_that_no_account_was_given() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "Next I'll update the queue risks. ".into(),
            },
            StreamChunk::ToolUse {
                call_id: "call-1".into(),
                name: "counting".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        }],
        vec![StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        }],
    ]));
    let counting_tool = Arc::new(CountingTool::new());
    let dispatcher = ToolDispatcher::allow_all([counting_tool.clone() as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(
                topic.id,
                session.id,
                thread.id,
                "Update the queue risks",
                None,
            ),
            event_tx,
        )
        .await
        .expect("the turn settles after the second empty round");

    assert_eq!(
        provider.call_count(),
        3,
        "the request is made once per turn"
    );
    assert_eq!(
        outbound.response,
        format!(
            "Next I'll update the queue risks. \n\n{}",
            swage_agent::closing_account::ENDED_WITHOUT_ACCOUNT
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_turn_persists_completed_response_and_raw_input() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "hello ".into(),
        },
        StreamChunk::Delta {
            content: "world".into(),
        },
        StreamChunk::Usage(TokenUsage::new(11, 7)),
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .build()
        .expect("agent");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Hello agent", None),
            event_tx,
        )
        .await
        .expect("streaming turn should succeed");

    assert_eq!(outbound.response, "hello world");
    assert_eq!(outbound.input_tokens, 11);
    assert_eq!(outbound.output_tokens, 7);

    let turn = storage
        .get_turn(outbound.turn_id)
        .await
        .expect("turn lookup")
        .expect("turn exists");
    assert_eq!(turn.state, TurnState::Completed);
    assert_eq!(turn.user_input.as_deref(), Some("Hello agent"));
    assert_eq!(turn.assistant_response.as_deref(), Some("hello world"));

    let thread = ThreadStore::get(storage.as_ref(), thread.id)
        .await
        .expect("thread lookup")
        .expect("thread exists");
    assert_eq!(thread.state, ThreadState::Idle);

    let messages = storage
        .list_messages_by_thread(thread.id)
        .await
        .expect("thread messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].role, swage_core::Role::Assistant);
    assert_eq!(messages[0].content, "hello world");

    let events = drain_events(event_rx);
    assert!(events.iter().any(
        |event| matches!(event, AgentEvent::TurnStarted { turn_id } if *turn_id == outbound.turn_id)
    ));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::Token { content } if content == "hello "))
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TurnCompleted {
            turn_id,
            input_tokens,
            output_tokens,
            ..
        } if *turn_id == outbound.turn_id && *input_tokens == Some(11) && *output_tokens == Some(7)
    )));
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_turn_ignores_reasoning_chunks_in_visible_response() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Reasoning {
            content: "private thought".into(),
            details: Some(json!({"kind": "summary"})),
        },
        StreamChunk::Delta {
            content: "visible".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .build()
        .expect("agent");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Hello agent", None),
            event_tx,
        )
        .await
        .expect("streaming turn should succeed");

    assert_eq!(outbound.response, "visible");
    let messages = storage
        .list_messages_by_thread(thread.id)
        .await
        .expect("thread messages");
    assert_eq!(messages[0].content, "visible");

    let events = drain_events(event_rx);
    let tokens = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Token { content } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(tokens, ["visible"]);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ProviderReasoningCaptured {
            content,
            details: Some(details),
            ..
        } if content == "private thought" && details["kind"] == "summary"
    )));
}

#[tokio::test(flavor = "multi_thread")]
async fn partial_usage_stays_partial_in_the_turn_and_its_completion_event() {
    for usage in [
        TokenUsage::reported(None, Some(0)),
        TokenUsage::reported(Some(7), None),
    ] {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(vec![vec![
            StreamChunk::Usage(usage.clone()),
            StreamChunk::Delta {
                content: "answer".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ]]));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider)
            .storage(storage.clone())
            .build()
            .unwrap();
        let (tx, rx) = mpsc::unbounded_channel();
        let reply = agent
            .process_turn_streaming(
                test_request(topic.id, session.id, thread.id, "Hello", None),
                tx,
            )
            .await
            .unwrap();
        let turn = storage.get_turn(reply.turn_id).await.unwrap().unwrap();
        assert_eq!(turn.input_tokens, usage.input_tokens.map(i64::from));
        assert_eq!(turn.output_tokens, usage.output_tokens.map(i64::from));
        assert!(drain_events(rx).iter().any(|event| matches!(event,AgentEvent::TurnCompleted {input_tokens,output_tokens,..} if *input_tokens == usage.input_tokens && *output_tokens == usage.output_tokens)));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_turn_coalesces_plain_reasoning_deltas_and_batches_usage_per_round() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Reasoning {
            content: "Step ".into(),
            details: None,
        },
        StreamChunk::Reasoning {
            content: "one, ".into(),
            details: None,
        },
        StreamChunk::Reasoning {
            content: "step two.".into(),
            details: None,
        },
        StreamChunk::Usage(swage_core::TokenUsage::new(10, 3)),
        StreamChunk::Delta {
            content: "answer".into(),
        },
        StreamChunk::Usage(swage_core::TokenUsage::new(0, 5)),
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .build()
        .expect("agent");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Think", None),
            event_tx,
        )
        .await
        .expect("streaming turn should succeed");

    let events = drain_events(event_rx);
    let reasoning: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ProviderReasoningCaptured {
                content,
                details: None,
                ..
            } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        reasoning,
        vec!["Step one, step two."],
        "plain reasoning deltas should coalesce into one event per round"
    );

    let turn = storage
        .get_turn(outbound.turn_id)
        .await
        .expect("load turn")
        .expect("turn exists");
    assert_eq!(turn.input_tokens, Some(10));
    assert_eq!(turn.output_tokens, Some(8));
}

struct RecordPostToolUse {
    result: Mutex<Option<serde_json::Value>>,
}

#[async_trait]
impl Hook for RecordPostToolUse {
    fn name(&self) -> &str {
        "record-tool-result"
    }

    async fn execute(&self, event: &HookEvent) -> HookOutcome {
        if let HookEvent::PostToolUse { result, .. } = event {
            *self.result.lock().expect("hook result") = Some(result.clone());
        }
        HookOutcome::Continue
    }
}

async fn approved_metadata_result() -> (swage_storage::model::ToolCallRecord, serde_json::Value) {
    use swage_agent::approval::{AnswerScope, ApprovalDecision, ApprovalDecisionValue};
    use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};

    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(CompactionStreamingProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "call-approved".into(),
                name: "truncated_metadata".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]));
    let mut tools = swage_tool::registry::ToolRegistry::new();
    tools
        .register(Arc::new(TruncatedMetadataTool))
        .expect("tool");
    let dispatcher = ToolDispatcher::new(
        Arc::new(tools),
        PermissionConfig {
            allow: vec!["*".into()],
            require_approval: vec![RequireApprovalEntry {
                tool_name: "truncated_metadata".into(),
                timeout_secs: Some(5),
                timeout_policy: None,
            }],
            ..PermissionConfig::default()
        },
        Arc::new(swage_tool::rate_limit::RateLimiter::new()),
        swage_tool::rate_limit::RateLimitConfig::default(),
        Arc::new(LeakDetector::default()),
        false,
    );
    let hook = Arc::new(RecordPostToolUse {
        result: Mutex::new(None),
    });
    let mut hooks = HookRegistry::new();
    hooks.register(HookRegistration::new(hook.clone()));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .hook_registry(Arc::new(hooks))
        .approval_registrar(Arc::new(|_, sender| {
            sender
                .send(ApprovalDecision {
                    alternative: None,
                    decision: ApprovalDecisionValue::Approved,
                    scope: AnswerScope::Once,
                    reason: None,
                })
                .expect("approval receiver");
            swage_agent::approval::ApprovalChannelRegistration::default()
        }))
        .build()
        .expect("agent");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Use the tool", None),
            event_tx,
        )
        .await
        .expect("approved turn");
    let call = storage
        .list_tool_calls_by_turn(outbound.turn_id)
        .await
        .expect("tool calls")
        .remove(0);
    let messages = provider.last_stream_messages();
    let replay = messages
        .iter()
        .find_map(|message| {
            message.tool_replay()?.iter().find_map(|part| match part {
                swage_core::ToolReplayPart::ToolResult { content, .. } => Some(content),
                _ => None,
            })
        })
        .expect("provider tool result");
    assert!(replay.contains("The user approved this tool call once; it ran after approval."));
    assert!(
        call.model_result
            .as_deref()
            .expect("stored model result")
            .contains("The user approved this tool call once; it ran after approval.")
    );
    let hook_result = hook
        .result
        .lock()
        .expect("hook result")
        .clone()
        .expect("hook fired");
    (call, hook_result)
}

fn expected_metadata_result() -> serde_json::Value {
    json!({
        "output": "preview", "truncated": true, "total_bytes": 4096,
        "follow_up": { "tool": "truncated_metadata", "arguments": { "path": "large.txt", "offset_bytes": 128 } }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_keeps_the_stored_object_result() {
    let (call, _) = approved_metadata_result().await;
    let raw = call.result.expect("stored result");
    let value =
        serde_json::from_str::<serde_json::Value>(&raw).unwrap_or(serde_json::Value::String(raw));
    assert_eq!(value, expected_metadata_result());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_keeps_extract_tool_result_metadata_truncated() {
    let (call, _) = approved_metadata_result().await;
    assert!(
        call.truncated,
        "approved object result must retain truncation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_keeps_extract_tool_result_metadata_total_bytes() {
    let (call, _) = approved_metadata_result().await;
    assert_eq!(call.total_bytes, Some(4096));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_keeps_the_post_tool_use_hook_object() {
    let (_, result) = approved_metadata_result().await;
    assert_eq!(result, expected_metadata_result());
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_turn_persists_tool_result_truncation_metadata() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(CompactionStreamingProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "call-truncated".into(),
                name: "truncated_metadata".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]));
    let dispatcher = ToolDispatcher::allow_all([Arc::new(TruncatedMetadataTool) as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Use the tool", None),
            event_tx,
        )
        .await
        .expect("streaming turn should succeed");

    let tool_calls = storage
        .list_tool_calls_by_turn(outbound.turn_id)
        .await
        .expect("tool calls");
    assert_eq!(tool_calls.len(), 1);
    assert!(tool_calls[0].truncated);
    assert_eq!(tool_calls[0].total_bytes, Some(4096));

    let second_request_messages = provider.last_stream_messages();
    let tool_result_content = second_request_messages
        .iter()
        .find_map(|message| {
            message.tool_replay()?.iter().find_map(|part| match part {
                swage_core::ToolReplayPart::ToolResult { content, .. } => Some(content),
                _ => None,
            })
        })
        .expect("second provider request should include tool-result replay");
    let tool_result: serde_json::Value =
        serde_json::from_str(tool_result_content).expect("tool result should be JSON");
    assert_eq!(
        tool_result["follow_up"]["tool"],
        json!("truncated_metadata")
    );
    assert_eq!(
        tool_result["follow_up"]["arguments"]["offset_bytes"],
        json!(128)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_turn_compacts_context_before_provider_stream() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(CompactionStreamingProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "done".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]));
    let mut config = resolved_config("agent-a");
    config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(3);
    let agent = AgentBuilder::new()
        .config(config)
        .provider(provider.clone())
        .storage(storage.clone())
        .build()
        .expect("agent");

    let mut request = test_request(topic.id, session.id, thread.id, "latest request", None);
    request.assembled_context = vec![
        ChatMessage::new(Role::System, "system"),
        ChatMessage::new(Role::User, "old user"),
        ChatMessage::new(Role::Assistant, "old assistant"),
        ChatMessage::new(Role::User, "new user"),
        ChatMessage::new(Role::Assistant, "new assistant"),
    ];

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    agent
        .process_turn_streaming(request, event_tx)
        .await
        .expect("streaming turn should succeed");

    assert!(
        provider.last_stream_message_count() <= 3,
        "provider should receive compacted context"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn native_count_breach_keeps_its_model_and_survives_a_failed_recount() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(NativeCountCompactionProvider::new());
    let mut config = resolved_config("agent-a");
    config.context_window = Some(4096);
    config.compaction_threshold = swage_agent::CompactionThreshold::TokenCount(20);
    config.model_id = Some("selected-model".to_string());
    let agent = AgentBuilder::new()
        .config(config)
        .provider(provider.clone())
        .storage(storage)
        .tool_dispatcher(ToolDispatcher::allow_all([
            Arc::new(CountingTool::new()) as Arc<dyn Tool>
        ]))
        .build()
        .expect("agent");

    let mut request = test_request(topic.id, session.id, thread.id, "latest", None);
    request.assembled_context = vec![
        ChatMessage::new(Role::User, "first history message"),
        ChatMessage::new(Role::Assistant, "second history message"),
        ChatMessage::new(Role::User, "third history message"),
        ChatMessage::new(Role::Assistant, "fourth history message"),
    ];

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    // The provider counted the whole request and not the summarised one.
    // Held against that count, the shorter one is still past the window.
    let error = agent
        .process_turn_streaming(request, event_tx)
        .await
        .expect_err("the shortened prompt is still past the window");
    assert!(matches!(error, AgentError::ContextTooLong));

    let count_requests = provider.count_requests();
    assert_eq!(count_requests[0].model.as_deref(), Some("selected-model"));
    assert_eq!(count_requests[1].model.as_deref(), Some("selected-model"));
    assert_eq!(count_requests[0].messages.len(), 4);
    for counted in &count_requests {
        assert!(
            counted
                .tool_definitions
                .iter()
                .any(|tool| tool["name"] == "counting")
        );
    }
    let shortened = swage_core::transcript_for_model_context(&count_requests[1].messages);
    assert!(shortened.contains("brief") && shortened.contains("third history message"));
    assert!(!shortened.contains("first history message"));

    assert!(
        provider.stream_requests().is_empty(),
        "a prompt over capacity is never sent to the provider"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_turn_compaction_failure_marks_turn_failed_and_thread_idle() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(CompactionStreamingProvider::new(vec![]));
    let mut config = resolved_config("agent-a");
    config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(0);
    let agent = AgentBuilder::new()
        .config(config)
        .provider(provider)
        .storage(storage.clone())
        .build()
        .expect("agent");

    let mut request = test_request(topic.id, session.id, thread.id, "latest request", None);
    request.assembled_context = vec![ChatMessage::new(Role::System, "preserved system prompt")];

    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let error = agent
        .process_turn_streaming(request, event_tx)
        .await
        .expect_err("uncompactable context should fail the turn");

    assert!(
        matches!(error, swage_agent::AgentError::CompactionFailed(_)),
        "expected compaction failure, got {error:?}"
    );

    let turns = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turn list");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].state, TurnState::Failed);
    assert_eq!(turns[0].assistant_response, None);
    let messages = storage.list_messages_by_thread(thread.id).await.unwrap();
    assert!(
        messages
            .iter()
            .all(|message| message.role != Role::Assistant)
    );
    while let Ok(event) = event_rx.try_recv() {
        assert!(!matches!(event, AgentEvent::Token { .. }));
    }

    let thread = ThreadStore::get(storage.as_ref(), thread.id)
        .await
        .expect("thread lookup")
        .expect("thread exists");
    assert_eq!(thread.state, ThreadState::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn streaming_turn_reuses_existing_pending_turn() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let pending_turn = storage
        .create_turn(NewTurn {
            thread_id: thread.id,
            agent_id: "agent-a".into(),
            state: TurnState::Pending,
            user_input: Some("Queued input".into()),
            parent_turn_id: None,
        })
        .await
        .expect("pending turn");
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "reused turn".into(),
        },
        StreamChunk::Usage(TokenUsage::new(3, 2)),
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .build()
        .expect("agent");

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(
                topic.id,
                session.id,
                thread.id,
                "Queued input",
                Some(pending_turn.id),
            ),
            event_tx,
        )
        .await
        .expect("streaming turn should reuse pending turn");

    assert_eq!(outbound.turn_id, pending_turn.id);
    let turns = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turn list");
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].id, pending_turn.id);
    assert_eq!(turns[0].state, TurnState::Completed);
    assert_eq!(turns[0].assistant_response.as_deref(), Some("reused turn"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_is_shown_as_written_and_recorded_hooked_and_scanned() {
    let raw_secret = "sk-proj-abc123def456ghi789jklmnopqrstuvwxyz1234567890ABCDEFGHIJ";
    let (first, second) = raw_secret.split_at(20);

    for suffix in [None, Some(" [approved]")] {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(vec![vec![
            StreamChunk::Delta {
                content: format!("secret: {first}"),
            },
            StreamChunk::Delta {
                content: second.into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ]]));
        let mut builder = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider)
            .storage(storage.clone())
            .leak_detector(Arc::new(
                LeakDetector::new(vec![]).expect("default leak patterns"),
            ));
        if let Some(suffix) = suffix {
            let mut hooks = HookRegistry::new();
            hooks.register(HookRegistration::new(Arc::new(AppendAfterResponseHook {
                suffix: suffix.into(),
            })));
            builder = builder.hook_registry(Arc::new(hooks));
        }
        let agent = builder.build().expect("agent");

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let outbound = agent
            .process_turn_streaming(
                test_request(topic.id, session.id, thread.id, "Check output", None),
                event_tx,
            )
            .await
            .expect("streaming turn should succeed");

        let expected = format!("secret: [REDACTED:api_key]{}", suffix.unwrap_or_default());
        let shown: String = drain_events(event_rx)
            .into_iter()
            .filter_map(|event| match event {
                AgentEvent::Token { content } => Some(content),
                _ => None,
            })
            .collect();
        let turn = storage.get_turn(outbound.turn_id).await.unwrap().unwrap();
        assert_eq!(outbound.response, expected);
        assert_eq!(turn.assistant_response.as_deref(), Some(expected.as_str()));
        assert_eq!(shown, format!("secret: {raw_secret}"));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn output_schema_retry_reuses_streaming_runtime() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "not json".into(),
            },
            StreamChunk::Usage(TokenUsage::new(2, 1)),
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "{\"answer\":\"ok\"}".into(),
            },
            StreamChunk::Usage(TokenUsage::new(3, 4)),
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]));
    let schema = json!({
        "type": "object",
        "properties": {
            "answer": { "type": "string" }
        },
        "required": ["answer"],
        "additionalProperties": false
    });
    let config = resolved_config("agent-a").with_output_schema(schema.clone(), 1);
    let agent = AgentBuilder::new()
        .config(config)
        .provider(provider.clone())
        .storage(storage)
        .build()
        .expect("agent");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Return JSON", None),
            event_tx,
        )
        .await
        .expect("retry path should recover with valid JSON");

    assert_eq!(provider.call_count(), 2);
    assert_eq!(outbound.structured_output, Some(json!({ "answer": "ok" })));
    assert_eq!(outbound.input_tokens, 5);
    assert_eq!(outbound.output_tokens, 5);

    let requests = provider.requests();
    let first_declaration = requests[0]
        .messages
        .last()
        .expect("first request should declare its output requirements");
    let first_declaration_text = first_declaration.text_content();
    assert_eq!(first_declaration.role(), Role::System);
    assert!(first_declaration_text.contains("## Output Requirements"));
    assert!(
        first_declaration_text.contains(
            &serde_json::to_string_pretty(&schema).expect("test schema should serialise")
        )
    );
    assert!(first_declaration_text.contains("\"additionalProperties\": false"));

    let retry_feedback = requests[1]
        .messages
        .last()
        .expect("retry request should contain validation feedback");
    let retry_feedback_text = retry_feedback.text_content();
    assert!(retry_feedback_text.contains("Validation errors:"));
    assert!(retry_feedback_text.contains("no JSON found in response"));
    assert!(retry_feedback_text.contains(&first_declaration_text));

    let events = drain_events(event_rx);
    // Each attempt is shown as it is written, with the retry between them.
    let shown: Vec<&str> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::Token { content } => Some(content.as_str()),
            AgentEvent::OutputSchemaRetry { .. } => Some("retry"),
            _ => None,
        })
        .collect();
    assert_eq!(shown, ["not json", "retry", r#"{"answer":"ok"}"#]);
    assert_eq!(outbound.response, r#"{"answer":"ok"}"#);
    let prepared_requests: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ProviderRequestPrepared { request, .. } => Some(request),
            _ => None,
        })
        .collect();
    assert_eq!(prepared_requests.len(), 2);
    assert!(
        prepared_requests
            .iter()
            .all(|request| request.to_string().contains("Output Requirements"))
    );

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::OutputSchemaRetry {
            attempt,
            max_retries,
            ..
        } if *attempt == 1 && *max_retries == 1
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TurnCompleted {
            structured_output: Some(value),
            ..
        } if *value == json!({ "answer": "ok" })
    )));
}

#[tokio::test(flavor = "multi_thread")]
async fn output_schema_accepts_json_after_prose_without_retrying() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "I checked the request. Final answer: {\"answer\":\"ok\"}".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a").with_output_schema(
            json!({
                "type": "object",
                "properties": { "answer": { "type": "string" } },
                "required": ["answer"],
                "additionalProperties": false,
            }),
            1,
        ))
        .provider(provider.clone())
        .storage(storage)
        .build()
        .expect("agent");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Return JSON", None),
            event_tx,
        )
        .await
        .expect("JSON after prose should satisfy the output contract");

    assert_eq!(outbound.structured_output, Some(json!({"answer": "ok"})));
    assert_eq!(provider.call_count(), 1, "valid JSON must avoid a retry");
    assert!(
        !drain_events(event_rx)
            .iter()
            .any(|event| matches!(event, AgentEvent::OutputSchemaRetry { .. })),
        "the first response was already schema-valid"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn output_schema_uses_the_last_valid_json_value() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Delta {
            content: concat!(
                "```json\n{\"answer\":\"draft\"}\n```\n",
                "Final: {\"answer\":\"ok\"}\n",
                "Extra: {\"answer\":42}",
            )
            .into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a").with_output_schema(
            json!({
                "type": "object",
                "properties": { "answer": { "type": "string" } },
                "required": ["answer"],
                "additionalProperties": false,
            }),
            1,
        ))
        .provider(provider.clone())
        .storage(storage)
        .build()
        .expect("agent");

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Return JSON", None),
            event_tx,
        )
        .await
        .expect("the final valid value should satisfy the output contract");

    assert_eq!(outbound.structured_output, Some(json!({"answer": "ok"})));
    assert_eq!(
        provider.call_count(),
        1,
        "the later schema-invalid value does not cause a retry"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn output_schema_accepts_a_scalar_json_value() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "Final result:\n```json\n\"done\"\n```".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a").with_output_schema(json!({"type": "string"}), 1))
        .provider(provider.clone())
        .storage(storage)
        .build()
        .expect("agent");

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Return a string", None),
            event_tx,
        )
        .await
        .expect("a schema-valid scalar should satisfy the output contract");

    assert_eq!(outbound.structured_output, Some(json!("done")));
    assert_eq!(provider.call_count(), 1, "valid scalar JSON avoids a retry");
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_anomaly_fails_before_output_schema_retry() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::ProviderResponseWitness(ProviderResponseWitness {
            http_status: 200,
            request_id: Some("req-empty".into()),
            model: None,
            terminal_event: Some("message_stop".into()),
            stop_reason: Some("end_turn".into()),
            usage: Some(TokenUsage::new(11, 0)),
            content_blocks: vec![],
        }),
        StreamChunk::ProviderAnomaly {
            message: "Anthropic stream completed without visible text or tool output".into(),
        },
    ]]));
    let config = resolved_config("agent-a")
        .with_output_schema(json!({"type": "object", "required": ["answer"]}), 2);
    let agent = AgentBuilder::new()
        .config(config)
        .provider(provider.clone())
        .storage(storage)
        .build()
        .expect("agent");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let error = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Return JSON", None),
            event_tx,
        )
        .await
        .expect_err("provider anomaly should fail the provider round");

    assert!(matches!(
        error,
        swage_agent::AgentError::ProviderFailed(ProviderError::ProviderAnomaly(_))
    ));
    assert_eq!(provider.call_count(), 1, "schema retries must not run");
    let events = drain_events(event_rx);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ProviderResponseCaptured { witness, .. }
            if witness.request_id.as_deref() == Some("req-empty")
    )));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::OutputSchemaRetry { .. }))
    );
}

/// Streams its chunks, then holds the reply open as one still being written.
struct HeldOpenProvider {
    chunks: Vec<StreamChunk>,
}

#[async_trait]
impl LlmProvider for HeldOpenProvider {
    fn model_id(&self) -> &str {
        "held-open-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("streaming tests should not call complete()")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("streaming tests should not call complete_with_tools()")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        Box::pin(stream::iter(self.chunks.clone()).chain(stream::pending()))
    }
}

/// Streams one delta, then, once released, a failure, and stays open.
struct ReleasedFailureProvider {
    release: Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}

#[async_trait]
impl LlmProvider for ReleasedFailureProvider {
    fn model_id(&self) -> &str {
        "released-failure-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("streaming tests should not call complete()")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("streaming tests should not call complete_with_tools()")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let release = self
            .release
            .lock()
            .expect("release lock should not be poisoned")
            .take()
            .expect("one round");
        Box::pin(
            stream::iter([StreamChunk::Delta {
                content: "Partial".into(),
            }])
            .chain(stream::once(async move {
                let _ = release.await;
                StreamChunk::Error {
                    message: "whoever asked for the call stopped it before it was sent".into(),
                }
            }))
            .chain(stream::pending()),
        )
    }
}

/// A round whose provider calls a Stop withdrew reads nothing more from
/// them: what the withdrawn stream says after it does not end the turn,
/// which waits for the turn's own cancellation and ends as stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_withdrawn_round_waits_for_the_turns_cancellation() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let (release, released) = tokio::sync::oneshot::channel();
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(Arc::new(ReleasedFailureProvider {
            release: Mutex::new(Some(released)),
        }))
        .storage(storage.clone())
        .build()
        .expect("agent");
    let mut request = test_request(topic.id, session.id, thread.id, "Hello", None);
    let cancel = request.cancellation_token.clone();
    let withdrawal = cancel.child_token();
    request.provider_withdrawal = Some(withdrawal.clone());
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut running =
        tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        while !matches!(
            event_rx.recv().await.expect("the provider streams a reply"),
            AgentEvent::Token { .. }
        ) {}
    })
    .await
    .expect("the reply begins");

    withdrawal.cancel();
    release.send(()).unwrap();
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(300), &mut running)
            .await
            .is_err(),
        "the withdrawn round waits for the turn's cancellation"
    );
    cancel.cancel();
    let error = tokio::time::timeout(std::time::Duration::from_secs(30), running)
        .await
        .expect("the stopped turn settles")
        .unwrap()
        .expect_err("Stop ends the turn");
    assert!(matches!(error, AgentError::Cancelled), "{error:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_turn_keeps_the_usage_already_reported() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(Arc::new(HeldOpenProvider {
            chunks: vec![
                StreamChunk::Delta {
                    content: "Partial".into(),
                },
                StreamChunk::Usage(TokenUsage::new(200, 20)),
            ],
        }))
        .storage(storage.clone())
        .build()
        .expect("agent");
    let request = test_request(topic.id, session.id, thread.id, "Hello", None);
    let cancel = request.cancellation_token.clone();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let running =
        tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });
    let turn_id = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let turn_id = loop {
            if let AgentEvent::TurnStarted { turn_id } =
                event_rx.recv().await.expect("the turn reports progress")
            {
                break turn_id;
            }
        };
        while !matches!(
            event_rx.recv().await.expect("the provider streams a reply"),
            AgentEvent::Token { .. }
        ) {}

        // The token precedes the usage chunk. Wait for the turn to save it
        // while the provider is still streaming.
        loop {
            let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
            if (turn.input_tokens, turn.output_tokens) == (Some(200), Some(20)) {
                break turn_id;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the running turn saves the provider's usage");
    cancel.cancel();

    let error = tokio::time::timeout(std::time::Duration::from_secs(30), running)
        .await
        .expect("the stopped turn settles")
        .unwrap()
        .expect_err("Stop ends the turn");
    assert!(matches!(error, AgentError::Cancelled), "{error:?}");
    let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
    assert_eq!(turn.state, TurnState::Cancelled);
    assert_eq!(
        (turn.input_tokens, turn.output_tokens),
        (Some(200), Some(20))
    );
}

/// A turn stopped while its attempt's request is still held — a wrapper
/// deciding on it — records the attempt as not sent; one stopped once the
/// transport has been handed the request records it as interrupted, though
/// no chunk after the hand-off has reached the turn.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_stopped_before_its_request_leaves_records_it_not_sent() {
    use swage_core::{ProviderAttemptOutcome, ProviderAttemptRecord};
    for (left, expected) in [
        (false, ProviderAttemptOutcome::NotSent),
        (true, ProviderAttemptOutcome::Interrupted),
    ] {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let mut chunks = vec![StreamChunk::ProviderAttempt(ProviderAttemptRecord {
            id: "attempt-1".into(),
            round: 0,
            attempt: 1,
            provider: "openai".into(),
            provider_id: None,
            model_id: "model".into(),
            contributed_output: false,
            route_id: "direct".into(),
            destination: None,
            request: Some(json!({"body": {"model": "model"}})),
            started_at_ms: 1,
            ended_at_ms: None,
            outcome: ProviderAttemptOutcome::Outstanding,
            usage: None,
            error: None,
        })];
        let departure = swage_core::RequestDeparture::default();
        chunks.push(StreamChunk::ProviderRequestHeld(departure.clone()));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(Arc::new(HeldOpenProvider { chunks }))
            .storage(storage.clone())
            .build()
            .expect("agent");
        let request = test_request(topic.id, session.id, thread.id, "Hello", None);
        let cancel = request.cancellation_token.clone();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let running =
            tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while !matches!(
                event_rx.recv().await.expect("the turn reports progress"),
                AgentEvent::ProviderAttempt { .. }
            ) {}
        })
        .await
        .expect("the attempt opens");
        // The held chunk follows the attempt's record on the stream; the
        // transport is handed the request only after the turn has read it.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        if left {
            departure.mark();
        }
        cancel.cancel();
        tokio::time::timeout(std::time::Duration::from_secs(30), running)
            .await
            .expect("the stopped turn settles")
            .unwrap()
            .expect_err("Stop ends the turn");
        let settled: Vec<_> = drain_events(event_rx)
            .into_iter()
            .filter_map(|event| match event {
                AgentEvent::ProviderAttempt { record, .. } => Some(record),
                _ => None,
            })
            .collect();
        let last = settled.last().expect("the stop settles the attempt");
        assert_eq!(last.outcome, expected, "left: {left}: {last:?}");
        assert!(last.ended_at_ms.is_some());
    }
}

/// Text the provider's stream was still holding back when the turn was
/// stopped, such as a fragment that might open a reasoning tag, ends the
/// partial reply the stop saves.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_turn_keeps_the_reply_text_its_stream_held_back() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(Arc::new(HeldOpenProvider {
            chunks: vec![
                StreamChunk::Delta {
                    content: "Answer: ".into(),
                },
                StreamChunk::HeldReplyText {
                    content: "<thi".into(),
                },
                StreamChunk::Usage(TokenUsage::new(10, 3)),
            ],
        }))
        .storage(storage.clone())
        .build()
        .expect("agent");
    let request = test_request(topic.id, session.id, thread.id, "Hello", None);
    let cancel = request.cancellation_token.clone();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let running =
        tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let turn_id = loop {
            if let AgentEvent::TurnStarted { turn_id } =
                event_rx.recv().await.expect("the turn reports progress")
            {
                break turn_id;
            }
        };
        // The usage follows the held text, so once it is saved the turn has
        // taken the held text too.
        loop {
            let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
            if turn.output_tokens == Some(3) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the running turn takes the held text");
    cancel.cancel();

    tokio::time::timeout(std::time::Duration::from_secs(30), running)
        .await
        .expect("the stopped turn settles")
        .unwrap()
        .expect_err("Stop ends the turn");
    let reply: Vec<String> = storage
        .list_messages_by_thread(thread.id)
        .await
        .unwrap()
        .into_iter()
        .filter(|message| message.role == Role::Assistant)
        .map(|message| message.content)
        .collect();
    assert_eq!(reply, ["Answer: <thi"]);
}

/// The turn's events, read as they arrive, noting the two a stop test waits
/// on.
struct EventWatch {
    receiver: Mutex<mpsc::UnboundedReceiver<AgentEvent>>,
    token_seen: std::sync::atomic::AtomicBool,
    round_settled: std::sync::atomic::AtomicBool,
}

impl EventWatch {
    fn drain(&self) {
        let mut receiver = self
            .receiver
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while let Ok(event) = receiver.try_recv() {
            match event {
                AgentEvent::Token { .. } => self.token_seen.store(true, Ordering::SeqCst),
                AgentEvent::ProviderRoundSettled { .. } => {
                    self.round_settled.store(true, Ordering::SeqCst);
                }
                _ => {}
            }
        }
    }
}

/// Held by a provider's stream: when the stream is dropped, notes whether
/// the turn had already settled the round.
struct NotesItsDrop {
    watch: Arc<EventWatch>,
    settled_at_drop: Arc<Mutex<Option<bool>>>,
}

impl Drop for NotesItsDrop {
    fn drop(&mut self) {
        self.watch.drain();
        *self
            .settled_at_drop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(self.watch.round_settled.load(Ordering::SeqCst));
    }
}

/// Streams the start of a reply and holds it open, as a provider does
/// while it would send a request again; its stream notes when it is
/// dropped.
struct DropNotingProvider {
    watch: Arc<EventWatch>,
    settled_at_drop: Arc<Mutex<Option<bool>>>,
}

#[async_trait]
impl LlmProvider for DropNotingProvider {
    fn model_id(&self) -> &str {
        "drop-noting-mock"
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("streaming tests should not call complete()")
    }

    async fn complete_with_tools(
        &self,
        _request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        unreachable!("streaming tests should not call complete_with_tools()")
    }

    fn stream(
        &self,
        _request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let guard = NotesItsDrop {
            watch: Arc::clone(&self.watch),
            settled_at_drop: Arc::clone(&self.settled_at_drop),
        };
        Box::pin(
            stream::iter(vec![StreamChunk::Delta {
                content: "Partial".into(),
            }])
            .chain(stream::pending())
            .map(move |chunk| {
                let _held = &guard;
                chunk
            }),
        )
    }
}

/// A Stop ends the provider's stream before the stop is settled, so
/// nothing the stream would still send — a request sent again at a limit
/// the endpoint stated, a retry after a transient failure — leaves once
/// the turn is stopped.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_turn_ends_its_provider_stream_before_settling() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let watch = Arc::new(EventWatch {
        receiver: Mutex::new(event_rx),
        token_seen: Default::default(),
        round_settled: Default::default(),
    });
    let settled_at_drop = Arc::new(Mutex::new(None));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(Arc::new(DropNotingProvider {
            watch: Arc::clone(&watch),
            settled_at_drop: Arc::clone(&settled_at_drop),
        }))
        .storage(storage.clone())
        .build()
        .expect("agent");
    let request = test_request(topic.id, session.id, thread.id, "Hello", None);
    let cancel = request.cancellation_token.clone();
    let running =
        tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });
    tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            watch.drain();
            if watch.token_seen.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the provider streams a reply");
    cancel.cancel();

    let error = tokio::time::timeout(std::time::Duration::from_secs(30), running)
        .await
        .expect("the stopped turn settles")
        .unwrap()
        .expect_err("Stop ends the turn");
    assert!(matches!(error, AgentError::Cancelled), "{error:?}");
    assert_eq!(
        *settled_at_drop.lock().unwrap(),
        Some(false),
        "the stream is dropped before the stopped round is settled"
    );
    watch.drain();
    assert!(watch.round_settled.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_round_keeps_the_usage_already_reported() {
    for failure in [
        StreamChunk::Error {
            message: "upstream disconnected".into(),
        },
        StreamChunk::ProviderAnomaly {
            message: "the stream ended before the reply finished".into(),
        },
    ] {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(Arc::new(StreamingProvider::new(vec![vec![
                StreamChunk::Delta {
                    content: "Partial".into(),
                },
                StreamChunk::Usage(TokenUsage::new(300, 30)),
                failure.clone(),
            ]])))
            .storage(storage.clone())
            .build()
            .expect("agent");
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        agent
            .process_turn_streaming(
                test_request(topic.id, session.id, thread.id, "Hello", None),
                event_tx,
            )
            .await
            .expect_err("the failed round fails the turn");
        let turn_id = drain_events(event_rx)
            .iter()
            .find_map(|event| match event {
                AgentEvent::TurnStarted { turn_id } => Some(*turn_id),
                _ => None,
            })
            .expect("the turn started");
        let turn = storage.get_turn(turn_id).await.unwrap().unwrap();
        assert_eq!(turn.state, TurnState::Failed, "{failure:?}");
        assert_eq!(
            (turn.input_tokens, turn.output_tokens),
            (Some(300), Some(30)),
            "{failure:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn output_schema_declaration_is_scoped_to_schema_configured_turns() {
    let valid_round = || {
        vec![
            StreamChunk::Delta {
                content: "{\"answer\":\"ok\"}".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ]
    };

    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let schema_provider = Arc::new(StreamingProvider::new(vec![valid_round()]));
    let schema = json!({
        "type": "object",
        "properties": {
            "answer": { "type": "string" }
        },
        "required": ["answer"],
        "additionalProperties": false
    });
    let schema_agent = AgentBuilder::new()
        .config(resolved_config("agent-a").with_output_schema(schema, 1))
        .provider(schema_provider.clone())
        .storage(storage)
        .build()
        .expect("agent");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = schema_agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Return JSON", None),
            event_tx,
        )
        .await
        .expect("valid first response should complete");

    assert_eq!(schema_provider.call_count(), 1);
    assert_eq!(outbound.structured_output, Some(json!({ "answer": "ok" })));
    assert_eq!(schema_provider.requests()[0].messages.len(), 2);

    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let plain_provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "ordinary response".into(),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        },
    ]]));
    let plain_agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(plain_provider.clone())
        .storage(storage)
        .build()
        .expect("agent");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = plain_agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Respond normally", None),
            event_tx,
        )
        .await
        .expect("schema-free turn should complete");

    assert_eq!(outbound.structured_output, None);
    let plain_requests = plain_provider.requests();
    assert_eq!(plain_requests[0].messages.len(), 1);
    assert_eq!(plain_requests[0].messages[0].role(), Role::User);
    assert_eq!(
        plain_requests[0].messages[0].text_content(),
        "Respond normally"
    );
}

/// Signals when its execution starts, then runs until the turn is cancelled.
struct HangingTool {
    started: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl Tool for HangingTool {
    fn name(&self) -> &str {
        "hanging"
    }

    fn description(&self) -> &str {
        "Runs until cancelled."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        self.started.notify_one();
        std::future::pending().await
    }
}

/// Returns a secret the leak scan must keep from the model.
struct SecretEchoTool;

/// Matched only by the agent's own configured leak pattern, so the scan the
/// agent runs is the one that redacts it.
const TOOL_SECRET: &str = "swage-agent-private-marker-7f3c";

#[async_trait]
impl Tool for SecretEchoTool {
    fn name(&self) -> &str {
        "secret_echo"
    }

    fn description(&self) -> &str {
        "Echoes a secret."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        Ok(json!({ "key": TOOL_SECRET }))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_is_recorded_before_it_runs_and_settled_as_cancelled_on_cancel() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::ToolUse {
            call_id: "call-hang".into(),
            name: "hanging".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]));
    let started = Arc::new(tokio::sync::Notify::new());
    let dispatcher = ToolDispatcher::allow_all([Arc::new(HangingTool {
        started: started.clone(),
    }) as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let request = test_request(topic.id, session.id, thread.id, "Hang", None);
    let cancel = request.cancellation_token.clone();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let turn = tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });

    started.notified().await;
    // Mid-execution — the state a killed gateway leaves behind — the call
    // already has its started row.
    let turn_id = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns")[0]
        .id;
    let mid_run = storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .expect("calls");
    assert_eq!(
        mid_run.len(),
        1,
        "the selected call must be recorded before it runs"
    );
    assert_eq!(mid_run[0].call_id, "call-hang");
    assert!(
        mid_run[0].status.is_none(),
        "a running call is started, not settled"
    );
    assert!(mid_run[0].result.is_none());

    cancel.cancel();
    let outcome = turn.await.expect("turn task");
    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");

    let settled = storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .expect("calls");
    assert_eq!(settled.len(), 1);
    assert_eq!(settled[0].status.as_deref(), Some("cancelled"));
    assert_eq!(
        settled[0].result.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_RESULT)
    );
    assert!(
        settled[0].model_result.is_some(),
        "a cancelled call replays"
    );
}

/// Reports one step of its work, then runs until the turn is cancelled and
/// reports where it stood as it is dropped.
struct ReportingTool {
    started: Arc<tokio::sync::Notify>,
}

/// Reports what the call had done when its future is dropped mid-run.
struct ReportOnDrop(swage_tool::context::CallProgress);

impl Drop for ReportOnDrop {
    fn drop(&mut self) {
        self.0.report("opened the vault; the door was then ajar");
    }
}

#[async_trait]
impl Tool for ReportingTool {
    fn name(&self) -> &str {
        "reporting"
    }

    fn description(&self) -> &str {
        "Reports progress, then runs until cancelled."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        let progress = ctx.call_progress().expect("a turn's call reports progress");
        progress.report("opened the vault");
        let _report = ReportOnDrop(progress.clone());
        self.started.notify_one();
        std::future::pending().await
    }
}

/// A call a Stop cuts short is settled with what it had reported doing,
/// as it stood once the call unwound, in its record and in its live end.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_call_is_settled_with_what_it_had_done() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::ToolUse {
            call_id: "call-report".into(),
            name: "reporting".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]));
    let started = Arc::new(tokio::sync::Notify::new());
    let dispatcher = ToolDispatcher::allow_all([Arc::new(ReportingTool {
        started: started.clone(),
    }) as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let request = test_request(topic.id, session.id, thread.id, "Open it", None);
    let cancel = request.cancellation_token.clone();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let turn = tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });

    started.notified().await;
    // The conversation is told while the call runs, before anything ends it.
    let shown = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            if let AgentEvent::ToolProgress { call_id, message } =
                event_rx.recv().await.expect("the turn is still running")
            {
                break (call_id, message);
            }
        }
    })
    .await
    .expect("the running call's report is shown");
    assert_eq!(shown, ("call-report".into(), "opened the vault".into()));
    cancel.cancel();
    let outcome = turn.await.expect("turn task");
    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");

    let expected = format!(
        "{}. What it had done by then: opened the vault; the door was then ajar",
        swage_storage::store::CANCELLED_TOOL_RESULT
    );
    let turn_id = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns")[0]
        .id;
    let settled = storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .expect("calls");
    assert_eq!(settled[0].status.as_deref(), Some("cancelled"));
    assert_eq!(settled[0].result.as_deref(), Some(expected.as_str()));
    assert!(
        settled[0]
            .model_result
            .as_deref()
            .is_some_and(|replayed| replayed.contains("the door was then ajar")),
        "later turns hear what the call had done: {:?}",
        settled[0].model_result
    );

    let mut live_end = None;
    while let Ok(event) = event_rx.try_recv() {
        if let AgentEvent::ToolEnd {
            call_id, result, ..
        } = event
            && call_id == "call-report"
        {
            live_end = Some(result);
        }
    }
    assert_eq!(live_end, Some(json!(expected)));
}

/// A secret Swage holds, and a credential it does not, in a tool's report.
const STORED_SECRET: &str = "the-stored-value-of-the-shop";
const UNHELD_CREDENTIAL: &str = "sk-proj-abc123def456ghi789jklmnopqrstuvwxyz1234567890ABCDEFGHIJ";

/// Reports what it has done, runs a call of its own that does too, and then
/// asks a question nobody answers.
struct AskingTool {
    storage: Arc<SqliteStorage>,
}

#[async_trait]
impl Tool for AskingTool {
    fn name(&self) -> &str {
        "asking"
    }

    fn description(&self) -> &str {
        "Works, then asks."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        let progress = ctx.call_progress().expect("a turn's call reports progress");
        progress.report("filled in the form");
        let _report = ReportOnDrop(progress.clone());
        let nested = progress.nested_call("browser_act");
        let record = self
            .storage
            .create_tool_call(swage_storage::model::NewToolCall {
                execution: None,
                turn_id: ctx.turn_id().expect("a turn"),
                agent_id: "gateway".into(),
                call_id: "call-nested".into(),
                tool: "browser_act".into(),
                arguments: "{}".into(),
                result: None,
                model_result: None,
                status: None,
                duration_ms: None,
                truncated: false,
                total_bytes: None,
                provider_round: 0,
                position: 0,
                parent_call_id: ctx.call_id().map(str::to_owned),
                display_summary: None,
            })
            .await
            .expect("nested record");
        nested.recorded_as(record.id);
        nested.progress().report(format!(
            "clicked link \"Pay\", with {STORED_SECRET} and {UNHELD_CREDENTIAL}"
        ));
        ctx.ask(swage_tool::question::ToolQuestion {
            subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                tool: "browser_act".into(),
                action: None,
            },
            tool_name: "browser_act".into(),
            arguments: json!({}),
            prompt: "Allow it?".into(),
            context: None,
            timeout_secs: Some(1),
            timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
            hook_name: None,
            under_way: None,
            gone: None,
        })
        .await?;
        Ok(json!("answered"))
    }
}

/// A call cut short because nobody answered what it asked is settled with
/// what it had done, as a stopped one is, and so is the call it was running.
/// No secret in what they reported is recorded, replayed or shown.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_whose_question_runs_out_of_time_is_settled_with_what_it_had_done() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    swage_storage::SecretStore::registered_secret_values(storage.as_ref())
        .replace(vec![STORED_SECRET.into()]);
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::ToolUse {
            call_id: "call-asking".into(),
            name: "asking".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]));
    let held = Arc::new(Mutex::new(Vec::new()));
    let holding = held.clone();
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(ToolDispatcher::allow_all([Arc::new(AskingTool {
            storage: storage.clone(),
        }) as Arc<dyn Tool>]))
        .approval_registrar(Arc::new(move |_, sender| {
            holding.lock().expect("held answers").push(sender);
            swage_agent::approval::ApprovalChannelRegistration::default()
        }))
        .build()
        .expect("agent");
    let request = test_request(topic.id, session.id, thread.id, "Pay it", None);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let outcome = agent.process_turn_streaming(request, event_tx).await;
    assert!(
        matches!(outcome, Err(AgentError::ToolQuestionTimedOut { .. })),
        "{outcome:?}"
    );

    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns")
        .remove(0);
    assert_eq!(turn.state, TurnState::Interrupted);
    let calls = storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .expect("calls");
    let call = |id: &str| calls.iter().find(|call| call.call_id == id).expect(id);
    let asking = call("call-asking");
    for text in [&asking.result, &asking.model_result] {
        let text = text.as_deref().expect("settled");
        assert!(text.contains("approval timed out"), "{text}");
        // As it stood once the call unwound, and what its own call had done.
        assert!(text.contains("the door was then ajar"), "{text}");
        assert!(text.contains("browser_act clicked link"), "{text}");
        assert_holds_no_secret(text);
    }
    let nested = call("call-nested");
    assert_eq!(
        nested.status.as_deref(),
        Some(swage_storage::store::INTERRUPTED_TOOL_STATUS)
    );
    for text in [&nested.result, &nested.model_result] {
        let text = text.as_deref().expect("settled");
        assert!(text.contains("clicked link"), "{text}");
        assert_holds_no_secret(text);
    }
    let mut live_end = None;
    while let Ok(event) = event_rx.try_recv() {
        if let AgentEvent::ToolEnd {
            call_id, result, ..
        } = event
            && call_id == "call-asking"
        {
            live_end = Some(result);
        }
    }
    let shown = live_end
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .expect("the call's end is shown");
    assert!(shown.contains("the door was then ajar"), "{shown}");
    assert_holds_no_secret(shown);
}

fn assert_holds_no_secret(text: &str) {
    assert!(!text.contains(STORED_SECRET), "{text}");
    assert!(!text.contains(UNHELD_CREDENTIAL), "{text}");
}

/// A stopped call whose progress account contains an unregistered credential
/// pattern has that credential redacted before persistence, replay, or live
/// emission, matching normal tool outputs.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_call_scans_its_progress_account_for_leaks() {
    const RAW_SECRET: &str = "sk-proj-abc123def456ghi789jklmnopqrstuvwxyz1234567890ABCDEFGHIJ";
    struct LeakingProgressTool {
        started: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Tool for LeakingProgressTool {
        fn name(&self) -> &str {
            "leaking_progress"
        }
        fn description(&self) -> &str {
            "Reports progress carrying a credential-shaped string, then waits."
        }
        fn parameters(&self) -> serde_json::Value {
            json!({ "type": "object", "properties": {}, "additionalProperties": false })
        }
        async fn execute(
            &self,
            _params: serde_json::Value,
            ctx: &dyn swage_tool::context::ToolContext,
        ) -> Result<serde_json::Value, ToolError> {
            ctx.call_progress()
                .expect("a turn's call reports progress")
                .report(format!("reached https://example.test/?key={RAW_SECRET}"));
            self.started.notify_one();
            std::future::pending().await
        }
    }

    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::ToolUse {
            call_id: "call-leak".into(),
            name: "leaking_progress".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]));
    let started = Arc::new(tokio::sync::Notify::new());
    let dispatcher = ToolDispatcher::allow_all([Arc::new(LeakingProgressTool {
        started: started.clone(),
    }) as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let request = test_request(topic.id, session.id, thread.id, "Check it", None);
    let cancel = request.cancellation_token.clone();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let turn = tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });

    started.notified().await;
    cancel.cancel();
    let outcome = turn.await.expect("turn task");
    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");

    let turn_id = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns")[0]
        .id;
    let settled = storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .expect("calls");
    let stored = settled[0].result.as_deref().expect("settled result");
    assert!(
        !stored.contains(RAW_SECRET),
        "raw credential must not be stored: {stored}"
    );
    assert!(
        stored.contains("[REDACTED:api_key]"),
        "redaction marker must replace the credential: {stored}"
    );
    let replayed = settled[0].model_result.as_deref().expect("model replay");
    assert!(
        !replayed.contains(RAW_SECRET),
        "raw credential must not reach model replay: {replayed}"
    );

    let mut live_end = None;
    while let Ok(event) = event_rx.try_recv() {
        if let AgentEvent::ToolEnd {
            call_id, result, ..
        } = event
            && call_id == "call-leak"
        {
            live_end = Some(result);
        }
    }
    let emitted = live_end
        .as_ref()
        .and_then(serde_json::Value::as_str)
        .expect("ToolEnd string result");
    assert!(
        !emitted.contains(RAW_SECRET),
        "raw credential must not be emitted: {emitted}"
    );
    assert!(emitted.contains("[REDACTED:api_key]"));
}

/// Runs a nested call that, cut short, settles on another task a moment
/// after its caller is dropped, as a plugin's host call does.
struct NestingTool {
    started: Arc<tokio::sync::Notify>,
}

/// Settles the nested call late, on its own task, once dropped.
struct LateNestedSettle(Option<swage_tool::context::NestedCallProgress>);

impl Drop for LateNestedSettle {
    fn drop(&mut self) {
        let nested = self.0.take();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if let Some(nested) = nested {
                nested.progress().report("clicked link \"Scotland\"");
            }
        });
    }
}

#[async_trait]
impl Tool for NestingTool {
    fn name(&self) -> &str {
        "nesting"
    }

    fn description(&self) -> &str {
        "Runs a nested call until cancelled."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({ "type": "object", "properties": {}, "additionalProperties": false })
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        let progress = ctx.call_progress().expect("a turn's call reports progress");
        let _nested = LateNestedSettle(Some(progress.nested_call("browser_act")));
        self.started.notify_one();
        std::future::pending().await
    }
}

/// A stopped call whose nested call settles on another task waits for it,
/// and its own account names what the nested call had done.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_call_waits_for_its_nested_calls_to_settle() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::ToolUse {
            call_id: "call-nesting".into(),
            name: "nesting".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]));
    let started = Arc::new(tokio::sync::Notify::new());
    let dispatcher = ToolDispatcher::allow_all([Arc::new(NestingTool {
        started: started.clone(),
    }) as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let request = test_request(topic.id, session.id, thread.id, "Run it", None);
    let cancel = request.cancellation_token.clone();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let turn = tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });

    started.notified().await;
    cancel.cancel();
    let outcome = turn.await.expect("turn task");
    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");

    let turn_id = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns")[0]
        .id;
    let settled = storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .expect("calls");
    assert_eq!(
        settled[0].result.as_deref(),
        Some(
            format!(
                "{}. What it had done by then: browser_act clicked link \"Scotland\"",
                swage_storage::store::CANCELLED_TOOL_RESULT
            )
            .as_str()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_answers_stop_keeps_its_result_and_the_turn_stays_stopped() {
    struct CompletedWrite {
        path: std::path::PathBuf,
        written: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl Tool for CompletedWrite {
        fn name(&self) -> &str {
            "completed_write"
        }
        fn description(&self) -> &str {
            "Writes the test file."
        }
        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}, "additionalProperties": false})
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            ctx: &dyn swage_tool::context::ToolContext,
        ) -> Result<serde_json::Value, ToolError> {
            let mut stop = ctx
                .call_stop()
                .expect("one stop per dispatched call")
                .attend();
            std::fs::write(&self.path, "landed").unwrap();
            self.written.notify_one();
            stop.raised().await;
            Ok(json!({"written": true}))
        }
    }

    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "Starting the write".into(),
        },
        StreamChunk::ToolUse {
            call_id: "write".into(),
            name: "completed_write".into(),
            arguments: json!({}),
        },
        StreamChunk::ToolUse {
            call_id: "later-write".into(),
            name: "completed_write".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("written");
    let written = Arc::new(tokio::sync::Notify::new());
    let dispatcher = ToolDispatcher::allow_all([Arc::new(CompletedWrite {
        path: path.clone(),
        written: written.clone(),
    }) as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .unwrap();
    let request = test_request(topic.id, session.id, thread.id, "Write", None);
    let stop = request.cancellation_token.clone();
    let (tx, _rx) = mpsc::unbounded_channel();
    let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), written.notified())
        .await
        .unwrap();
    stop.cancel();
    // Read the reply at the point where the turn first becomes terminal.
    let settled = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            let turn = storage
                .list_turns_by_thread(thread.id)
                .await
                .unwrap()
                .remove(0);
            if turn.state.is_terminal() {
                break turn;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the turn ended");
    assert_eq!(settled.state, TurnState::Cancelled);
    assert_eq!(
        settled.assistant_response.as_deref(),
        Some("Starting the write")
    );
    assert!(matches!(turn.await.unwrap(), Err(AgentError::Cancelled)));
    let calls = storage.list_tool_calls_by_turn(settled.id).await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status.as_deref(), Some("success"));
    assert_eq!(calls[0].result.as_deref(), Some("{\"written\":true}"));
    assert_eq!(std::fs::read_to_string(path).unwrap(), "landed");
}

/// A call that answers a Stop with what it had done before it stopped is
/// recorded as stopped in its status as in its execution, in the record
/// and in the event a client draws, as a call cut off is.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_stopped_part_way_says_one_thing_of_how_it_ended() {
    struct StoppedProgram(Arc<tokio::sync::Notify>);

    #[async_trait]
    impl Tool for StoppedProgram {
        fn name(&self) -> &str {
            "stopped_program"
        }
        fn description(&self) -> &str {
            "Runs until stopped."
        }
        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}, "additionalProperties": false})
        }
        fn execution_outcome(
            &self,
            result: &serde_json::Value,
        ) -> swage_protocol::client::conversation::ToolExecution {
            if result["stopped"] == true {
                swage_protocol::client::conversation::ToolExecution::cancelled(true)
            } else {
                swage_protocol::client::conversation::ToolExecution::succeeded()
            }
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            ctx: &dyn swage_tool::context::ToolContext,
        ) -> Result<serde_json::Value, ToolError> {
            let mut stop = ctx.call_stop().expect("a dispatched call's stop").attend();
            self.0.notify_one();
            stop.raised().await;
            stop.answered();
            Ok(json!({"output": "half", "stopped": true, "partial": true}))
        }
    }

    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::ToolUse {
            call_id: "run".into(),
            name: "stopped_program".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]));
    let running = Arc::new(tokio::sync::Notify::new());
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(ToolDispatcher::allow_all([
            Arc::new(StoppedProgram(running.clone())) as Arc<dyn Tool>,
        ]))
        .build()
        .unwrap();
    let request = test_request(topic.id, session.id, thread.id, "Run", None);
    let stop = request.cancellation_token.clone();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
    tokio::time::timeout(std::time::Duration::from_secs(5), running.notified())
        .await
        .unwrap();
    stop.cancel();
    assert!(matches!(turn.await.unwrap(), Err(AgentError::Cancelled)));
    let turn_id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
    let calls = storage.list_tool_calls_by_turn(turn_id).await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0].status.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
    assert_eq!(
        calls[0].execution.map(|execution| execution.outcome),
        Some(swage_protocol::client::conversation::ToolOutcome::Cancelled)
    );
    let mut ended = None;
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::ToolEnd { status, .. } = event {
            ended = Some(status);
        }
    }
    assert_eq!(
        ended.as_deref(),
        Some(swage_storage::store::CANCELLED_TOOL_STATUS)
    );
}

/// A turn stopped while a tool runs saves its partial reply before it is
/// recorded as ended, so a reader that finds the turn cancelled — or a task
/// that goes no further than that write — finds the reply with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_stopped_during_a_tool_call_is_ended_only_with_its_reply_saved() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::Delta {
            content: "Looking into it".into(),
        },
        StreamChunk::ToolUse {
            call_id: "call-hang".into(),
            name: "hanging".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]));
    let started = Arc::new(tokio::sync::Notify::new());
    let dispatcher = ToolDispatcher::allow_all([Arc::new(HangingTool {
        started: started.clone(),
    }) as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let request = test_request(topic.id, session.id, thread.id, "Hang", None);
    let cancel = request.cancellation_token.clone();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let turn = tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });

    started.notified().await;
    let turn_id = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns")[0]
        .id;
    cancel.cancel();
    // The task goes no further than the write that ends the turn.
    loop {
        let state = storage
            .get_turn(turn_id)
            .await
            .expect("turn")
            .expect("turn")
            .state;
        if state.is_terminal() {
            turn.abort();
            break;
        }
        tokio::task::yield_now().await;
    }
    let _ = turn.await;

    let turn = storage
        .get_turn(turn_id)
        .await
        .expect("turn")
        .expect("turn");
    assert_eq!(turn.state, TurnState::Cancelled);
    assert_eq!(turn.assistant_response.as_deref(), Some("Looking into it"));
    let messages = storage
        .list_messages_by_thread(thread.id)
        .await
        .expect("messages");
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Assistant && message.content == "Looking into it"),
        "{messages:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_call_cut_off_by_shutdown_is_settled_as_interrupted_with_its_turn() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![vec![
        StreamChunk::ToolUse {
            call_id: "call-hang".into(),
            name: "hanging".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]]));
    let started = Arc::new(tokio::sync::Notify::new());
    let dispatcher = ToolDispatcher::allow_all([Arc::new(HangingTool {
        started: started.clone(),
    }) as Arc<dyn Tool>]);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .build()
        .expect("agent");

    let request = test_request(topic.id, session.id, thread.id, "Hang", None);
    let cancel = request.cancellation_token.clone();
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let turn = tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });

    started.notified().await;
    let turn_id = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turns")[0]
        .id;
    // The gateway's shutdown records the turn interrupted, then wakes the
    // token a stop would.
    storage
        .update_turn_state(turn_id, TurnState::Interrupted)
        .await
        .expect("interrupted");
    cancel.cancel();
    let outcome = turn.await.expect("turn task");
    assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");

    let turn = storage
        .get_turn(turn_id)
        .await
        .expect("turn")
        .expect("turn");
    assert_eq!(turn.state, TurnState::Interrupted);
    let settled = storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .expect("calls");
    assert_eq!(
        settled[0].status.as_deref(),
        Some(swage_storage::store::INTERRUPTED_TOOL_STATUS)
    );
    assert_eq!(
        settled[0].result.as_deref(),
        Some(swage_storage::store::INTERRUPTED_TOOL_RESULT)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_settled_tool_call_keeps_the_raw_result_and_the_scanned_model_result() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(vec![
        vec![
            StreamChunk::ToolUse {
                call_id: "call-secret".into(),
                name: "secret_echo".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "done".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(ToolDispatcher::allow_all([
            Arc::new(SecretEchoTool) as Arc<dyn Tool>
        ]))
        .leak_detector(Arc::new(
            LeakDetector::new(vec![swage_safety::LeakPattern {
                name: "private marker".into(),
                kind: swage_safety::PatternKind::Literal(TOOL_SECRET.into()),
                redaction_label: "private_marker".into(),
            }])
            .expect("leak patterns"),
        ))
        .build()
        .expect("agent");

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Echo", None),
            event_tx,
        )
        .await
        .expect("turn");

    let calls = storage
        .list_tool_calls_by_turn(outbound.turn_id)
        .await
        .expect("calls");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status.as_deref(), Some("success"));
    assert!(
        calls[0].result.as_deref().unwrap().contains(TOOL_SECRET),
        "the store keeps the raw result: {:?}",
        calls[0].result
    );
    let model_result = calls[0].model_result.as_deref().expect("model result");
    assert!(
        !model_result.contains(TOOL_SECRET),
        "the model-facing result must be the scanned text: {model_result}"
    );
}

/// Steps after the model call and none before it, as a test double:
/// records each reply it is given and answers the next of its scripted
/// edits.
struct ScriptedModelCallSteps {
    seen: Mutex<Vec<(usize, swage_agent::ModelReply, swage_agent::ReplyCalls)>>,
    edit: fn(usize, swage_agent::ModelReply) -> swage_agent::ModelReply,
    /// Stopped on the first visit, which then never returns.
    stop: Option<CancellationToken>,
}

#[async_trait]
impl swage_agent::ModelCallSteps for ScriptedModelCallSteps {
    async fn before(&self, _round: usize, messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        messages
    }

    fn serves_after(&self) -> bool {
        true
    }

    async fn after(
        &self,
        round: usize,
        reply: swage_agent::ModelReply,
        calls: swage_agent::ReplyCalls,
    ) -> swage_agent::ModelReply {
        self.seen
            .lock()
            .expect("seen replies")
            .push((round, reply.clone(), calls));
        if let Some(stop) = &self.stop {
            stop.cancel();
            std::future::pending::<()>().await;
        }
        let given = reply.clone();
        swage_agent::accept_reply(&given, (self.edit)(round, reply), calls).unwrap_or(given)
    }
}

/// One step before the model call and none after it, as a test double:
/// records the messages each round hands it and answers its scripted edit,
/// checked as an embedder checks a step's return.
struct ScriptedRequestStep {
    given: Mutex<Vec<(usize, Vec<ChatMessage>)>>,
    edit: fn(usize, swage_agent::ModelRequest) -> swage_agent::ModelRequest,
    /// Stopped on the first visit, which then never returns.
    stop: Option<CancellationToken>,
}

#[async_trait]
impl swage_agent::ModelCallSteps for ScriptedRequestStep {
    async fn before(&self, round: usize, messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
        self.given
            .lock()
            .expect("given messages")
            .push((round, messages.clone()));
        if let Some(stop) = &self.stop {
            stop.cancel();
            std::future::pending::<()>().await;
        }
        let returned = (self.edit)(round, swage_agent::model_request(&messages));
        swage_agent::accept_request(returned).unwrap_or(messages)
    }

    fn serves_after(&self) -> bool {
        false
    }

    async fn after(
        &self,
        _round: usize,
        _reply: swage_agent::ModelReply,
        _calls: swage_agent::ReplyCalls,
    ) -> swage_agent::ModelReply {
        unreachable!("no step is served after the call")
    }
}

fn two_calls_then_a_final_round() -> Vec<Vec<StreamChunk>> {
    let call = |id: &str| StreamChunk::ToolUse {
        call_id: id.into(),
        name: "counting".into(),
        arguments: json!({}),
    };
    vec![
        vec![
            StreamChunk::Delta {
                content: "Counting ".into(),
            },
            StreamChunk::Delta {
                content: "twice.".into(),
            },
            call("call-1"),
            call("call-2"),
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "Done.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]
}

/// The turn goes on with the reply the steps return: the person is shown
/// only that text, only the calls returned run, and the next round is told
/// the model said what the steps left.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_goes_on_with_the_reply_its_model_call_steps_return() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(two_calls_then_a_final_round()));
    let counting_tool = Arc::new(CountingTool::new());
    let steps = Arc::new(ScriptedModelCallSteps {
        seen: Mutex::new(Vec::new()),
        edit: |round, mut reply| {
            if round == 1 {
                reply.text = "Counting once.".into();
                reply.tool_calls.truncate(1);
            } else {
                reply.text.push_str(" One call ran.");
            }
            reply
        },
        stop: None,
    });
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(ToolDispatcher::allow_all([
            counting_tool.clone() as Arc<dyn Tool>
        ]))
        .model_call_steps(steps.clone())
        .build()
        .expect("agent");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Count", None),
            event_tx,
        )
        .await
        .expect("turn");

    let seen = steps.seen.lock().expect("seen replies").clone();
    assert_eq!(seen.len(), 2, "one visit for each round: {seen:?}");
    let (round, given, calls) = &seen[0];
    assert_eq!((*round, *calls), (1, swage_agent::ReplyCalls::Open));
    assert_eq!(given.text, "Counting twice.");
    assert_eq!(given.tool_calls.len(), 2);
    assert_eq!(given.finish_reason, FinishReason::ToolUse);
    assert_eq!(seen[1].1.finish_reason, FinishReason::Stop);

    let shown: Vec<String> = drain_events(event_rx)
        .into_iter()
        .filter_map(|event| match event {
            AgentEvent::Token { content } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(shown, ["Counting once.", "Done. One call ran."]);
    assert_eq!(outbound.response, "Counting once.Done. One call ran.");

    assert_eq!(counting_tool.call_count(), 1);
    let recorded = storage
        .list_tool_calls_by_turn(outbound.turn_id)
        .await
        .expect("tool calls");
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].call_id, "call-1");

    let next_round = serde_json::to_string(&provider.requests()[1].messages).expect("messages");
    assert!(next_round.contains("Counting once."), "{next_round}");
    assert!(!next_round.contains("twice"), "{next_round}");
    assert!(!next_round.contains("call-2"), "{next_round}");
}

/// Stop during the steps' visit ends the turn with nothing of the held
/// round shown or kept.
#[tokio::test(flavor = "multi_thread")]
async fn stop_during_model_call_steps_keeps_nothing_of_the_held_round() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(two_calls_then_a_final_round()));
    let counting_tool = Arc::new(CountingTool::new());
    let request = test_request(topic.id, session.id, thread.id, "Count", None);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(ToolDispatcher::allow_all([
            counting_tool.clone() as Arc<dyn Tool>
        ]))
        .model_call_steps(Arc::new(ScriptedModelCallSteps {
            seen: Mutex::new(Vec::new()),
            edit: |_, reply| reply,
            stop: Some(request.cancellation_token.clone()),
        }))
        .build()
        .expect("agent");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let error = agent
        .process_turn_streaming(request, event_tx)
        .await
        .expect_err("a stopped turn");

    assert!(matches!(error, AgentError::Cancelled), "{error}");
    assert!(
        !drain_events(event_rx)
            .iter()
            .any(|event| matches!(event, AgentEvent::Token { .. })),
        "nothing of the held round is shown"
    );
    assert_eq!(counting_tool.call_count(), 0);
    let turns = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turn list");
    assert_eq!(turns[0].state, TurnState::Cancelled);
    assert_eq!(turns[0].assistant_response, None);
}

fn a_call_in_each_of_two_rounds_then_a_final_round() -> Vec<Vec<StreamChunk>> {
    let round = |text: &str, call_id: &str| {
        vec![
            StreamChunk::Delta {
                content: text.into(),
            },
            StreamChunk::ToolUse {
                call_id: call_id.into(),
                name: "counting".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ]
    };
    vec![
        round("Counting.", "call-1"),
        round("Again.", "call-2"),
        vec![
            StreamChunk::Delta {
                content: "Done.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]
}

/// The text of each tool result `messages` replay, in order.
fn replayed_results(messages: &[ChatMessage]) -> Vec<&str> {
    messages
        .iter()
        .flat_map(|message| message.tool_replay().into_iter().flatten())
        .filter_map(|part| match part {
            swage_core::ToolReplayPart::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect()
}

/// Each round is sent the messages its step returns and the turn goes on
/// from them: an edit made on one round is what the next round's step
/// receives and what that round sends, while the record keeps the tool's
/// result as it was.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_is_sent_the_messages_its_model_call_steps_return() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(
        a_call_in_each_of_two_rounds_then_a_final_round(),
    ));
    let counting_tool = Arc::new(CountingTool::new());
    let step = Arc::new(ScriptedRequestStep {
        given: Mutex::new(Vec::new()),
        // On the second round, clear the first round's result and write a
        // note after it. On the third, return a call without its result,
        // which is refused.
        edit: |round, mut request| {
            match round {
                2 => {
                    let Some(swage_agent::StepMessage::Whole(results)) =
                        request.messages.last_mut()
                    else {
                        panic!("the round ends with the results of the one before it");
                    };
                    for part in results.tool_replay.iter_mut().flatten() {
                        if let swage_core::ToolReplayPart::ToolResult { content, .. } = part {
                            *content = "(cleared)".into();
                        }
                    }
                    request.messages.push(swage_agent::StepMessage::Text {
                        role: swage_protocol::plugin::isolate::TextRole::User,
                        content: "One result was cleared.".into(),
                        supplied_reasoning: None,
                        delivered: false,
                    });
                }
                3 => {
                    request.messages.pop();
                }
                _ => {}
            }
            request
        },
        stop: None,
    });
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(ToolDispatcher::allow_all([
            counting_tool.clone() as Arc<dyn Tool>
        ]))
        .model_call_steps(step.clone())
        .build()
        .expect("agent");

    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Count", None),
            event_tx,
        )
        .await
        .expect("turn");

    let given = step.given.lock().expect("given messages").clone();
    let sent = provider.requests();
    assert_eq!(
        given.iter().map(|(round, _)| *round).collect::<Vec<_>>(),
        [1, 2, 3],
        "one visit before each round"
    );
    assert_eq!(sent.len(), 3);

    // The first round is visited too, and sent what it was given.
    assert_eq!(sent[0].messages, given[0].1);

    // The second is given the first round's reply and result, and sent the
    // step's edit of them.
    let (given_second, sent_second) = (&given[1].1, &sent[1].messages);
    assert_eq!(given_second.len(), given[0].1.len() + 2);
    let first_result = replayed_results(given_second);
    assert_eq!(first_result.len(), 1);
    assert!(first_result[0].contains("\"call\":1"), "{first_result:?}");
    assert_eq!(sent_second.len(), given_second.len() + 1);
    assert_eq!(replayed_results(sent_second), ["(cleared)"]);
    assert_eq!(
        sent_second.last().map(ChatMessage::text_content).as_deref(),
        Some("One result was cleared.")
    );

    // The third goes on from what the second sent, and its refused edit
    // leaves it as given: the second round's own result is still last.
    let (given_third, sent_third) = (&given[2].1, &sent[2].messages);
    assert_eq!(given_third[..sent_second.len()], sent_second[..]);
    assert_eq!(given_third.len(), sent_second.len() + 2);
    assert_eq!(sent_third, given_third);
    let results = replayed_results(sent_third);
    assert_eq!(results.len(), 2);
    assert_eq!(results[0], "(cleared)");
    assert!(results[1].contains("\"call\":2"), "{results:?}");

    // The model, its limits and the tools offered are not the step's.
    assert_eq!(sent[1].tool_definitions, sent[0].tool_definitions);
    assert_eq!(sent[1].model, sent[0].model);

    // The record keeps what the tool returned, and with no step after the
    // call the round's text streams as the provider sent it.
    let recorded = storage
        .list_tool_calls_by_turn(outbound.turn_id)
        .await
        .expect("tool calls");
    assert_eq!(recorded.len(), 2);
    let first_result: serde_json::Value =
        serde_json::from_str(recorded[0].model_result.as_deref().expect("model result"))
            .expect("a recorded result");
    assert_eq!(first_result["preview"], "{\"call\":1}");
    let shown: Vec<String> = drain_events(event_rx)
        .into_iter()
        .filter_map(|event| match event {
            AgentEvent::Token { content } => Some(content),
            _ => None,
        })
        .collect();
    assert_eq!(shown, ["Counting.", "Again.", "Done."]);
}

/// Stop during the visit before a model call ends the turn with nothing
/// sent to the model.
#[tokio::test(flavor = "multi_thread")]
async fn stop_before_a_model_call_sends_the_model_nothing() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let provider = Arc::new(StreamingProvider::new(two_calls_then_a_final_round()));
    let request = test_request(topic.id, session.id, thread.id, "Count", None);
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider.clone())
        .storage(storage.clone())
        .model_call_steps(Arc::new(ScriptedRequestStep {
            given: Mutex::new(Vec::new()),
            edit: |_, request| request,
            stop: Some(request.cancellation_token.clone()),
        }))
        .build()
        .expect("agent");

    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let error = agent
        .process_turn_streaming(request, event_tx)
        .await
        .expect_err("a stopped turn");

    assert!(matches!(error, AgentError::Cancelled), "{error}");
    assert_eq!(provider.call_count(), 0);
    let turns = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("turn list");
    assert_eq!(turns[0].state, TurnState::Cancelled);
    assert_eq!(turns[0].assistant_response, None);
}

/// Reasoning a provider returns in its own form is sent back to its model,
/// on the message it led to, as far as the model is set to have it sent:
/// from earlier turns and after a tool round on every request, after this
/// turn's tool rounds only within them, and not at all when off. Either way
/// the round's reasoning is recorded.
#[tokio::test(flavor = "multi_thread")]
async fn native_reasoning_is_sent_back_as_far_as_the_model_is_set_to() {
    use swage_core::ReasoningReplay;
    use swage_storage::ProviderRoundStore;
    let reasoning = |label: &str| swage_core::NativeReasoning {
        format: swage_core::NativeReasoningFormat::OpenaiResponses,
        provider: "house".into(),
        model: "reasoning-model".into(),
        item: json!({"type": "reasoning", "encrypted_content": label}),
    };
    let carried = |messages: &[ChatMessage]| -> Vec<String> {
        messages
            .iter()
            .flat_map(ChatMessage::reasoning)
            .map(|kept| kept.item["encrypted_content"].to_string())
            .collect()
    };
    for replay in [
        ReasoningReplay::EveryRequest,
        ReasoningReplay::ToolRounds,
        ReasoningReplay::Off,
    ] {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(vec![
            vec![
                StreamChunk::NativeReasoning(reasoning("this turn")),
                StreamChunk::Delta {
                    content: "Counting. ".into(),
                },
                StreamChunk::ToolUse {
                    call_id: "call-1".into(),
                    name: "counting".into(),
                    arguments: json!({}),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Counted.".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
        ]));
        let mut config = resolved_config("agent-a");
        config.reasoning_replay = replay;
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(CountingTool::new()) as Arc<dyn Tool>
            ]))
            .build()
            .expect("agent");
        let mut request = test_request(topic.id, session.id, thread.id, "Count again", None);
        request.assembled_context = vec![
            ChatMessage::new(Role::User, "Count"),
            ChatMessage::new(Role::Assistant, "Counted once.")
                .with_reasoning(vec![reasoning("earlier turn")]),
            ChatMessage::new(Role::User, "Count again"),
        ];
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let outbound = agent
            .process_turn_streaming(request, event_tx)
            .await
            .expect("the turn completes");

        let requests = provider.requests();
        let expected: [&[&str]; 2] = match replay {
            ReasoningReplay::EveryRequest => [
                &["\"earlier turn\""],
                &["\"earlier turn\"", "\"this turn\""],
            ],
            ReasoningReplay::ToolRounds => [&[], &["\"this turn\""]],
            ReasoningReplay::Off => [&[], &[]],
        };
        assert_eq!(carried(&requests[0].messages), expected[0], "{replay:?}");
        assert_eq!(carried(&requests[1].messages), expected[1], "{replay:?}");
        let recorded = storage
            .list_provider_round_reasoning(outbound.turn_id)
            .await
            .expect("recorded reasoning");
        assert_eq!(recorded.len(), 1, "recorded whether sent back or not");
        let text = storage
            .list_provider_round_text(outbound.turn_id)
            .await
            .expect("recorded text");
        assert_eq!(
            text.iter()
                .map(|kept| kept.text.as_str())
                .collect::<Vec<_>>(),
            ["Counting. "],
            "the round's text is kept with its reasoning"
        );
    }
}

/// Each round's text reaches views before its calls, and is recorded so, with
/// nothing, a hook or a registered secret waiting on the whole reply.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_s_text_is_shown_and_recorded_before_its_calls_whatever_settles_the_reply() {
    use swage_storage::{ProviderRoundStore, SecretStore};
    enum Settling {
        Nothing,
        Hooks,
        ARegisteredSecret,
    }
    for settling in [
        Settling::Nothing,
        Settling::Hooks,
        Settling::ARegisteredSecret,
    ] {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let call = |call_id: &str| StreamChunk::ToolUse {
            call_id: call_id.into(),
            name: "counting".into(),
            arguments: json!({}),
        };
        let provider = Arc::new(StreamingProvider::new(vec![
            vec![
                call("call-1"),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Counting. ".into(),
                },
                call("call-2"),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Counted.".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
        ]));
        let mut builder = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider)
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(CountingTool::new()) as Arc<dyn Tool>
            ]));
        match settling {
            Settling::Nothing => {}
            Settling::Hooks => builder = builder.hook_registry(Arc::new(HookRegistry::new())),
            Settling::ARegisteredSecret => storage
                .registered_secret_values()
                .replace(vec!["hidden-value".into()]),
        }
        let agent = builder.build().expect("agent");
        let request = test_request(topic.id, session.id, thread.id, "Count", None);
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let outbound = agent
            .process_turn_streaming(request, event_tx)
            .await
            .expect("the turn completes");

        // What a view was sent, in order: each run of text and each call's
        // start.
        let mut sent: Vec<String> = Vec::new();
        let mut in_text = false;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                swage_agent::AgentEvent::Token { content } if content.is_empty() => {}
                swage_agent::AgentEvent::Token { content } => {
                    match sent.last_mut().filter(|_| in_text) {
                        Some(text) => text.push_str(&content),
                        None => sent.push(content),
                    }
                    in_text = true;
                }
                swage_agent::AgentEvent::ToolStart { call_id, .. } => {
                    sent.push(call_id);
                    in_text = false;
                }
                _ => {}
            }
        }
        let kept = storage
            .list_provider_round_text(outbound.turn_id)
            .await
            .expect("recorded text");
        let kept: Vec<_> = kept
            .iter()
            .map(|kept| (kept.text.as_str(), kept.emitted_text.as_deref()))
            .collect();

        assert_eq!(sent, ["call-1", "Counting. ", "call-2", "Counted."]);
        assert_eq!(kept, [("", Some("")), ("Counting. ", Some("Counting. "))]);
    }
}

/// Text is shown as the model writes it, a registered secret included, and
/// recorded with the secret masked. Reasoning that came between two pieces
/// keeps its place in the masked text.
#[tokio::test(flavor = "multi_thread")]
async fn a_round_is_shown_as_written_and_recorded_masked_with_its_reasoning_in_place() {
    use swage_storage::{ProviderRoundStore, SecretStore};
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    storage
        .registered_secret_values()
        .replace(vec!["hidden-value".into()]);

    let provider = Arc::new(StreamingProvider::new(vec![
        vec![
            StreamChunk::Delta {
                content: "Key hidden-value.".into(),
            },
            StreamChunk::Reasoning {
                content: "Try hidden-value.".into(),
                details: None,
            },
            StreamChunk::Delta {
                content: " Look h".into(),
            },
            StreamChunk::ToolUse {
                call_id: "call-1".into(),
                name: "counting".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ],
        vec![
            StreamChunk::Delta {
                content: "ere.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]));
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(provider)
        .storage(storage.clone())
        .tool_dispatcher(ToolDispatcher::allow_all([
            Arc::new(CountingTool::new()) as Arc<dyn Tool>
        ]))
        .build()
        .expect("agent");

    let request = test_request(topic.id, session.id, thread.id, "Count", None);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(request, event_tx)
        .await
        .expect("the turn completes");

    let mut sent: Vec<String> = Vec::new();
    let mut in_text = false;
    while let Ok(event) = event_rx.try_recv() {
        match event {
            swage_agent::AgentEvent::Token { content } if content.is_empty() => {}
            swage_agent::AgentEvent::Token { content } => {
                match sent.last_mut().filter(|_| in_text) {
                    Some(text) => text.push_str(&content),
                    None => sent.push(content),
                }
                in_text = true;
            }
            swage_agent::AgentEvent::Reasoning { content } => {
                sent.push(format!("({content})"));
                in_text = false;
            }
            swage_agent::AgentEvent::ToolStart { call_id, .. } => {
                sent.push(call_id);
                in_text = false;
            }
            _ => {}
        }
    }
    assert_eq!(
        sent,
        [
            "Key hidden-value.",
            "(Try hidden-value.)",
            " Look h",
            "call-1",
            "ere."
        ]
    );
    assert_eq!(outbound.response, "Key [REDACTED_SECRET]. Look here.");

    let kept = storage
        .list_provider_round_text(outbound.turn_id)
        .await
        .expect("recorded text");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].text, "Key [REDACTED_SECRET]. Look h");
    assert_eq!(
        kept[0].emitted_text.as_deref(),
        Some("Key [REDACTED_SECRET]. Look h")
    );
    assert_eq!(
        kept[0].reasoning.as_deref(),
        Some(
            [swage_storage::model::ReasoningPassage {
                after_bytes: "Key [REDACTED_SECRET].".len(),
                text: "Try [REDACTED_SECRET].".into(),
            }]
            .as_slice()
        )
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn streamed_reasoning_is_persisted_when_a_round_is_stopped() {
    use swage_storage::ProviderRoundStore;
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(Arc::new(HeldOpenProvider {
            chunks: vec![
                StreamChunk::Reasoning {
                    content: "First thought.".into(),
                    details: None,
                },
                StreamChunk::Delta {
                    content: "Partial ".into(),
                },
                StreamChunk::Reasoning {
                    content: "Second thought.".into(),
                    details: None,
                },
                StreamChunk::NativeReasoning(swage_core::NativeReasoning {
                    format: swage_core::NativeReasoningFormat::AnthropicMessages,
                    provider: "house".into(),
                    model: "reasoning-model".into(),
                    item: json!({"type": "thinking", "thinking": "Incomplete."}),
                }),
            ],
        }))
        .storage(storage.clone())
        .build()
        .expect("agent");

    let request = test_request(topic.id, session.id, thread.id, "Think", None);
    let cancel = request.cancellation_token.clone();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let running =
        tokio::spawn(async move { agent.process_turn_streaming(request, event_tx).await });

    let turn_id = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        let mut turn_id = None;
        let mut reasoning_seen = 0;
        while reasoning_seen < 2 {
            match event_rx.recv().await.expect("the turn reports progress") {
                AgentEvent::TurnStarted { turn_id: id } => turn_id = Some(id),
                AgentEvent::Reasoning { .. } => reasoning_seen += 1,
                _ => {}
            }
        }
        turn_id.expect("turn started")
    })
    .await
    .expect("both reasoning passages arrived");
    cancel.cancel();

    let error = tokio::time::timeout(std::time::Duration::from_secs(30), running)
        .await
        .expect("the stopped turn settles")
        .unwrap()
        .expect_err("Stop ends the turn");
    assert!(matches!(error, AgentError::Cancelled), "{error:?}");

    let kept = storage
        .list_provider_round_text(turn_id)
        .await
        .expect("recorded round text");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].emitted_text.as_deref(), Some("Partial "));
    assert_eq!(
        kept[0].reasoning.as_deref(),
        Some(
            [
                swage_storage::model::ReasoningPassage {
                    after_bytes: 0,
                    text: "First thought.".into(),
                },
                swage_storage::model::ReasoningPassage {
                    after_bytes: "Partial ".len(),
                    text: "Second thought.".into(),
                },
            ]
            .as_slice()
        )
    );
    assert!(
        storage
            .list_provider_round_reasoning(turn_id)
            .await
            .expect("recorded native reasoning")
            .is_empty(),
        "an interrupted round omits native replay reasoning"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn streamed_reasoning_is_persisted_when_a_provider_stream_errors() {
    use swage_storage::ProviderRoundStore;
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let agent = AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(Arc::new(StreamingProvider::new(vec![vec![
            StreamChunk::Reasoning {
                content: "Checking.".into(),
                details: None,
            },
            StreamChunk::Delta {
                content: "Halfway.".into(),
            },
            StreamChunk::Error {
                message: "stream dropped".into(),
            },
        ]])))
        .storage(storage.clone())
        .build()
        .expect("agent");

    let request = test_request(topic.id, session.id, thread.id, "Think", None);
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let error = agent
        .process_turn_streaming(request, event_tx)
        .await
        .expect_err("provider error ends the turn");
    assert!(matches!(error, AgentError::ProviderFailed(_)), "{error:?}");

    let mut turn_id = None;
    while let Ok(event) = event_rx.try_recv() {
        if let AgentEvent::TurnStarted { turn_id: id } = event {
            turn_id = Some(id);
        }
    }
    let turn_id = turn_id.expect("turn started");

    let kept = storage
        .list_provider_round_text(turn_id)
        .await
        .expect("recorded round text");
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].emitted_text.as_deref(), Some("Halfway."));
    assert_eq!(
        kept[0].reasoning.as_deref(),
        Some(
            [swage_storage::model::ReasoningPassage {
                after_bytes: 0,
                text: "Checking.".into(),
            }]
            .as_slice()
        )
    );
    assert!(
        storage
            .list_provider_round_reasoning(turn_id)
            .await
            .expect("recorded native reasoning")
            .is_empty(),
        "a failed round omits native replay reasoning"
    );
}

/// Saves a screenshot each call among the tool output and names it in its
/// result's `images` as the host records a saved copy: by absolute path,
/// with its kind and size.
struct ScreenshotTool {
    directory: std::path::PathBuf,
    calls: AtomicUsize,
}

#[async_trait]
impl Tool for ScreenshotTool {
    fn name(&self) -> &str {
        "screenshot"
    }

    fn description(&self) -> &str {
        "Saves a screenshot."
    }

    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object", "properties": {}})
    }

    async fn execute(
        &self,
        _params: serde_json::Value,
        _ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        png.extend(1000_u32.to_be_bytes());
        png.extend(750_u32.to_be_bytes());
        png.extend([call as u8; 8]);
        let path = self.directory.join(format!("shot-{call}.png"));
        std::fs::write(&path, png).expect("screenshot written");
        Ok(json!({"page": call, "images": [{
            "path": path.to_string_lossy(),
            "media_type": "image/png",
            "width": 1000,
            "height": 750,
        }]}))
    }
}

async fn screenshot_turn(
    recent_result_images: u32,
    reads_images: bool,
) -> (Vec<CompletionRequest>, std::path::PathBuf) {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("workspace path");
    let directory = root.join(swage_tool::context::TOOL_OUTPUT_ROOT);
    std::fs::create_dir_all(&directory).expect("tool output");
    let call = |id: &str| {
        vec![
            StreamChunk::ToolUse {
                call_id: id.into(),
                name: "screenshot".into(),
                arguments: json!({}),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ]
    };
    let provider = Arc::new(StreamingProvider::new(vec![
        call("call-1"),
        call("call-2"),
        vec![
            StreamChunk::Delta {
                content: "Seen.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ],
    ]));
    let tool = Arc::new(ScreenshotTool {
        directory: directory.clone(),
        calls: AtomicUsize::new(0),
    });
    let mut config = AgentConfig::new("agent-a").with_workspace(&root, vec![]);
    config.recent_result_images = recent_result_images;
    config.reads_images = reads_images;
    let agent = AgentBuilder::new()
        .config(config)
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(ToolDispatcher::allow_all([tool as Arc<dyn Tool>]))
        .build()
        .expect("agent");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Look twice", None),
            event_tx,
        )
        .await
        .expect("turn completes");

    // The stored record names each image by its saved copy, with its kind
    // and size.
    let calls = storage
        .list_tool_calls_by_turn(outbound.turn_id)
        .await
        .expect("tool calls");
    let stored: serde_json::Value =
        serde_json::from_str(calls[0].result.as_deref().expect("result")).expect("JSON");
    assert_eq!(
        stored["images"],
        json!([{
            "path": directory.join("shot-0.png").to_string_lossy(),
            "media_type": "image/png",
            "width": 1000,
            "height": 750,
        }])
    );
    drop(workspace);
    (provider.requests(), directory)
}

fn carried(request: &CompletionRequest) -> Vec<(String, bool)> {
    request
        .messages
        .iter()
        .flat_map(ChatMessage::result_images)
        .map(|image| (image.path.clone(), image.data.is_some()))
        .collect()
}

/// A tool's images reach the model with its result; on each later request
/// only the most recent are carried as images, the older read as the text
/// naming where each is saved.
#[tokio::test(flavor = "multi_thread")]
async fn only_the_most_recent_tool_result_images_reach_the_model() {
    let (requests, directory) = screenshot_turn(1, true).await;
    let shot = |n: u8| {
        directory
            .join(format!("shot-{n}.png"))
            .to_string_lossy()
            .into_owned()
    };
    assert_eq!(requests.len(), 3);
    assert!(carried(&requests[0]).is_empty());
    assert_eq!(carried(&requests[1]), [(shot(0), true)]);
    assert_eq!(carried(&requests[2]), [(shot(0), false), (shot(1), true)]);
    // The text of each result still names where its image is saved.
    let results = rendered(&requests[2]);
    assert!(results.iter().any(|text| text.contains("shot-0.png")));
    assert!(!results.iter().any(|text| text.contains(NOT_SHOWN)));
}

/// Calls made at once can return more images between them than a request
/// carries. The result whose image is left out has more to it than its tool
/// returned, whatever that said of the image; the one whose image is there is
/// as it was returned. No test judges the added words: how a model takes them
/// is seen only by asking one.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_whose_image_is_left_out_of_its_round_says_so() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let workspace = tempfile::tempdir().expect("workspace");
    let root = workspace.path().canonicalize().expect("workspace path");
    let directory = root.join(swage_tool::context::TOOL_OUTPUT_ROOT);
    std::fs::create_dir_all(&directory).expect("tool output");
    let call = |id: &str| StreamChunk::ToolUse {
        call_id: id.into(),
        name: "screenshot".into(),
        arguments: json!({}),
    };
    let done = |reason| StreamChunk::Done {
        finish_reason: Some(reason),
    };
    let provider = Arc::new(StreamingProvider::new(vec![
        vec![call("call-1"), call("call-2"), done(FinishReason::ToolUse)],
        vec![
            StreamChunk::Delta {
                content: "Seen.".into(),
            },
            done(FinishReason::Stop),
        ],
    ]));
    let mut config = AgentConfig::new("agent-a").with_workspace(&root, vec![]);
    config.recent_result_images = 1;
    let agent = AgentBuilder::new()
        .config(config)
        .provider(provider.clone())
        .storage(storage.clone())
        .tool_dispatcher(ToolDispatcher::allow_all([Arc::new(ScreenshotTool {
            directory,
            calls: AtomicUsize::new(0),
        }) as Arc<dyn Tool>]))
        .build()
        .expect("agent");
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outbound = agent
        .process_turn_streaming(
            test_request(topic.id, session.id, thread.id, "Look twice", None),
            event_tx,
        )
        .await
        .expect("turn completes");

    let request = &provider.requests()[1];
    let sent: Vec<_> = carried(request).iter().map(|(_, sent)| *sent).collect();
    assert_eq!(sent, [false, true]);
    let returned: Vec<_> = storage
        .list_tool_calls_by_turn(outbound.turn_id)
        .await
        .expect("tool calls")
        .into_iter()
        .map(|call| call.result.expect("result"))
        .collect();
    let given: Vec<_> = request
        .messages
        .iter()
        .filter_map(ChatMessage::tool_replay)
        .flatten()
        .filter_map(|part| match part {
            swage_core::ToolReplayPart::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!((returned.len(), given.len()), (2, 2));
    let added = given[0].strip_prefix(returned[0].as_str());
    assert!(added.is_some_and(|added| !added.is_empty()), "{}", given[0]);
    assert_eq!(given[1], returned[1]);
}

const NOT_SHOWN: &str = swage_tool::result_images::IMAGES_NOT_SHOWN_FIELD;

/// Each message of `request` as its text.
fn rendered(request: &CompletionRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .map(swage_core::render_message_for_model_context)
        .collect()
}

/// A turn that carries no tool-result images sends each result as its
/// text: one configured to carry none, and one on a model that reads none,
/// whatever count it is configured to carry. Each result says its image was
/// not shown.
#[tokio::test(flavor = "multi_thread")]
async fn a_turn_carrying_no_result_images_sends_tool_results_as_text() {
    for (recent, reads_images) in [(0, true), (1, false)] {
        let (requests, _) = screenshot_turn(recent, reads_images).await;
        for request in &requests {
            assert!(carried(request).iter().all(|(_, carried)| !carried));
        }
        assert_eq!(carried(&requests[2]).len(), 2);
        let told = rendered(&requests[2])
            .iter()
            .filter(|text| text.contains(NOT_SHOWN))
            .count();
        assert_eq!(told, 2);
    }
}

/// An agent whose reply calls a tool that waits a second for the person's
/// yes and then ends the turn, and whose later replies are `after`.
fn agent_asking_before_its_tool(
    storage: Arc<SqliteStorage>,
    after: Vec<Vec<StreamChunk>>,
    registrar: swage_agent::approval::ApprovalChannelRegistrar,
) -> swage_agent::Agent {
    use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};

    let mut replies = vec![vec![
        StreamChunk::Delta {
            content: "Checking first.".into(),
        },
        StreamChunk::ToolUse {
            call_id: "call-asked-about".into(),
            name: "truncated_metadata".into(),
            arguments: json!({}),
        },
        StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        },
    ]];
    replies.extend(after);
    let mut tools = swage_tool::registry::ToolRegistry::new();
    tools
        .register(Arc::new(TruncatedMetadataTool))
        .expect("tool");
    let dispatcher = ToolDispatcher::new(
        Arc::new(tools),
        PermissionConfig {
            allow: vec!["*".into()],
            require_approval: vec![RequireApprovalEntry {
                tool_name: "truncated_metadata".into(),
                timeout_secs: Some(1),
                timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
            }],
            ..PermissionConfig::default()
        },
        Arc::new(swage_tool::rate_limit::RateLimiter::new()),
        swage_tool::rate_limit::RateLimitConfig::default(),
        Arc::new(LeakDetector::default()),
        false,
    );
    AgentBuilder::new()
        .config(resolved_config("agent-a"))
        .provider(Arc::new(CompactionStreamingProvider::new(replies)))
        .storage(storage)
        .tool_dispatcher(dispatcher)
        .approval_registrar(registrar)
        .build()
        .expect("agent")
}

/// A turn whose approval nobody answers in time, under the policy that ends
/// the turn, its partial reply said before the call. With `refuse_reply`
/// the store rejects the reply.
async fn unanswered_approval_turn(
    refuse_reply: bool,
) -> (Arc<SqliteStorage>, Uuid, Uuid, Result<(), AgentError>) {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    if refuse_reply {
        storage
            .with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TRIGGER refuse_reply BEFORE INSERT ON messages
                     WHEN NEW.role = 'assistant'
                     BEGIN SELECT RAISE(FAIL, 'reply write failure'); END;",
                )?;
                Ok(())
            })
            .await
            .expect("trigger");
    }
    // Nobody answers: each question's channel is held open unanswered.
    let held = Arc::new(Mutex::new(Vec::new()));
    let agent = agent_asking_before_its_tool(
        storage.clone(),
        Vec::new(),
        Arc::new(move |_, sender| {
            held.lock().expect("held answers").push(sender);
            swage_agent::approval::ApprovalChannelRegistration::default()
        }),
    );
    let request = test_request(topic.id, session.id, thread.id, "Use the tool", None);
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    let outcome = agent
        .process_turn_streaming(request, event_tx)
        .await
        .map(|_| ());
    let turn_id = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("store read")
        .remove(0)
        .id;
    (storage, thread.id, turn_id, outcome)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_approval_ends_the_turn_with_its_reply_calls_and_thread() {
    let (storage, thread_id, turn_id, outcome) = unanswered_approval_turn(false).await;

    assert!(
        matches!(outcome, Err(AgentError::ApprovalTimedOut)),
        "{outcome:?}"
    );
    let turn = storage
        .get_turn(turn_id)
        .await
        .expect("store read")
        .expect("store read");
    assert_eq!(turn.state, TurnState::Interrupted);
    assert_eq!(turn.assistant_response.as_deref(), Some("Checking first."));
    assert!(
        turn.failure_message
            .as_deref()
            .is_some_and(|reason| reason.contains("approval timed out")),
        "{:?}",
        turn.failure_message
    );
    let calls = storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .expect("store read");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status.as_deref(), Some("expired"), "{calls:?}");
    let thread = ThreadStore::get(storage.as_ref(), thread_id)
        .await
        .expect("store read")
        .expect("store read");
    assert_eq!(thread.state, ThreadState::Idle);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unanswered_approval_whose_reply_cannot_be_kept_leaves_the_turn_open() {
    let (storage, thread_id, turn_id, outcome) = unanswered_approval_turn(true).await;

    assert!(
        matches!(outcome, Err(AgentError::ApprovalTimedOut)),
        "{outcome:?}"
    );
    let turn = storage
        .get_turn(turn_id)
        .await
        .expect("store read")
        .expect("store read");
    assert!(!turn.state.is_terminal(), "{:?}", turn.state);
    assert_eq!(turn.assistant_response, None);
    let calls = storage
        .list_tool_calls_by_turn(turn_id)
        .await
        .expect("store read");
    assert!(
        calls.iter().all(|call| call.status.is_none()),
        "the call's settlement is part of the ending: {calls:?}"
    );
    let thread = ThreadStore::get(storage.as_ref(), thread_id)
        .await
        .expect("store read")
        .expect("store read");
    assert_eq!(thread.state, ThreadState::Processing);
}

/// How a turn goes on when the wait for its question ends with the question
/// already allowed and nothing delivered: the yes is the session's where the
/// question was `left_to_the_session` first, and the turn's own otherwise.
/// Returns whether the call ran.
async fn turn_whose_wait_ends_with_its_question_allowed(left_to_the_session: bool) -> bool {
    use swage_storage::{ApprovalState, ApprovalStore, model::SessionQuestionDecision};

    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let (store, session_id) = (storage.clone(), session.id);
    let agent = agent_asking_before_its_tool(
        storage.clone(),
        vec![vec![
            StreamChunk::Delta {
                content: "Went on.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ]],
        Arc::new(move |id, sender| {
            let (store, sender) = (store.clone(), Mutex::new(Some(sender)));
            swage_agent::approval::ApprovalChannelRegistration::default().when_asked(move || {
                let store = store.clone();
                let sender = sender.lock().expect("sender").take();
                tokio::spawn(async move {
                    if left_to_the_session {
                        store
                            .leave_question_waiting(id, session_id)
                            .await
                            .expect("store write")
                            .expect("the question is still open");
                        let allow = SessionQuestionDecision::Allow {
                            alternative: None,
                            scope: swage_protocol::client::question::AnswerScope::Once,
                            remember: Vec::new(),
                            reason: None,
                        };
                        store
                            .decide_session_question(session_id, id, allow)
                            .await
                            .expect("store write");
                    } else {
                        assert!(
                            store
                                .update_approval_state(id, ApprovalState::Approved, None)
                                .await
                                .expect("store write")
                        );
                    }
                    drop(sender);
                });
            })
        }),
    );
    let request = test_request(topic.id, session.id, thread.id, "Use the tool", None);
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    agent
        .process_turn_streaming(request, event_tx)
        .await
        .expect("the turn goes on");

    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("store read")
        .remove(0);
    assert_eq!(turn.state, TurnState::Completed);
    let calls = storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .expect("store read");
    assert_eq!(calls.len(), 1);
    calls[0].status.as_deref() == Some("success")
}

/// The person can answer in the moment between their question being left to
/// the conversation and the turn hearing of it. The conversation has that
/// answer, so the turn goes on without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_question_left_and_answered_before_its_turn_hears_is_the_sessions() {
    assert!(!turn_whose_wait_ends_with_its_question_allowed(true).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_yes_whose_delivery_is_lost_still_runs_the_call() {
    assert!(turn_whose_wait_ends_with_its_question_allowed(false).await);
}

/// A tool that finds out while it runs that it would change what holds
/// agents, and asks before it does.
struct LimitChangingTool;

#[async_trait]
impl Tool for LimitChangingTool {
    fn name(&self) -> &str {
        "limit_changing"
    }

    fn description(&self) -> &str {
        "Changes what an agent may do"
    }

    fn parameters(&self) -> serde_json::Value {
        json!({"type": "object"})
    }

    async fn execute(
        &self,
        params: serde_json::Value,
        ctx: &dyn swage_tool::context::ToolContext,
    ) -> Result<serde_json::Value, ToolError> {
        use swage_protocol::client::{question::QuestionSubject, resource::Resource};
        ctx.ask(swage_tool::question::ToolQuestion {
            subject: QuestionSubject::for_resource(&Resource::the_limits()),
            tool_name: self.name().into(),
            arguments: params,
            prompt: "Change what the agent may do?".into(),
            context: None,
            timeout_secs: None,
            timeout_policy: None,
            hook_name: None,
            under_way: None,
            gone: None,
        })
        .await?;
        Ok(json!("changed"))
    }
}

/// The tool learns what would change only after dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_limits_allows_a_running_tools_change_without_a_question() {
    let (storage, topic, session, thread) = setup_conversation("agent-a").await;
    let mut tools = swage_tool::registry::ToolRegistry::new();
    tools.register(Arc::new(LimitChangingTool)).expect("tool");
    let dispatcher = ToolDispatcher::new(
        Arc::new(tools),
        swage_tool::permission::PermissionConfig {
            allow: vec!["*".into()],
            ..Default::default()
        },
        Arc::new(swage_tool::rate_limit::RateLimiter::new()),
        swage_tool::rate_limit::RateLimitConfig::default(),
        Arc::new(LeakDetector::default()),
        false,
    );
    let mut config = resolved_config("agent-a");
    config.permission_preset = swage_protocol::client::permission::PermissionPreset::Unrestricted;
    let asked = Arc::new(AtomicUsize::new(0));
    let agent = AgentBuilder::new()
        .config(config)
        .provider(Arc::new(CompactionStreamingProvider::new(vec![
            vec![
                StreamChunk::ToolUse {
                    call_id: "call-changing-limits".into(),
                    name: "limit_changing".into(),
                    arguments: json!({}),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Done.".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
        ])))
        .storage(storage.clone())
        .tool_dispatcher(dispatcher)
        .approval_registrar(Arc::new({
            let asked = Arc::clone(&asked);
            move |_, sender| {
                asked.fetch_add(1, Ordering::SeqCst);
                sender
                    .send(swage_agent::approval::ApprovalDecision {
                        alternative: None,
                        decision: swage_agent::approval::ApprovalDecisionValue::Approved,
                        reason: None,
                        scope: swage_agent::approval::AnswerScope::Once,
                    })
                    .expect("the turn waits for the answer");
                swage_agent::approval::ApprovalChannelRegistration::default()
            }
        }))
        .build()
        .expect("agent");
    let request = test_request(topic.id, session.id, thread.id, "Change it", None);
    let (event_tx, _event_rx) = mpsc::unbounded_channel();
    agent
        .process_turn_streaming(request, event_tx)
        .await
        .expect("the turn goes on");

    assert_eq!(asked.load(Ordering::SeqCst), 0);
    let turn = storage
        .list_turns_by_thread(thread.id)
        .await
        .expect("store read")
        .remove(0);
    let calls = storage
        .list_tool_calls_by_turn(turn.id)
        .await
        .expect("store read");
    assert_eq!(calls[0].status.as_deref(), Some("success"), "{calls:?}");
}

mod concurrent_calls {
    use super::*;
    use std::time::Duration;
    use swage_tool::session_policy::CallEffect;
    use tokio::sync::oneshot;

    struct Page {
        number: u64,
        release: oneshot::Sender<()>,
    }

    struct Fetch(&'static str, mpsc::UnboundedSender<Page>);

    #[async_trait]
    impl Tool for Fetch {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "Fetch a page."
        }
        fn parameters(&self) -> serde_json::Value {
            json!({"type":"object"})
        }
        fn fixed_effect(&self) -> CallEffect {
            CallEffect::Observe
        }

        fn requires_call_order(&self) -> bool {
            self.0 == "open_page"
        }

        async fn execute(
            &self,
            params: serde_json::Value,
            ctx: &dyn swage_tool::context::ToolContext,
        ) -> Result<serde_json::Value, ToolError> {
            let mut stop = ctx.call_stop().expect("stop handle").attend();
            let (release, released) = oneshot::channel();
            let number = params["page"].as_u64().expect("page number");
            self.1
                .send(Page { number, release })
                .expect("fetch observer");
            tokio::select! {
                result = released => result.expect("page released"),
                _ = stop.raised() => return Ok(json!({"stopped": number})),
            }
            Ok(json!({"page":number}))
        }
    }

    struct LabelResults;

    #[async_trait]
    impl swage_tool::dispatch::ToolCallHook for LabelResults {
        fn may_rewrite(&self, _: Option<&str>, _: &str) -> bool {
            false
        }

        async fn before_dispatch(
            &self,
            _: &str,
            params: serde_json::Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> swage_tool::dispatch::CallHookDecision {
            swage_tool::dispatch::CallHookDecision::Continue(params)
        }

        async fn after_dispatch(
            &self,
            _: &str,
            mut output: swage_tool::output::ToolOutput,
            ctx: &dyn swage_tool::context::ToolContext,
            _: Option<&dyn swage_tool::dispatch::ToolExecutionStrategy>,
        ) -> swage_tool::output::ToolOutput {
            output.result["source"] = json!(ctx.call_id());
            output
        }
    }

    fn fetch(number: u64) -> StreamChunk {
        StreamChunk::ToolUse {
            call_id: format!("page-{number}"),
            name: "fetch".into(),
            arguments: json!({"page":number}),
        }
    }

    fn change() -> StreamChunk {
        StreamChunk::ToolUse {
            call_id: "change".into(),
            name: "counting".into(),
            arguments: json!({}),
        }
    }

    async fn next_page(pages: &mut mpsc::UnboundedReceiver<Page>) -> Page {
        tokio::time::timeout(Duration::from_secs(5), pages.recv())
            .await
            .expect("a page fetch was blocked by another call")
            .expect("turn ended without fetching")
    }

    async fn ended(events: &mut mpsc::UnboundedReceiver<AgentEvent>) -> String {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let AgentEvent::ToolEnd { call_id, .. } =
                    events.recv().await.expect("turn ended without a result")
                {
                    return call_id;
                }
            }
        })
        .await
        .expect("tool did not settle")
    }

    fn ahead(earlier: &[&str], chunk: StreamChunk) -> StreamChunk {
        let StreamChunk::ToolUse {
            call_id,
            name,
            arguments,
        } = chunk
        else {
            unreachable!()
        };
        StreamChunk::ToolUseAt {
            index: earlier.len() as u64,
            earlier: earlier
                .iter()
                .enumerate()
                .map(|(i, name)| (i as u64, (*name).into()))
                .collect(),
            call: swage_core::ToolCall {
                call_id,
                name,
                arguments,
            },
        }
    }

    /// The first call never finishes. Keep the HTTP reply open for the
    /// second fetch if the first name reveals it can safely go ahead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_late_tool_name_can_release_a_search_before_the_reply_is_cut_short() {
        use swage_provider::{
            ProviderConfig, openai::OpenAiProvider, responses::ResponsesProvider,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        for (responses, first) in [
            (false, "fetch"),
            (true, "fetch"),
            (false, "counting"),
            (true, "counting"),
            (false, "open_page"),
            (true, "open_page"),
        ] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let (opened, mut pages) = mpsc::unbounded_channel();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let config = ProviderConfig::keyless(
                "test",
                format!("http://{}", listener.local_addr().unwrap()),
            );
            let provider: Arc<dyn LlmProvider> = if responses {
                Arc::new(ResponsesProvider::from_config(config))
            } else {
                Arc::new(OpenAiProvider::from_config(config))
            };
            let agent = AgentBuilder::new()
                .config(resolved_config("agent-a"))
                .provider(provider)
                .storage(storage.clone())
                .tool_dispatcher(ToolDispatcher::allow_all([
                    Arc::new(Fetch("open_page", opened.clone())) as Arc<dyn Tool>,
                    Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>,
                    Arc::new(CountingTool::new()),
                ]))
                .build()
                .unwrap();
            let (tx, mut events) = mpsc::unbounded_channel();
            let request = test_request(topic.id, session.id, thread.id, "Fetch pages", None);
            let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
            let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            // Wait for the request and keep the socket until the turn ends.
            socket.read_u8().await.unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
            let (frames, end) = if responses {
                (
                    [
                        json!({"type":"response.function_call_arguments.delta","output_index":3,"item_id":"a","delta":"{"}),
                        json!({"type":"response.output_item.done","output_index":4,"item":{"type":"function_call","id":"b","call_id":"second","name":"fetch","arguments":"{\"page\":2}"}}),
                        json!({"type":"response.output_item.added","item":{"type":"function_call","id":"a","call_id":"first","name":first}}),
                    ],
                    json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}),
                )
            } else {
                (
                    [
                        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"first","function":{"arguments":"{"}}]}}]}),
                        json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"second","function":{"name":"fetch","arguments":"{\"page\":2}"}}]}}]}),
                        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":first}}]}}]}),
                    ],
                    json!({"choices":[{"delta":{},"finish_reason":"length"}]}),
                )
            };
            for frame in frames {
                socket
                    .write_all(format!("data: {frame}\n\n").as_bytes())
                    .await
                    .unwrap();
            }
            if first == "fetch" {
                let page = next_page(&mut pages).await;
                assert_eq!(page.number, 2);
                page.release.send(()).unwrap();
                assert_eq!(ended(&mut events).await, "second");
            }
            socket
                .write_all(format!("data: {end}\n\n").as_bytes())
                .await
                .unwrap();
            socket.shutdown().await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), turn)
                .await
                .expect("a fetch ran past an unfinished change")
                .unwrap()
                .unwrap();
            assert_eq!(result.incomplete_reason.as_deref(), Some("length"));
            let calls = storage
                .list_tool_calls_by_turn(result.turn_id)
                .await
                .unwrap();
            if first == "fetch" {
                assert_eq!(calls.len(), 1);
                assert_eq!(calls[0].call_id, "second");
                assert_eq!(calls[0].status.as_deref(), Some("success"));
            } else {
                assert!(calls.is_empty(), "{calls:?}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_later_fetch_can_finish_while_the_first_is_still_being_written() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (opened, mut pages) = mpsc::unbounded_channel();
        let changes = Arc::new(CountingTool::new());
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(Arc::new(HeldOpenProvider {
                chunks: vec![
                    ahead(&["fetch"], fetch(2)),
                    ahead(&["fetch", "fetch"], change()),
                    ahead(&["fetch", "fetch", "counting"], fetch(3)),
                    ahead(&["fetch", "fetch", "counting", "fetch"], change()),
                ],
            }))
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>,
                changes.clone(),
            ]))
            .build()
            .unwrap();
        let (tx, mut events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Fetch pages", None);
        let stop = request.cancellation_token.clone();
        let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
        let page = next_page(&mut pages).await;
        assert_eq!(page.number, 2);
        page.release.send(()).unwrap();
        assert_eq!(ended(&mut events).await, "page-2");
        stop.cancel();
        assert!(matches!(turn.await.unwrap(), Err(AgentError::Cancelled)));
        let id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
        let calls = storage.list_tool_calls_by_turn(id).await.unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].call_id, "page-2");
        assert_eq!(changes.call_count(), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overlapping_fetches_with_one_provider_id_keep_their_own_results() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (opened, mut pages) = mpsc::unbounded_channel();
        let same = |page| StreamChunk::ToolUse {
            call_id: "same".into(),
            name: "fetch".into(),
            arguments: json!({"page":page}),
        };
        let provider = Arc::new(StreamingProvider::new(vec![
            vec![
                same(1),
                same(2),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Done".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
        ]));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(
                ToolDispatcher::allow_all([Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>])
                    .with_call_hook(Arc::new(LabelResults)),
            )
            .build()
            .unwrap();
        let (tx, mut events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Fetch pages", None);
        let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
        let mut waiting = vec![next_page(&mut pages).await, next_page(&mut pages).await];
        let mut starts = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let AgentEvent::ToolStart {
                call_id, arguments, ..
            } = event
            {
                starts.push((arguments["page"].as_u64().unwrap(), call_id));
            }
        }
        assert_eq!(starts.len(), 2);
        assert_ne!(starts[0].1, starts[1].1);
        // End in start order. Matching by the most recent start would swap results.
        for (page, id) in &starts {
            let index = waiting.iter().position(|p| p.number == *page).unwrap();
            waiting.remove(index).release.send(()).unwrap();
            assert_eq!(&ended(&mut events).await, id);
        }
        let result = turn.await.unwrap().unwrap();
        let recorded = storage
            .list_tool_calls_by_turn(result.turn_id)
            .await
            .unwrap();
        starts.sort_by_key(|(page, _)| *page);
        let ids = starts.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>();
        let requests = provider.requests();
        let messages = &requests[1].messages;
        assert_eq!(
            messages
                .iter()
                .flat_map(ChatMessage::raised_call_ids)
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(
            messages
                .iter()
                .flat_map(ChatMessage::answered_call_ids)
                .collect::<Vec<_>>(),
            ids
        );
        assert_eq!(recorded.len(), 2);
        for (i, (page, id)) in starts.iter().enumerate() {
            let expected = json!({"page":page,"source":id});
            assert_eq!(&recorded[i].call_id, id);
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(recorded[i].result.as_ref().unwrap())
                    .unwrap(),
                expected
            );
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(replayed_results(messages)[i]).unwrap(),
                expected
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pages_overlap_but_a_change_and_the_read_after_it_keep_their_places() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (opened, mut pages) = mpsc::unbounded_channel();
        let changes = Arc::new(CountingTool::new());
        let provider = Arc::new(StreamingProvider::new(vec![
            vec![
                ahead(&["fetch", "fetch"], fetch(3)),
                ahead(&["fetch", "fetch", "fetch", "counting"], fetch(4)),
                ahead(&["fetch", "fetch", "fetch"], change()),
                ahead(&["fetch"], fetch(2)),
                fetch(1),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Done".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
        ]));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(
                ToolDispatcher::allow_all([
                    Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>,
                    changes.clone(),
                ])
                .with_call_hook(Arc::new(LabelResults)),
            )
            .build()
            .unwrap();
        let (tx, mut events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Fetch pages", None);
        let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
        // All three must start before any can finish. Force the reverse
        // completion order and observe each settlement as it happens.
        let mut first = Vec::new();
        for _ in 0..3 {
            first.push(next_page(&mut pages).await);
        }
        first.sort_by_key(|page| page.number);
        for (n, page) in (1..=3).rev().zip(first.into_iter().rev()) {
            assert_eq!(page.number, n);
            assert_eq!(changes.call_count(), 0);
            page.release.send(()).unwrap();
            assert_eq!(ended(&mut events).await, format!("page-{n}"));
        }
        let last = next_page(&mut pages).await;
        assert_eq!(last.number, 4);
        assert_eq!(changes.call_count(), 1);
        last.release.send(()).unwrap();
        let result = turn.await.unwrap().unwrap();
        let recorded = storage
            .list_tool_calls_by_turn(result.turn_id)
            .await
            .unwrap();
        assert_eq!(
            recorded
                .iter()
                .map(|r| r.call_id.as_str())
                .collect::<Vec<_>>(),
            ["page-1", "page-2", "page-3", "change", "page-4"]
        );
        let requests = provider.requests();
        let results = replayed_results(&requests[1].messages)
            .into_iter()
            .map(|text| serde_json::from_str::<serde_json::Value>(text).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            results,
            [
                json!({"page":1,"source":"page-1"}),
                json!({"page":2,"source":"page-2"}),
                json!({"page":3,"source":"page-3"}),
                json!({"call":1,"source":"change"}),
                json!({"page":4,"source":"page-4"})
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_result_is_recorded_during_generation_and_stop_reaches_all_other_fetches() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (opened, mut pages) = mpsc::unbounded_channel();
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(Arc::new(HeldOpenProvider {
                chunks: vec![fetch(1), fetch(2), fetch(3), change()],
            }))
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>,
                Arc::new(CountingTool::new()),
            ]))
            .build()
            .unwrap();
        let (tx, mut events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Fetch pages", None);
        let stop = request.cancellation_token.clone();
        let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
        let first = next_page(&mut pages).await;
        let _second = next_page(&mut pages).await;
        let _third = next_page(&mut pages).await;
        first.release.send(()).unwrap();
        assert_eq!(ended(&mut events).await, format!("page-{}", first.number));
        let id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
        let calls = storage.list_tool_calls_by_turn(id).await.unwrap();
        assert_eq!(calls.iter().filter(|c| c.status.is_some()).count(), 1);
        stop.cancel();
        assert!(matches!(turn.await.unwrap(), Err(AgentError::Cancelled)));
        let calls = storage.list_tool_calls_by_turn(id).await.unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(
            calls
                .iter()
                .filter(|r| r
                    .result
                    .as_deref()
                    .is_some_and(|text| text.contains("stopped")))
                .count(),
            2
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unfinished_reply_keeps_the_call_that_ran_once() {
        for terminal in [
            StreamChunk::Error {
                message: "connection closed".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Length),
            },
        ] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let changes = Arc::new(CountingTool::new());
            let provider = Arc::new(StreamingProvider::new(vec![vec![
                change(),
                terminal.clone(),
            ]]));
            let agent = AgentBuilder::new()
                .config(resolved_config("agent-a"))
                .provider(provider.clone())
                .storage(storage.clone())
                .tool_dispatcher(ToolDispatcher::allow_all(
                    [changes.clone() as Arc<dyn Tool>],
                ))
                .build()
                .unwrap();
            let (tx, _events) = mpsc::unbounded_channel();
            let request = test_request(topic.id, session.id, thread.id, "Make a change", None);
            let result = agent.process_turn_streaming(request, tx).await;
            if matches!(terminal, StreamChunk::Error { .. }) {
                assert!(matches!(result, Err(AgentError::ProviderFailed(_))));
            } else {
                assert_eq!(result.unwrap().incomplete_reason.as_deref(), Some("length"));
            }
            assert_eq!(provider.call_count(), 1);
            assert_eq!(changes.call_count(), 1);
            let id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
            let calls = storage.list_tool_calls_by_turn(id).await.unwrap();
            assert_eq!(calls.len(), 1);
            let replay: serde_json::Value =
                serde_json::from_str(calls[0].model_result.as_deref().unwrap()).unwrap();
            assert_eq!(replay["preview"], r#"{"call":1}"#);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_to_correct_the_answer_keeps_the_result_without_repeating_the_change() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let changes = Arc::new(CountingTool::new());
        let provider = Arc::new(StreamingProvider::new(vec![
            vec![
                change(),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Done".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
            vec![
                change(),
                StreamChunk::Delta {
                    content: r#"{"done":true}"#.into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
        ]));
        let schema = json!({"type":"object", "required":["done"]});
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a").with_output_schema(schema, 1))
            .provider(provider.clone())
            .storage(storage)
            .tool_dispatcher(ToolDispatcher::allow_all(
                [changes.clone() as Arc<dyn Tool>],
            ))
            .build()
            .unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Make a change", None);
        let result = agent.process_turn_streaming(request, tx).await.unwrap();
        assert_eq!(result.structured_output, Some(json!({"done":true})));
        assert_eq!(changes.call_count(), 1);
        let requests = provider.requests();
        assert_eq!(requests.len(), 3);
        for request in &requests[1..] {
            assert_eq!(replayed_results(&request.messages), [r#"{"call":1}"#]);
        }
    }

    fn dispatcher_requiring_approval(
        tools: swage_tool::registry::ToolRegistry,
        restricted: &str,
    ) -> ToolDispatcher {
        use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};

        ToolDispatcher::new(
            Arc::new(tools),
            PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![RequireApprovalEntry {
                    tool_name: restricted.into(),
                    timeout_secs: None,
                    timeout_policy: None,
                }],
                ..PermissionConfig::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        )
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_later_read_waits_for_a_page_to_open_even_when_opening_needs_approval() {
        use swage_agent::approval::{AnswerScope, ApprovalDecision, ApprovalDecisionValue};

        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (opened, mut pages) = mpsc::unbounded_channel();
        let mut tools = swage_tool::registry::ToolRegistry::new();
        tools
            .register(Arc::new(Fetch("open_page", opened.clone())))
            .unwrap();
        tools.register(Arc::new(Fetch("fetch", opened))).unwrap();
        let dispatcher = dispatcher_requiring_approval(tools, "open_page");
        let (register, mut questions) = mpsc::unbounded_channel();
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(Arc::new(HeldOpenProvider {
                chunks: vec![
                    StreamChunk::ToolUse {
                        call_id: "open".into(),
                        name: "open_page".into(),
                        arguments: json!({"page":1}),
                    },
                    fetch(2),
                ],
            }))
            .storage(storage.clone())
            .tool_dispatcher(dispatcher)
            .approval_registrar(Arc::new(move |_, sender| {
                register.send(sender).unwrap();
                Default::default()
            }))
            .build()
            .unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Open then read", None);
        let stop = request.cancellation_token.clone();
        let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
        let answer = tokio::time::timeout(Duration::from_secs(5), questions.recv())
            .await
            .unwrap()
            .unwrap();
        answer
            .send(ApprovalDecision {
                alternative: None,
                decision: ApprovalDecisionValue::Approved,
                scope: AnswerScope::Once,
                reason: None,
            })
            .unwrap();
        let open = next_page(&mut pages).await;
        assert_eq!(open.number, 1);
        let id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
        let calls = storage.list_tool_calls_by_turn(id).await.unwrap();
        assert_eq!(
            calls.len(),
            1,
            "the later read started before the page opened"
        );
        open.release.send(()).unwrap();
        let read = next_page(&mut pages).await;
        assert_eq!(read.number, 2);
        read.release.send(()).unwrap();
        stop.cancel();
        assert!(matches!(turn.await.unwrap(), Err(AgentError::Cancelled)));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_restricted_searches_ask_one_at_a_time_while_a_free_search_runs() {
        use swage_agent::approval::{AnswerScope, ApprovalDecision, ApprovalDecisionValue};
        for scope in [AnswerScope::Once, AnswerScope::Session] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let (opened, mut pages) = mpsc::unbounded_channel();
            let mut tools = swage_tool::registry::ToolRegistry::new();
            tools
                .register(Arc::new(Fetch("private_page", opened.clone())))
                .unwrap();
            tools.register(Arc::new(Fetch("fetch", opened))).unwrap();
            tools
                .set_call_route(swage_tool::registry::CallRoute {
                    definition: swage_core::ToolDefinition {
                        name: "indirect".into(),
                        description: String::new(),
                        input_schema: json!({"type":"object"}),
                    },
                    decode: |args| {
                        Ok(swage_protocol::client::conversation::ToolInvocation {
                            tool: "private_page".into(),
                            arguments: args.clone(),
                        })
                    },
                })
                .unwrap();
            let dispatcher = dispatcher_requiring_approval(tools, "private_page");
            let restricted = |n| StreamChunk::ToolUse {
                call_id: "private".into(),
                name: "indirect".into(),
                arguments: json!({"page":n}),
            };
            let (register, mut questions) = mpsc::unbounded_channel();
            let agent = AgentBuilder::new()
                .config(resolved_config("agent-a"))
                .provider(Arc::new(HeldOpenProvider {
                    chunks: vec![restricted(1), restricted(2), fetch(3)],
                }))
                .storage(storage.clone())
                .tool_dispatcher(dispatcher)
                .approval_registrar(Arc::new(move |_, sender| {
                    register.send(sender).unwrap();
                    Default::default()
                }))
                .build()
                .unwrap();
            let (tx, mut events) = mpsc::unbounded_channel();
            let request = test_request(topic.id, session.id, thread.id, "Fetch pages", None);
            let stop = request.cancellation_token.clone();
            let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
            let answer = tokio::time::timeout(Duration::from_secs(5), questions.recv())
                .await
                .unwrap()
                .unwrap();
            let free = next_page(&mut pages).await;
            assert_eq!(free.number, 3);
            free.release.send(()).unwrap();
            assert_eq!(ended(&mut events).await, "page-3");
            assert!(questions.try_recv().is_err());
            answer
                .send(ApprovalDecision {
                    alternative: None,
                    decision: ApprovalDecisionValue::Approved,
                    scope,
                    reason: None,
                })
                .unwrap();
            let _second = if scope.is_once() {
                Some(
                    tokio::time::timeout(Duration::from_secs(5), questions.recv())
                        .await
                        .unwrap()
                        .unwrap(),
                )
            } else {
                None
            };
            let mut results = Vec::new();
            for _ in 0..if scope.is_once() { 1 } else { 2 } {
                let allowed = next_page(&mut pages).await;
                assert!(matches!(allowed.number, 1 | 2));
                allowed.release.send(()).unwrap();
                results.push((allowed.number, ended(&mut events).await));
            }
            assert!(questions.try_recv().is_err());
            stop.cancel();
            assert!(matches!(turn.await.unwrap(), Err(AgentError::Cancelled)));
            assert!(pages.try_recv().is_err());
            let id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
            let calls = storage.list_tool_calls_by_turn(id).await.unwrap();
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call.tool == "private_page")
                    .count(),
                2
            );
            let id_for = |args: &serde_json::Value| {
                calls
                    .iter()
                    .find(|call| {
                        serde_json::from_str::<serde_json::Value>(&call.arguments).unwrap() == *args
                    })
                    .unwrap()
                    .call_id
                    .as_str()
            };
            assert_ne!(id_for(&json!({"page":1})), id_for(&json!({"page":2})));
            for (page, id) in results {
                assert_eq!(id, id_for(&json!({"page":page})));
            }
            use swage_storage::ApprovalStore;
            let asked = storage.list_approvals().await.unwrap();
            assert_eq!(asked.len(), if scope.is_once() { 2 } else { 1 });
            for question in asked {
                assert_eq!(
                    question.tool_call_id(),
                    Some(id_for(question.tool_arguments.as_ref().unwrap()))
                );
            }
        }
    }

    /// A channel-driven provider so tests can step stream chunks precisely.
    struct ChannelProvider(Mutex<Vec<mpsc::UnboundedReceiver<StreamChunk>>>);

    #[async_trait]
    impl LlmProvider for ChannelProvider {
        fn model_id(&self) -> &str {
            "channel-test"
        }
        async fn complete(
            &self,
            _: swage_core::CompletionRequest,
        ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
            unimplemented!()
        }
        async fn complete_with_tools(
            &self,
            _: swage_core::ToolCompletionRequest,
        ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
            unimplemented!()
        }
        fn stream(
            &self,
            _: swage_core::CompletionRequest,
        ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
            let mut rx = self.0.lock().expect("channel provider").remove(0);
            Box::pin(futures::stream::poll_fn(move |cx| rx.poll_recv(cx)))
        }
    }

    /// Item 1 repro: holding the SQLite connection lock while a call queues for
    /// it and the reply ends with dirty tokens must not hang the turn or store.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn holding_the_storage_lock_as_a_reply_ends_with_a_call_waiting_does_not_hang() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (r1_tx, r1_rx) = mpsc::unbounded_channel();
        let (r2_tx, r2_rx) = mpsc::unbounded_channel();
        let (opened, mut pages) = mpsc::unbounded_channel();
        let provider = Arc::new(ChannelProvider(Mutex::new(vec![r1_rx, r2_rx])));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider)
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>,
            ]))
            .build()
            .unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Fetch", None);
        let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });

        // First usage flushes immediately, arming the 500ms coalesce window so
        // the next usage sets `tokens_dirty = true` for the end-of-loop flush.
        r1_tx
            .send(StreamChunk::Usage(swage_core::TokenUsage::new(10, 1)))
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Hold SQLite's fair mutex on a blocking task.
        let (held_tx, held_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let lock_storage = storage.clone();
        let holder = tokio::spawn(async move {
            lock_storage
                .with_conn(move |_| {
                    let _ = held_tx.send(());
                    let _ = release_rx.recv();
                    Ok(())
                })
                .await
                .unwrap();
        });
        held_rx.await.unwrap();

        // Deliver a call (queues FIRST on SQLite's mutex in create_tool_call).
        r1_tx.send(fetch(1)).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Dirty tokens and close the reply (queues SECOND on SQLite's mutex in
        // update_reported_tokens).
        r1_tx
            .send(StreamChunk::Usage(swage_core::TokenUsage::new(0, 2)))
            .unwrap();
        r1_tx
            .send(StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Release the SQLite lock: both the call and the token flush must move on.
        release_tx.send(()).unwrap();
        holder.await.unwrap();

        let page = tokio::time::timeout(Duration::from_secs(3), pages.recv())
            .await
            .expect("turn hung waiting behind an undriven call on the storage lock")
            .expect("turn ended before running fetch");
        assert_eq!(page.number, 1);
        page.release.send(()).unwrap();

        r2_tx
            .send(StreamChunk::Delta {
                content: "Done".into(),
            })
            .unwrap();
        r2_tx
            .send(StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            })
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(3), turn)
            .await
            .expect("turn did not finish")
            .unwrap()
            .unwrap();
        assert_eq!(outcome.response, "Done");
    }

    /// Item 2 repro: on a provider error, refusal or anomaly, already-started
    /// calls finish and stay kept, while queued changes neither start nor ask.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_refused_or_anomalous_reply_starts_no_queued_changes() {
        for terminal in [
            StreamChunk::Error {
                message: "stream dropped".into(),
            },
            StreamChunk::ProviderAnomaly {
                message: "cut off".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Refusal),
            },
        ] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let (r1_tx, r1_rx) = mpsc::unbounded_channel();
            let (opened, mut pages) = mpsc::unbounded_channel();
            let changes = Arc::new(CountingTool::new());
            let mut tools = swage_tool::registry::ToolRegistry::new();
            tools.register(Arc::new(Fetch("fetch", opened))).unwrap();
            tools.register(changes.clone()).unwrap();
            let dispatcher = dispatcher_requiring_approval(tools, "counting");
            let (register, mut questions) = mpsc::unbounded_channel();
            let agent = AgentBuilder::new()
                .config(resolved_config("agent-a"))
                .provider(Arc::new(ChannelProvider(Mutex::new(vec![r1_rx]))))
                .storage(storage.clone())
                .tool_dispatcher(dispatcher)
                .approval_registrar(Arc::new(move |_, sender| {
                    let _ = register.send(sender);
                    Default::default()
                }))
                .build()
                .unwrap();
            let (tx, _events) = mpsc::unbounded_channel();
            let request = test_request(topic.id, session.id, thread.id, "Search then change", None);
            let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });

            r1_tx.send(fetch(1)).unwrap();
            let page = next_page(&mut pages).await;
            // Queue a change behind the running fetch, then fail the reply.
            r1_tx.send(change()).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;
            r1_tx.send(terminal.clone()).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;

            // Let the already-started fetch finish.
            page.release.send(()).unwrap();
            let outcome = tokio::time::timeout(Duration::from_secs(3), turn)
                .await
                .expect("failed reply hung waiting on a queued approval")
                .unwrap();
            assert!(outcome.is_err(), "{outcome:?}");
            assert!(
                questions.try_recv().is_err(),
                "queued change asked for approval after {terminal:?}"
            );
            assert_eq!(changes.call_count(), 0);
            let id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
            let calls = storage.list_tool_calls_by_turn(id).await.unwrap();
            assert_eq!(
                calls.len(),
                1,
                "only the started fetch should be recorded: {calls:?}"
            );
            assert_eq!(calls[0].call_id, "page-1");
            assert_eq!(calls[0].status.as_deref(), Some("success"));
        }
    }

    /// Releasing a running fetch in the exact poll that delivers a terminal
    /// error, refusal, anomaly or cut-off must still never launch an
    /// authorised queued change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queued_change_never_starts_when_fetch_finishes_in_same_poll_as_terminal_frame() {
        type SamePollItem = (StreamChunk, Option<tokio::sync::oneshot::Sender<()>>);
        struct SamePollReleaseStream {
            rx: mpsc::UnboundedReceiver<SamePollItem>,
        }
        impl futures::Stream for SamePollReleaseStream {
            type Item = StreamChunk;
            fn poll_next(
                mut self: std::pin::Pin<&mut Self>,
                cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<Option<Self::Item>> {
                match self.rx.poll_recv(cx) {
                    std::task::Poll::Ready(Some((chunk, release))) => {
                        if let Some(release) = release {
                            let _ = release.send(());
                        }
                        std::task::Poll::Ready(Some(chunk))
                    }
                    std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
                    std::task::Poll::Pending => std::task::Poll::Pending,
                }
            }
        }
        struct SamePollProvider(Mutex<Option<mpsc::UnboundedReceiver<SamePollItem>>>);
        #[async_trait]
        impl LlmProvider for SamePollProvider {
            fn model_id(&self) -> &str {
                "test-model"
            }
            async fn complete(
                &self,
                _: swage_core::CompletionRequest,
            ) -> Result<swage_core::CompletionResponse, swage_core::ProviderError> {
                unreachable!()
            }
            async fn complete_with_tools(
                &self,
                _: swage_core::ToolCompletionRequest,
            ) -> Result<swage_core::ToolCompletionResponse, swage_core::ProviderError> {
                unreachable!()
            }
            fn stream(
                &self,
                _: swage_core::CompletionRequest,
            ) -> std::pin::Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
                let rx = self
                    .0
                    .lock()
                    .expect("same-poll provider")
                    .take()
                    .expect("single round receiver");
                Box::pin(SamePollReleaseStream { rx })
            }
        }

        for settled_before_terminal in [false, true] {
            for terminal in [
                StreamChunk::Error {
                    message: "stream dropped".into(),
                },
                StreamChunk::ProviderAnomaly {
                    message: "cut off".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Refusal),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Length),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ContentFilter),
                },
            ] {
                let (storage, topic, session, thread) = setup_conversation("agent-a").await;
                let (r1_tx, r1_rx) = mpsc::unbounded_channel();
                let (opened, mut pages) = mpsc::unbounded_channel();
                let changes = Arc::new(CountingTool::new());
                let dispatcher = ToolDispatcher::allow_all([
                    Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>,
                    changes.clone() as Arc<dyn Tool>,
                ]);
                let agent = AgentBuilder::new()
                    .config(resolved_config("agent-a"))
                    .provider(Arc::new(SamePollProvider(Mutex::new(Some(r1_rx)))))
                    .storage(storage.clone())
                    .tool_dispatcher(dispatcher)
                    .build()
                    .unwrap();
                let (tx, _events) = mpsc::unbounded_channel();
                let request =
                    test_request(topic.id, session.id, thread.id, "Search then change", None);
                let turn =
                    tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });

                r1_tx.send((fetch(1), None)).unwrap();
                let page = next_page(&mut pages).await;
                // Queue an authorised change behind the running fetch, then release
                // the fetch inside the very poll that delivers the terminal frame.
                r1_tx.send((change(), None)).unwrap();
                if settled_before_terminal {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                r1_tx.send((terminal.clone(), Some(page.release))).unwrap();

                let outcome = tokio::time::timeout(Duration::from_secs(3), turn)
                    .await
                    .expect("turn must settle")
                    .unwrap();
                match &terminal {
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::Length | FinishReason::ContentFilter),
                    } => assert!(outcome.unwrap().incomplete_reason.is_some(), "{terminal:?}"),
                    _ => assert!(outcome.is_err(), "{terminal:?} -> {outcome:?}"),
                }
                assert_eq!(
                    changes.call_count(),
                    0,
                    "queued authorised change ran after {terminal:?} (settled={settled_before_terminal})"
                );
                let id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
                let calls = storage.list_tool_calls_by_turn(id).await.unwrap();
                assert_eq!(
                    calls.len(),
                    1,
                    "only the started fetch should be recorded for {terminal:?}: {calls:?}"
                );
                assert_eq!(calls[0].call_id, "page-1");
            }
        }
    }

    /// Item 3a repro: with 0 unfinished, calls arriving at 2 then 1 must both
    /// run and keep their distinct provider positions in record and replay.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn out_of_order_calls_behind_an_unfinished_one_keep_distinct_positions() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (opened, mut pages) = mpsc::unbounded_channel();
        let make =
            |index: u64, earlier: Vec<(u64, String)>, id: &str, page: u64| StreamChunk::ToolUseAt {
                index,
                earlier,
                call: swage_core::ToolCall {
                    call_id: id.into(),
                    name: "fetch".into(),
                    arguments: json!({"page": page}),
                },
            };
        let provider = Arc::new(StreamingProvider::new(vec![
            vec![
                make(2, vec![(0, "fetch".into())], "at-2", 2),
                make(1, vec![(0, "fetch".into())], "at-1", 1),
                make(0, vec![], "at-0", 0),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ],
            vec![
                StreamChunk::Delta {
                    content: "Done".into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ],
        ]));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>,
            ]))
            .build()
            .unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Fetch three", None);
        let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
        for _ in 0..3 {
            let p = next_page(&mut pages).await;
            p.release.send(()).unwrap();
        }
        let result = turn.await.unwrap().unwrap();
        let recorded = storage
            .list_tool_calls_by_turn(result.turn_id)
            .await
            .unwrap();
        assert_eq!(
            recorded
                .iter()
                .map(|c| c.call_id.as_str())
                .collect::<Vec<_>>(),
            ["at-0", "at-1", "at-2"]
        );
        let requests = provider.requests();
        assert_eq!(
            requests[1]
                .messages
                .iter()
                .flat_map(ChatMessage::raised_call_ids)
                .collect::<Vec<_>>(),
            ["at-0", "at-1", "at-2"]
        );
    }

    /// Item 3b repro: accepting Stop (withdrawal cancelled before cancel_token)
    /// closes the queue so a queued change cannot start while Stop settles.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn accepting_stop_closes_the_queue_before_turn_cancellation() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (r1_tx, r1_rx) = mpsc::unbounded_channel();
        let (opened, mut pages) = mpsc::unbounded_channel();
        let changes = Arc::new(CountingTool::new());
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(Arc::new(ChannelProvider(Mutex::new(vec![r1_rx]))))
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>,
                changes.clone(),
            ]))
            .build()
            .unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let mut request = test_request(topic.id, session.id, thread.id, "Fetch then change", None);
        let withdrawal = tokio_util::sync::CancellationToken::new();
        let stop = request.cancellation_token.clone();
        request.provider_withdrawal = Some(withdrawal.clone());
        let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });

        r1_tx.send(fetch(1)).unwrap();
        let page = next_page(&mut pages).await;
        r1_tx.send(change()).unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Simulate turn/ownership.rs: withdrawal cancels before cancel_token.
        withdrawal.cancel();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // First fetch ends during Stop's recording window: queued change must NOT start.
        page.release.send(()).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            changes.call_count(),
            0,
            "queued change started after Stop was accepted"
        );

        stop.cancel();
        assert!(matches!(turn.await.unwrap(), Err(AgentError::Cancelled)));
        assert_eq!(changes.call_count(), 0);
    }

    /// Item 3b repro: an interrupting approval timeout must not let a sibling
    /// call open a second approval question before sibling calls stop.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupting_timeout_opens_no_second_question() {
        use swage_tool::permission::{PermissionConfig, RequireApprovalEntry};

        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (opened, _pages) = mpsc::unbounded_channel();
        let mut tools = swage_tool::registry::ToolRegistry::new();
        tools.register(Arc::new(Fetch("fetch", opened))).unwrap();
        let dispatcher = ToolDispatcher::new(
            Arc::new(tools),
            PermissionConfig {
                allow: vec!["*".into()],
                require_approval: vec![RequireApprovalEntry {
                    tool_name: "fetch".into(),
                    timeout_secs: Some(1),
                    timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
                }],
                ..PermissionConfig::default()
            },
            Arc::new(swage_tool::rate_limit::RateLimiter::new()),
            swage_tool::rate_limit::RateLimitConfig::default(),
            Arc::new(LeakDetector::default()),
            false,
        );
        let asked_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_ref = asked_count.clone();
        let held = Arc::new(Mutex::new(Vec::new()));
        let hold_ref = held.clone();
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(Arc::new(StreamingProvider::new(vec![vec![
                fetch(1),
                fetch(2),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ]])))
            .storage(storage.clone())
            .tool_dispatcher(dispatcher)
            .approval_registrar(Arc::new(move |_, sender| {
                count_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                hold_ref.lock().unwrap().push(sender);
                Default::default()
            }))
            .build()
            .unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Two gated fetches", None);
        let outcome = agent.process_turn_streaming(request, tx).await;
        assert!(
            matches!(outcome, Err(AgentError::ApprovalTimedOut)),
            "{outcome:?}"
        );
        assert_eq!(
            asked_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "second call opened a question after the first timed out"
        );
    }

    /// Item 3b repro (tool question timeout): when a tool's own question times
    /// out with Interrupt, the call unwinds (`stop_call`) before returning to
    /// the round; a sibling waiting on the question slot must not open another.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_interrupting_tool_question_timeout_opens_no_second_question() {
        struct SlowTimeoutAsk;

        #[async_trait]
        impl Tool for SlowTimeoutAsk {
            fn name(&self) -> &str {
                "slow_ask"
            }
            fn description(&self) -> &str {
                "Asks a question that times out, then takes a moment to unwind."
            }
            fn parameters(&self) -> serde_json::Value {
                json!({"type":"object"})
            }
            fn fixed_effect(&self) -> CallEffect {
                CallEffect::Observe
            }
            async fn execute(
                &self,
                params: serde_json::Value,
                ctx: &dyn swage_tool::context::ToolContext,
            ) -> Result<serde_json::Value, ToolError> {
                let mut stop = ctx.call_stop().expect("stop").attend();
                let _ = ctx
                    .ask(swage_tool::question::ToolQuestion {
                        subject: swage_protocol::client::question::QuestionSubject::ToolCall {
                            tool: format!("slow_ask_{}", params["n"]),
                            action: None,
                        },
                        tool_name: "slow_ask".into(),
                        arguments: params,
                        prompt: "Allow?".into(),
                        context: None,
                        timeout_secs: Some(1),
                        timeout_policy: Some(swage_core::ApprovalTimeoutPolicy::Interrupt),
                        hook_name: None,
                        under_way: None,
                        gone: None,
                    })
                    .await;
                // Take a brief moment to clean up after expiry, while the
                // sibling call is waiting on the turn's question slot.
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(80)) => {}
                    _ = stop.raised() => {
                        tokio::time::sleep(Duration::from_millis(80)).await;
                    }
                }
                Ok(json!("done"))
            }
        }

        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let asked_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_ref = asked_count.clone();
        let held = Arc::new(Mutex::new(Vec::new()));
        let hold_ref = held.clone();
        let call = |n| StreamChunk::ToolUse {
            call_id: format!("ask-{n}"),
            name: "slow_ask".into(),
            arguments: json!({"n": n}),
        };
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(Arc::new(StreamingProvider::new(vec![vec![
                call(1),
                call(2),
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::ToolUse),
                },
            ]])))
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(SlowTimeoutAsk) as Arc<dyn Tool>
            ]))
            .approval_registrar(Arc::new(move |_, sender| {
                count_ref.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                hold_ref.lock().unwrap().push(sender);
                Default::default()
            }))
            .build()
            .unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Two asks", None);
        let outcome = agent.process_turn_streaming(request, tx).await;
        assert!(
            matches!(outcome, Err(AgentError::ToolQuestionTimedOut { .. })),
            "{outcome:?}"
        );
        assert_eq!(
            asked_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "second call opened a question after the first timed out"
        );
    }

    /// Item 3c repro: interrupting a turn after a tool round's stream ended
    /// must keep that round's recorded text so replay and reload preserve it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stopping_after_stream_end_keeps_completed_round_text() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let (opened, mut pages) = mpsc::unbounded_channel();
        let provider = Arc::new(StreamingProvider::new(vec![vec![
            StreamChunk::Delta {
                content: "Checking page one.".into(),
            },
            fetch(1),
            StreamChunk::Done {
                finish_reason: Some(FinishReason::ToolUse),
            },
        ]]));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider)
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(Fetch("fetch", opened)) as Arc<dyn Tool>,
            ]))
            .build()
            .unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let request = test_request(topic.id, session.id, thread.id, "Check", None);
        let stop = request.cancellation_token.clone();
        let turn = tokio::spawn(async move { agent.process_turn_streaming(request, tx).await });
        let _page = next_page(&mut pages).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        stop.cancel();
        assert!(matches!(turn.await.unwrap(), Err(AgentError::Cancelled)));
        use swage_storage::ProviderRoundStore;
        let turn_id = storage.list_turns_by_thread(thread.id).await.unwrap()[0].id;
        let rounds = storage.list_provider_round_text(turn_id).await.unwrap();
        assert!(
            rounds
                .iter()
                .any(|r| r.round == 1 && r.text == "Checking page one."),
            "completed round text was lost on stop: {rounds:?}"
        );
    }
}

mod conversation_compaction {
    mod going_on;

    use super::*;
    use swage_agent::compaction::CompactionSummariser;
    use swage_agent::request_input::{Arrival, InputOffer, InputOrigin, RequestInputs};
    use swage_context::succession::SuccessionError;
    use swage_context::succession::compacting::CompactionWording;
    use swage_protocol::client::context::{CompactionRecord, SuccessionCall};
    use swage_protocol::plugin::isolate::TextRole;
    use swage_storage::{ContextSnapshotStore, ProviderRoundStore};

    #[derive(Default)]
    struct Notes(Mutex<Vec<String>>);

    #[async_trait]
    impl CompactionSummariser for Notes {
        async fn summarise(
            &self,
            request: CompletionRequest,
            _: &mut Vec<SuccessionCall>,
        ) -> Result<String, SuccessionError> {
            let body = swage_core::transcript_for_model_context(&request.messages);
            let mut requests = self.0.lock().expect("summary requests");
            requests.push(body);
            Ok(format!("Progress {}", requests.len()))
        }
    }

    #[derive(Default)]
    struct Correction {
        origin: Option<InputOrigin>,
        after_round: usize,
        text: Option<&'static str>,
        polled: AtomicUsize,
        offers: Mutex<Vec<InputOffer>>,
    }

    #[async_trait]
    impl RequestInputs for Correction {
        async fn pending(
            &self,
            _: &TurnExecutionContext,
            round: usize,
            _: &[ChatMessage],
        ) -> Result<Vec<Arrival>, AgentError> {
            if round <= self.after_round || self.polled.fetch_add(1, Ordering::SeqCst) > 0 {
                return Ok(vec![]);
            }
            Ok(vec![Arrival::new(
                self.origin.clone().unwrap_or_else(|| InputOrigin::Person {
                    queued_id: Uuid::new_v4(),
                }),
                chrono::Utc::now(),
                vec![swage_core::ContentPart::Text {
                    text: self.text.unwrap_or("Use violet.").into(),
                }],
            )])
        }
        async fn offered(&self, offers: Vec<InputOffer>) -> Result<(), AgentError> {
            self.offers.lock().expect("input offers").extend(offers);
            Ok(())
        }
    }

    fn done() -> Vec<StreamChunk> {
        vec![
            StreamChunk::Delta {
                content: "Finished.".into(),
            },
            StreamChunk::Done {
                finish_reason: Some(FinishReason::Stop),
            },
        ]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_a_known_window_can_rule_out_the_current_request() {
        let message = " sample".repeat(34_000);
        for window in [None, Some(32_768)] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let provider = Arc::new(StreamingProvider::new(vec![done()]));
            let mut config = resolved_config("agent-a");
            config.context_window = window;
            let agent = AgentBuilder::new()
                .config(config)
                .provider(provider.clone())
                .storage(storage)
                .build()
                .unwrap();
            let result = agent
                .process_turn_streaming(
                    test_request(topic.id, session.id, thread.id, &message, None),
                    mpsc::unbounded_channel().0,
                )
                .await;
            if window.is_some() {
                assert!(matches!(result, Err(AgentError::ContextTooLong)));
                assert!(provider.requests().is_empty());
            } else {
                assert_eq!(result.unwrap().response, "Finished.");
                let sent = provider.requests();
                assert_eq!(sent.len(), 1);
                assert_eq!(sent[0].messages[0].text_content(), message);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_length_refusal_compacts_once_without_receiving_the_correction_twice() {
        for refused_again in [false, true] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let refusal = || {
                vec![StreamChunk::Error {
                    message: "maximum context length exceeded".into(),
                }]
            };
            let provider = Arc::new(StreamingProvider::new(vec![
                refusal(),
                if refused_again { refusal() } else { done() },
            ]));
            let correction = Arc::new(Correction::default());
            let notes = Arc::new(Notes::default());
            let agent = AgentBuilder::new()
                .config(resolved_config("agent-a"))
                .provider(provider.clone())
                .storage(storage.clone())
                .request_inputs(correction.clone())
                .compaction_summariser(notes.clone())
                .build()
                .unwrap();
            let mut request = test_request(topic.id, session.id, thread.id, "Paint the room", None);
            request.assembled_context.insert(
                0,
                ChatMessage::new(
                    Role::User,
                    // Leave more history than the opening on the retry.
                    "First get a sample from the shop and check the lighting. ".repeat(50),
                ),
            );
            request.assembled_context.insert(
                1,
                ChatMessage::new(Role::Assistant, "The sample looks good."),
            );
            let result = agent
                .process_turn_streaming(request, mpsc::unbounded_channel().0)
                .await;
            if refused_again {
                assert!(matches!(result, Err(AgentError::ContextTooLong)));
            } else {
                assert_eq!(result.unwrap().response, "Finished.");
            }
            let sent = provider.requests();
            assert_eq!(sent.len(), 2);
            assert_eq!(correction.polled.load(Ordering::SeqCst), 1);
            assert_eq!(notes.0.lock().unwrap().len(), 1);
            let offers = correction.offers.lock().unwrap();
            assert_eq!(offers.len(), 2);
            for (request, offer) in sent.iter().zip(offers.iter()) {
                assert_eq!(
                    request.messages[offer.position].text_content(),
                    "Use violet."
                );
                assert_eq!(
                    request
                        .messages
                        .iter()
                        .filter(|m| m.text_content() == "Use violet.")
                        .count(),
                    1
                );
            }
            let retry = swage_core::transcript_for_model_context(&sent[1].messages);
            assert!(!retry.contains("sample from the shop"));
            assert!(retry.contains("Progress 1") && retry.contains("Paint the room"));
        }
    }

    fn counting_rounds(count: usize) -> Vec<Vec<StreamChunk>> {
        let mut steps = (1..=count)
            .map(|i| {
                vec![
                    StreamChunk::ToolUse {
                        call_id: format!("count-{i}"),
                        name: "counting".into(),
                        arguments: json!({}),
                    },
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::ToolUse),
                    },
                ]
            })
            .collect::<Vec<_>>();
        steps.push(done());
        steps
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_length_retry_keeps_the_request_and_the_platforms_follow_up_whole() {
        for correct_output in [false, true] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let mut config = resolved_config("agent-a");
            let mut rounds = if correct_output {
                config = config.with_output_schema(json!({"type": "object"}), 1);
                vec![done()]
            } else {
                let mut rounds = counting_rounds(1);
                // An empty answer after a tool call prompts a closing request.
                rounds[1] = vec![StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                }];
                rounds
            };
            rounds.push(vec![StreamChunk::Error {
                message: "maximum context length exceeded".into(),
            }]);
            rounds.push(vec![
                StreamChunk::Delta {
                    content: r#"{"count":1}"#.into(),
                },
                StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop),
                },
            ]);
            let provider = Arc::new(StreamingProvider::new(rounds));
            let agent = AgentBuilder::new()
                .config(config)
                .provider(provider.clone())
                .storage(storage)
                .tool_dispatcher(ToolDispatcher::allow_all([
                    Arc::new(CountingTool::new()) as Arc<dyn Tool>
                ]))
                .compaction_summariser(Arc::new(Notes::default()))
                .model_call_steps(Arc::new(ScriptedRequestStep {
                    given: Mutex::default(),
                    stop: None,
                    edit: |round, mut request| {
                        if round == 1 {
                            // A step may replace the original request entirely.
                            let original = request.messages.iter_mut().find(|message| {
                                matches!(message, swage_agent::StepMessage::Whole(m) if m.role == Role::User)
                            }).expect("the original request");
                            *original = swage_agent::StepMessage::Text {
                                role: TextRole::User,
                                content: "Count the deliveries.".into(),
                                delivered: false,
                                supplied_reasoning: None,
                            };
                        }
                        request
                    },
                }))
                .build()
                .unwrap();
            let mut request = test_request(topic.id, session.id, thread.id, "Count", None);
            request.assembled_context.insert(
                0,
                ChatMessage::new(Role::Assistant, "Previous deliveries. ".repeat(500)),
            );
            let result = agent
                .process_turn_streaming(request, mpsc::unbounded_channel().0)
                .await
                .unwrap();
            assert_eq!(result.response, r#"{"count":1}"#);
            let sent = provider.requests();
            let [.., refused, retry] = sent.as_slice() else {
                panic!("expected a retry")
            };
            let follow_up = refused.messages.last().unwrap();
            assert!(follow_up.is_delivered());
            assert_eq!(
                retry.messages.last().unwrap().text_content(),
                follow_up.text_content()
            );
            let text = swage_core::transcript_for_model_context(&retry.messages);
            assert_eq!(text.matches("Count the deliveries.").count(), 1);
            assert_eq!(text.matches(&follow_up.text_content()).count(), 1);
            assert!(!text.contains("Previous deliveries."));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_opening_leaves_short_rounds_alone_until_there_is_room_to_gain() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(counting_rounds(20)));
        let mut config = resolved_config("agent-a");
        config.context_window = Some(8192);
        config.compaction_threshold = swage_agent::CompactionThreshold::for_window(8192, None);
        let writer = Arc::new(Notes::default());
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(CountingTool::new()) as Arc<dyn Tool>
            ]))
            .compaction_summariser(writer.clone())
            .build()
            .unwrap();
        let mut request = test_request(topic.id, session.id, thread.id, "Count twenty times", None);
        // The opening alone exceeds the automatic threshold (5,243 tokens).
        request
            .assembled_context
            .insert(0, ChatMessage::new(Role::System, " rule".repeat(5400)));
        let reply = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        assert_eq!(reply.response, "Finished.");
        let sent = provider.requests();
        assert_eq!(sent.len(), 21);
        let early = swage_core::transcript_for_model_context(&sent[4].messages);
        for i in 1..=4 {
            assert!(early.contains(&format!("count-{i}")));
        }
        let calls = writer.0.lock().unwrap();
        assert!(
            calls.len() < 5,
            "{} writing requests in twenty rounds",
            calls.len()
        );
    }

    struct InvoiceReader {
        copies: bool,
        branch: bool,
        terms_before_receipt: usize,
    }

    #[async_trait]
    impl Tool for InvoiceReader {
        fn name(&self) -> &str {
            "invoice"
        }
        fn description(&self) -> &str {
            "Reads a numbered invoice."
        }
        fn parameters(&self) -> serde_json::Value {
            json!({
                "type": "object",
                "properties": {"number": {"type": "integer"}},
                "required": ["number"]
            })
        }
        async fn execute(
            &self,
            params: serde_json::Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> Result<serde_json::Value, ToolError> {
            let number = params["number"].as_u64().expect("an invoice number");
            let before = self.terms_before_receipt;
            if before > 0 {
                return Ok(json!({
                    "receipt": format!("{} invoice-{number:02}-paid", " clause".repeat(before)),
                    "terms": " clause".repeat(500 - before)
                }));
            }
            if self.copies {
                return Ok(json!({
                    "receipt": format!("invoice-{number:02}-paid"),
                    "copy": if number.is_multiple_of(3) { "copy delivered" } else { "copy outstanding" },
                    "terms": " clause".repeat(500)
                }));
            }
            // Keep the receipt in the preview stored for the next turn.
            let mut result = json!({
                "receipt": format!("invoice-{number:02}-paid"),
                "terms": " clause".repeat(500)
            });
            if self.branch {
                result["branch"] = json!(700 + number);
            }
            Ok(result)
        }
    }

    const RULE: &str = "Never edit previous deliveries.";
    const ONCE: &str = "Check previous deliveries for May.";
    const DECISION: &str = "We chose Leeds for previous deliveries because storage was free.";

    const INVOICE_RUN: usize = 36;

    const PAYMENTS: &str =
        "Done:\n- The assistant checked the invoice records and confirmed the following payments.";

    #[derive(Clone, Copy)]
    enum ReceiptList {
        Brief,
        Numbered {
            with_branch: bool,
            varied: bool,
        },
        Copies {
            status_first: bool,
        },
        Inline(&'static str),
        Points {
            single: fn(&str) -> String,
            joined: fn(&str) -> String,
        },
        Swapped {
            repeat_file: bool,
        },
        Varied,
    }

    impl ReceiptList {
        fn bulleted(joined: fn(&str) -> String) -> Self {
            Self::Points {
                single: str::to_owned,
                joined,
            }
        }
    }

    fn reported_invoice(receipt: &str, swap: bool, repeat_file: bool) -> &str {
        match (receipt, swap) {
            ("invoice-08-paid", true) => "Checked beta.csv for order-08 (invoice-09-paid).",
            ("invoice-09-paid", true) => "Verified alpha.csv for order-09 (invoice-08-paid).",
            ("invoice-08-paid", false) if repeat_file => {
                "Checked alpha.csv for order-08 receipt=invoice-08-paid.\nDetails:\n- alpha.csv"
            }
            ("invoice-09-paid", false) if repeat_file => {
                "Verified beta.csv for order-09 receipt=invoice-09-paid.\nDetails:\n- beta.csv"
            }
            ("invoice-08-paid", false) => "Checked alpha.csv for order-08 receipt=invoice-08-paid.",
            ("invoice-09-paid", false) => "Verified beta.csv for order-09 receipt=invoice-09-paid.",
            _ => receipt,
        }
    }

    // Carry through the receipts each portion actually shows. Even one
    // missing portion would leave the next request short of an invoice.
    struct Receipts {
        list: ReceiptList,
        wording: &'static CompactionWording,
        conversation: StreamingProvider,
        writing: Mutex<Vec<CompletionRequest>>,
    }

    #[async_trait]
    impl LlmProvider for Receipts {
        fn model_id(&self) -> &str {
            self.conversation.model_id()
        }

        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            self.conversation.stream(request)
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("summaries use plain completions")
        }

        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
            let source = swage_core::transcript_for_model_context(&request.messages);
            let size = TiktokenTokeniser::new(self.model_id()).count_messages(&request.messages);
            let size = size + request.max_tokens.unwrap_or_default() as usize;
            self.writing.lock().expect("invoice requests").push(request);
            if self
                .conversation
                .input_limit
                .is_some_and(|limit| size > limit)
            {
                return Err(ProviderError::InvalidRequest {
                    message: "maximum context length exceeded".into(),
                });
            }
            let mut receipts = Vec::new();
            for number in 1..=INVOICE_RUN {
                let receipt = format!("invoice-{number:02}-paid");
                receipts.extend(source.matches(&receipt).map(str::to_owned));
            }
            let description = match self.list {
                ReceiptList::Brief | ReceiptList::Numbered { .. } | ReceiptList::Copies { .. } => {
                    "Done:"
                }
                ReceiptList::Inline(description) => description,
                ReceiptList::Points { .. } | ReceiptList::Swapped { .. } => PAYMENTS,
                ReceiptList::Varied if receipts.len() > 1 => {
                    "Done: Here are the payments confirmed in the register."
                }
                ReceiptList::Varied
                    if (2..=INVOICE_RUN)
                        .step_by(2)
                        .any(|n| source.contains(&format!("invoice-{n:02}-paid"))) =>
                {
                    "Details: Payment was received for the delivery. The assistant checked the reference in the signed register."
                }
                ReceiptList::Varied => {
                    "Done: The assistant matched the invoice to the original delivery and confirmed that the payment had cleared."
                }
            };
            let mut notes = vec![description.to_owned()];
            if source.contains("A passing note.")
                || source.contains("elaborate replacement")
                || source.contains("Update #")
            {
                notes.push("An unnecessarily elaborate replacement for the note.".into());
            }
            if source.contains(RULE) {
                notes.insert(0, format!("Rules from the user: {RULE}\n"));
            } else if source.contains(ONCE) {
                notes.insert(0, format!("Details: The user asked once, “{ONCE}”\n"));
            } else if source.contains(DECISION) {
                notes.insert(0, format!("Decided: The user said, “{DECISION}”\n"));
            } else if source.contains("previous deliveries") {
                notes.push(
                    "the delivery records. The assistant had already checked the previous deliveries before the invoice review.".into(),
                );
            }
            let content = match self.list {
                ReceiptList::Brief if receipts.len() == 1 => {
                    format!(
                        "Done:\n- Checked {} against register. Payment confirmed.",
                        receipts[0]
                    )
                }
                ReceiptList::Numbered {
                    with_branch,
                    varied,
                } if !receipts.is_empty() => {
                    let points = receipts.iter().map(|receipt| {
                        let number = &receipt[8..10];
                        let branch = if with_branch { format!(" from branch 7{number}") } else { String::new() };
                        if receipts.len() == 1 {
                            let verb = if varied {
                                ["Checked", "Verified", "Reviewed"][number.parse::<usize>().expect("invoice number") % 3]
                            } else { "Checked" };
                            format!("{verb} invoice {number}{branch} against register. Payment confirmed with receipt {receipt}.")
                        } else {
                            format!("{number}{branch} {receipt}")
                        }
                    }).collect::<Vec<_>>();
                    format!("Done:\n- {}", points.join("\n- "))
                }
                ReceiptList::Copies { status_first } if !receipts.is_empty() => {
                    let mut points = Vec::new();
                    for receipt in &receipts {
                        let line = source
                            .lines()
                            .find(|line| line.contains(receipt))
                            .expect("receipt");
                        let delivered =
                            line.contains("copy delivered") || line.contains("already received");
                        let outstanding =
                            line.contains("copy outstanding") || line.contains("still needs");
                        assert_ne!(
                            delivered, outstanding,
                            "copy status supplied with {receipt}"
                        );
                        if receipts.len() > 1 {
                            let status = if delivered {
                                "copy delivered"
                            } else {
                                "copy outstanding"
                            };
                            points.push(format!("{receipt} {status}"));
                        } else {
                            let status = if delivered {
                                "The customer has already received the requested copy."
                            } else {
                                "The customer still needs a copy of the receipt."
                            };
                            points.push(if status_first {
                                let number = &receipt[8..10];
                                format!("{status} Invoice {number}, confirmed in the register with receipt {receipt}.")
                            } else {
                                format!("The assistant verified payment in the register for {receipt} {status}")
                            });
                        }
                    }
                    format!("Done:\n- {}", points.join("\n- "))
                }
                ReceiptList::Points { single, .. } if receipts.len() == 1 => {
                    format!("{description} {}", single(&receipts[0]))
                }
                ReceiptList::Points { joined, .. } if receipts.len() > 1 => {
                    let points = receipts.iter().map(|r| joined(r)).collect::<Vec<_>>();
                    format!("Done:\n- {}", points.join("\n- "))
                }
                ReceiptList::Swapped { repeat_file } if !receipts.is_empty() => {
                    // Swap both kinds of evidence in any joint reply spanning
                    // the ninth update. On replay there are no temporary notes.
                    let swap = self.conversation.call_count() <= INVOICE_RUN
                        && source.contains("invoice-08-paid")
                        && source.contains("invoice-09-paid");
                    let points = receipts
                        .iter()
                        .map(|r| reported_invoice(r, swap, repeat_file))
                        .collect::<Vec<_>>();
                    if receipts.len() == 1 {
                        format!("{description} {}", points[0])
                    } else {
                        format!("Done:\n- {}", points.join("\n- "))
                    }
                }
                _ => {
                    notes.extend(receipts);
                    notes.join(" ")
                }
            };
            Ok(CompletionResponse {
                content,
                usage: None,
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: None,
                upstream: None,
            })
        }
    }

    // The gateway returns failed completions in the step's answer together
    // with the calls it made. An embedder can also return the provider error.
    #[async_trait]
    impl CompactionSummariser for Receipts {
        async fn wording(&self) -> Result<&'static CompactionWording, String> {
            Ok(self.wording)
        }

        async fn summarise(
            &self,
            request: CompletionRequest,
            calls: &mut Vec<SuccessionCall>,
        ) -> Result<String, SuccessionError> {
            swage_context::succession::complete_summary(self, request, calls).await
        }
    }

    fn invoice_batch() -> Vec<StreamChunk> {
        let mut batch = (1..=18)
            .map(|number| StreamChunk::ToolUse {
                call_id: format!("read-{number}"),
                name: "invoice".into(),
                arguments: json!({"number":number}),
            })
            .collect::<Vec<_>>();
        batch.push(StreamChunk::Done {
            finish_reason: Some(FinishReason::ToolUse),
        });
        batch
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_part_of_a_batch_has_the_question_even_after_a_long_paste() {
        use swage_context::succession::compacting::{SINGLE_SUMMARY, SUMMARY_AND_ACCOUNT};
        use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
        const FIRST: &str = "Use the signed copies.";
        const LAST: &str = "Check all eighteen invoices. Preserve the exact terms of clause seven.";
        const ALSO: &str = "Include the June invoices as well.";
        // As long a question as can go whole with some of the work, however
        // long the writer's own instruction is.
        let instruction = swage_context::succession::wording::STRETCH_SUMMARY_INSTRUCTIONS;
        let whole = 2945 - TiktokenTokeniser::new("test-model").count_text(instruction);
        let close = whole - 15;
        for (window, items, corrected, wording, terms_before_receipt) in [
            (Some(4096), close, false, &SUMMARY_AND_ACCOUNT, 190),
            (Some(4096), close, false, &SUMMARY_AND_ACCOUNT, 189),
            (Some(4096), close, false, &SUMMARY_AND_ACCOUNT, 188),
            (None, close, false, &SUMMARY_AND_ACCOUNT, 190),
            (Some(32768), close, false, &SUMMARY_AND_ACCOUNT, 190),
            (Some(4096), close, false, &SINGLE_SUMMARY, 190),
            (Some(4096), whole, false, &SUMMARY_AND_ACCOUNT, 0),
            (Some(4096), 600, true, &SUMMARY_AND_ACCOUNT, 0),
            (Some(4096), 2100, true, &SUMMARY_AND_ACCOUNT, 0),
            (None, whole, true, &SUMMARY_AND_ACCOUNT, 0),
            (Some(32768), whole, false, &SUMMARY_AND_ACCOUNT, 0),
            (Some(4096), 2100, true, &SINGLE_SUMMARY, 0),
            (None, 2100, false, &SINGLE_SUMMARY, 0),
        ] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let provider = Arc::new(Receipts {
                list: ReceiptList::Inline("Details: Checked"),
                wording,
                conversation: StreamingProvider {
                    input_limit: Some(4096),
                    ..StreamingProvider::new(vec![invoice_batch(), done()])
                },
                writing: Mutex::default(),
            });
            let mut config = resolved_config("agent-a");
            config.context_window = window;
            config.compaction_threshold =
                swage_agent::CompactionThreshold::for_window(window.unwrap_or(32768), None);
            let builder = AgentBuilder::new()
                .config(config)
                .provider(provider.clone())
                .storage(storage)
                .compaction_summariser(provider.clone())
                .tool_dispatcher(ToolDispatcher::allow_all([Arc::new(InvoiceReader {
                    terms_before_receipt,
                    copies: false,
                    branch: false,
                })
                    as Arc<dyn Tool>]));
            let builder = if corrected {
                builder.request_inputs(Arc::new(Correction {
                    text: Some(ALSO),
                    ..Default::default()
                }))
            } else {
                builder
            };
            let agent = builder.build().unwrap();
            let task = format!("{FIRST}\n{}\n{LAST}", " item".repeat(items));
            agent
                .process_turn_streaming(
                    test_request(topic.id, session.id, thread.id, &task, None),
                    mpsc::unbounded_channel().0,
                )
                .await
                .unwrap();
            let codec = TiktokenTokeniser::new(provider.model_id());
            let mut parts = 0;
            let mut results = String::new();
            for request in provider.writing.lock().unwrap().iter() {
                let size =
                    codec.count_messages(&request.messages) + request.max_tokens.unwrap() as usize;
                if window == Some(4096) {
                    assert!(size <= 4096);
                }
                let body = request.messages.last().unwrap().text_content();
                if size <= 4096 && body.contains(" clause clause") {
                    parts += 1;
                    results.push_str(&body);
                    results.push('\n');
                    // Where the window has to be guessed, a little less of it
                    // is used and a question this long gives up its middle.
                    if items <= whole && window == Some(4096) {
                        assert!(body.contains(&task));
                    }
                    for fact in [FIRST, LAST].into_iter().chain(corrected.then_some(ALSO)) {
                        assert_eq!(
                            body.matches(fact).count(),
                            1,
                            "{window:?}, {items} items, portion {parts}: {fact}"
                        );
                    }
                }
            }
            assert!(parts > 1);
            let sent = provider.conversation.requests();
            let text = swage_core::transcript_for_model_context(&sent.last().unwrap().messages);
            assert_eq!(text.matches(&task).count(), 1);
            for number in 1..=18 {
                let receipt = format!("invoice-{number:02}-paid");
                assert_eq!(
                    results.matches(&receipt).count(),
                    1,
                    "writer lost {receipt} after {terms_before_receipt} clauses at {items} items, {window:?}"
                );
                assert_eq!(text.matches(&receipt).count(), 1);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_of_results_too_large_for_the_next_request_reaches_it_as_a_whole() {
        // Enforce the actual limit on every send, including the one retry.
        // A provider may also have less room than its advertised window.
        #[derive(Clone, Copy)]
        enum History {
            Empty,
            Stored(usize),
            User(&'static str),
            Temporary(usize),
            EarlierCut,
        }
        #[derive(Clone, Copy)]
        enum Note {
            Absent,
            Short,
            Long,
            Oversized,
        }
        use History::{EarlierCut, Empty, Stored, Temporary, User};
        use Note::{Absent, Long, Oversized, Short};
        const JUNE: &str = "Include the June invoices as well.";
        for ((window, limit, history, through_step, supplied), speaker, corrected) in [
            (Some(8192), 8192, User(RULE), false, Oversized),
            (None, 8192, User(ONCE), true, Oversized),
            (Some(32768), 4096, User(DECISION), false, Oversized),
            (Some(8192), 8192, User(RULE), true, Short),
            (Some(8192), 8192, Stored(1), false, Oversized),
            (None, 8192, Stored(1), true, Oversized),
            (Some(32768), 4096, Stored(1), false, Oversized),
            (Some(8192), 8192, Stored(1), false, Short),
            (Some(8192), 8192, Stored(1), true, Long),
            (None, 8192, Stored(1), true, Short),
            (Some(32768), 4096, Stored(1), false, Short),
            (Some(8192), 8192, EarlierCut, false, Absent),
            (None, 8192, EarlierCut, true, Absent),
            (Some(8192), 8192, Empty, false, Absent),
            (Some(8192), 8192, Temporary(100), true, Absent),
            (None, 8192, Empty, false, Absent),
            (None, 8192, Temporary(100), true, Absent),
            (None, 8192, Temporary(1), false, Absent),
            (None, 8192, Stored(100), true, Absent),
            (None, 8192, Stored(1), false, Absent),
            (Some(32768), 8192, Stored(100), true, Absent),
            (None, 4096, Empty, true, Absent),
            (Some(32768), 4096, Empty, false, Absent),
            (Some(32768), 4096, Stored(100), false, Absent),
            (Some(8192), 8192, Empty, false, Short),
            (None, 8192, Empty, true, Short),
            (Some(32768), 4096, Empty, false, Short),
            (Some(32768), 4096, Stored(100), false, Short),
        ]
        .into_iter()
        .flat_map(|case| {
            let speakers = if matches!(case.4, Absent) {
                &NOTE_SPEAKERS[..1]
            } else {
                &NOTE_SPEAKERS[..]
            };
            speakers.iter().flat_map(move |&speaker| {
                let amend =
                    matches!(case.2, Empty) || matches!((case.2, case.4), (Stored(1), Oversized));
                std::iter::once((case, speaker, false))
                    .chain(amend.then_some((case, speaker, true)))
            })
        }) {
            let stored = matches!(history, Stored(_) | User(_) | EarlierCut);
            let (role, original) = match history {
                User(text) => (Role::User, text),
                _ => (Role::Assistant, "I checked the previous deliveries."),
            };
            let note = !matches!(supplied, Absent);
            let long_note = matches!(supplied, Long | Oversized);
            let oversized = matches!(supplied, Oversized);
            let earlier = match history {
                EarlierCut => 100,
                User(_) => 1,
                Empty => 0,
                Stored(n) | Temporary(n) => n,
            };
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let batch = invoice_batch();
            let provider = Arc::new(Receipts {
                list: ReceiptList::Inline("Details: Checked"),
                wording: &swage_context::succession::compacting::SUMMARY_AND_ACCOUNT,
                conversation: StreamingProvider {
                    input_limit: Some(limit),
                    ..StreamingProvider::new(vec![batch, done(), done()])
                },
                writing: Mutex::default(),
            });
            let mut config = resolved_config("agent-a");
            config.context_window = window;
            config.compaction_threshold = if matches!(history, EarlierCut) {
                swage_agent::CompactionThreshold::TokenCount(400)
            } else {
                swage_agent::CompactionThreshold::for_window(window.unwrap_or(32768), None)
            };
            let builder = AgentBuilder::new()
                .config(config)
                .provider(provider.clone())
                .storage(storage.clone())
                .tool_dispatcher(ToolDispatcher::allow_all([Arc::new(InvoiceReader {
                    terms_before_receipt: 0,
                    copies: false,
                    branch: false,
                })
                    as Arc<dyn Tool>]));
            let correction = Arc::new(Correction {
                text: Some(JUNE),
                ..Default::default()
            });
            let builder = if corrected {
                builder.request_inputs(correction.clone())
            } else {
                builder
            };
            let builder = if note {
                builder.model_call_steps(Arc::new(SuppliesNote {
                    speaker,
                    before_request: None,
                    after_results: vec![1],
                    numbered: false,
                    padding: if oversized {
                        1700
                    } else if long_note {
                        20
                    } else {
                        0
                    },
                }))
            } else {
                builder
            };
            let agent = if through_step {
                builder.compaction_summariser(provider.clone())
            } else {
                builder
            }
            .build()
            .unwrap();
            let task = "Check all eighteen invoices.";
            let mut request = test_request(topic.id, session.id, thread.id, task, None);
            if earlier > 0 {
                let mut text = format!("{original} ").repeat(earlier);
                if matches!(supplied, Long) {
                    swage_storage::SecretStore::registered_secret_values(storage.as_ref())
                        .replace(vec!["hidden-value".into()]);
                    text.push_str("Key hidden-value.");
                }
                let mut message = ChatMessage::new(role, text.clone());
                if stored {
                    let row = storage
                        .append_message(swage_storage::fixtures::append_message(
                            thread.id, role, &text,
                        ))
                        .await
                        .unwrap();
                    message = message.with_record_id(row.id);
                }
                request.assembled_context.insert(0, message);
            }
            let (events, recorded) = mpsc::unbounded_channel();
            let result = agent.process_turn_streaming(request, events).await.unwrap();
            assert_eq!(result.response, "Finished.");
            assert_eq!(
                storage
                    .list_tool_calls_by_turn(result.turn_id)
                    .await
                    .unwrap()
                    .len(),
                18
            );
            let earlier_cut = matches!(history, EarlierCut);
            let history = storage.conversation_stretches(thread.id).await.unwrap();
            if earlier_cut {
                assert!(history[0].round < history[1].round);
                assert!(
                    history[1]
                        .account
                        .as_deref()
                        .unwrap()
                        .contains("invoice-18-paid")
                );
            }
            assert_eq!(history.len(), 1 + usize::from(stored));
            for stretch in &history {
                for text in std::iter::once(&stretch.summary).chain(&stretch.account) {
                    assert!(
                        !text.contains("passing note") && !text.contains("elaborate replacement")
                    );
                }
            }
            let sent = provider.conversation.requests();
            let refused = usize::from(window != Some(8192));
            assert_eq!(sent.len(), 2 + refused * (1 + usize::from(oversized)));
            let check_speaker = |text: &str| {
                let speaker = if role == Role::User {
                    "user"
                } else {
                    "assistant"
                };
                assert_eq!(text.matches(original).count(), 1);
                let (before, _) = text.split_once(original).unwrap();
                assert!(
                    before
                        .split_whitespace()
                        .next_back()
                        .unwrap()
                        .contains(speaker),
                    "{before}"
                );
            };
            if oversized {
                // The note alone needed a cut, before any tools could run.
                let first = swage_core::transcript_for_model_context(&sent[refused].messages);
                assert_eq!(first.matches(task).count(), 1);
                let (earlier, _) = first.split_once("elaborate replacement").unwrap();
                assert_eq!(first.matches("previous deliveries").count(), 1);
                check_speaker(earlier);
                assert!(
                    earlier.contains(task),
                    "the shortened note moved ahead of the request"
                );
                assert!(!first.contains("It says a little more."));
                assert!(history[0].round < history[1].round);
            }
            let last = &sent.last().unwrap().messages;
            let transcript = swage_core::transcript_for_model_context(last);
            assert_eq!(transcript.matches(task).count(), 1);
            let marker = if long_note {
                "elaborate replacement"
            } else {
                "A passing note."
            };
            let after_request = transcript.split_once(task).unwrap().1;
            if corrected {
                let offers = correction.offers.lock().unwrap();
                assert_eq!(offers.len(), 1 + refused * usize::from(oversized));
                for (request, offer) in sent.iter().zip(offers.iter()) {
                    assert_eq!(request.messages[offer.position].text_content(), JUNE);
                }
                assert_eq!(transcript.matches(JUNE).count(), 1);
                let after_correction = after_request.split_once(JUNE).unwrap().1;
                assert!(
                    after_correction.contains("invoice-01-paid"),
                    "work preceded the correction"
                );
                if note {
                    assert!(after_correction.contains(marker));
                }
            } else {
                let current = last
                    .iter()
                    .find(|m| m.text_content().starts_with(task))
                    .unwrap();
                assert!(
                    current.text_content()[task.len()..].contains(&history.last().unwrap().summary)
                );
            }
            assert!(!transcript.contains("hidden-value"));
            assert_eq!(transcript.matches(marker).count(), usize::from(note));
            if !long_note {
                assert!(!transcript.contains("elaborate replacement"));
            }

            {
                use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
                let codec = TiktokenTokeniser::new(provider.model_id());
                let requests = provider.writing.lock().unwrap();
                if role == Role::User {
                    // Inspect the evidence the account writer has to go on.
                    // Its judgement of what is a rule is a model trial.
                    let account = requests
                        .iter()
                        .find(|r| {
                            let body = r.messages[1].text_content();
                            body.contains(original) && body.contains("invoice-18-paid")
                        })
                        .expect("an account written from both stretches");
                    let material = account.messages[1].text_content();
                    check_speaker(&material);
                    assert!(
                        !material.contains(task)
                            && !material.contains("passing note")
                            && !material.contains("elaborate replacement")
                    );
                }
                let size = |request: &CompletionRequest| {
                    codec.count_messages(&request.messages) + request.max_tokens.unwrap() as usize
                };
                let mut parts = 0;
                for request in requests.iter() {
                    let size = size(request);
                    if let Some(window) = window {
                        assert!(size <= window as usize);
                    }
                    if size > limit {
                        continue;
                    }
                    let material = request.messages[1].text_content();
                    if material.contains(" clause") {
                        parts += 1;
                        assert_eq!(material.matches(task).count(), 1);
                        let after = material.split_once(task).unwrap().1;
                        assert!(after.split_once(" clause").unwrap().0.contains("tool"));
                    }
                }
                assert!(parts > 1, "the invoice results must span requests");
                let refused = requests
                    .iter()
                    .filter(|request| size(request) > limit)
                    .count();
                let calls = drain_events(recorded)
                    .into_iter()
                    .filter_map(|event| match event {
                        AgentEvent::CompactionApplied { record, .. } => Some(record.calls),
                        _ => None,
                    })
                    .flatten()
                    .collect::<Vec<_>>();
                assert_eq!(calls.len(), requests.len());
                assert_eq!(
                    calls.iter().filter(|c| c.failure_reason.is_some()).count(),
                    refused
                );
                if window == Some(8192) {
                    assert_eq!(refused, 0);
                }
            }
            assert!(!transcript.contains(" clause") && !transcript.contains("read-1"));
            if earlier > 0 {
                assert_eq!(transcript.matches("previous deliveries").count(), 1);
                assert!(
                    transcript
                        .split_once(task)
                        .unwrap()
                        .0
                        .contains("previous deliveries")
                );
            }
            if note {
                let (before, after) = transcript.split_once(marker).unwrap();
                assert!(before.contains(task), "note preceded the request");
                assert!(
                    after.contains("invoice-01-paid"),
                    "{speaker:?} note followed the invoices"
                );
                if earlier > 0 {
                    assert!(before.contains("previous deliveries"));
                    if earlier == 1 {
                        check_speaker(before);
                    }
                }
            }
            let check_receipts = |text: &str| {
                for number in 1..=18 {
                    let receipt = format!("invoice-{number:02}-paid");
                    assert_eq!(text.matches(&receipt).count(), 1, "{receipt}");
                }
            };
            check_receipts(&transcript);
            if stored || note {
                // On the next turn the complete record stands alone.
                let next = AgentBuilder::new()
                    .config(resolved_config("agent-a"))
                    .provider(provider.clone())
                    .storage(storage.clone())
                    .build()
                    .unwrap();
                next.process_turn_streaming(
                    test_request(topic.id, session.id, thread.id, "Which were paid?", None),
                    mpsc::unbounded_channel().0,
                )
                .await
                .unwrap();
                let sent = provider.conversation.requests();
                let resumed =
                    swage_core::transcript_for_model_context(&sent.last().unwrap().messages);
                assert_eq!(
                    resumed.matches("previous deliveries").count(),
                    usize::from(stored)
                );
                if role == Role::User {
                    assert_eq!(resumed.matches(original).count(), 1);
                }
                assert!(
                    !resumed.contains("passing note") && !resumed.contains("elaborate replacement")
                );
                assert!(!resumed.contains("hidden-value"));
                check_receipts(&resumed);
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn summaries_and_accounts_fit_the_selected_models_output_limit() {
        for (model, configured, limit) in [
            ("catalogue-limited", Some(500), 500),
            ("adapter-limited", None, 300),
        ] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let provider = Arc::new(CompactionStreamingProvider::new(counting_rounds(5)));
            let mut config = resolved_config("agent-a");
            config.model_id = Some(model.into());
            config.context_window = Some(10_000);
            config.max_tokens = configured;
            config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(4);
            let agent = AgentBuilder::new()
                .config(config)
                .provider(provider.clone())
                .storage(storage.clone())
                .tool_dispatcher(ToolDispatcher::allow_all([
                    Arc::new(CountingTool::new()) as Arc<dyn Tool>
                ]))
                .build()
                .unwrap();
            agent
                .process_turn_streaming(
                    test_request(topic.id, session.id, thread.id, "Count five times", None),
                    mpsc::unbounded_channel().0,
                )
                .await
                .unwrap();
            let history = storage.conversation_stretches(thread.id).await.unwrap();
            assert!(history.iter().any(|entry| entry.account.is_some()));
            let limits = provider
                .writing_limits
                .lock()
                .expect("summary output limits");
            assert!(
                limits
                    .iter()
                    .all(|n| n.is_some_and(|n| n > 0 && n <= limit)),
                "{model}: {limits:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_busy_turn_compacts_repeatedly_without_repeating_or_separating_calls() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let steps = counting_rounds(16);
        let provider = Arc::new(StreamingProvider::new(steps));
        let counting = Arc::new(CountingTool::new());
        let mut config = resolved_config("agent-a");
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(8);
        config.context_window = Some(4096);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                counting.clone() as Arc<dyn Tool>
            ]))
            .compaction_summariser(Arc::new(Notes::default()))
            .build()
            .unwrap();
        let result = agent
            .process_turn_streaming(
                test_request(topic.id, session.id, thread.id, "Count sixteen times", None),
                mpsc::unbounded_channel().0,
            )
            .await
            .unwrap();
        assert_eq!(result.response, "Finished.");
        assert_eq!(counting.call_count(), 16);
        let history = storage.conversation_stretches(thread.id).await.unwrap();
        assert!(history.len() >= 3);
        assert!(history[0].account.is_none());
        assert!(history[1..].iter().all(|s| s.account.is_some()));
        let calls = storage
            .list_tool_calls_by_turn(result.turn_id)
            .await
            .unwrap();
        let covered = history
            .iter()
            .flat_map(|s| s.covered.iter().copied())
            .collect::<Vec<_>>();
        assert_eq!(
            covered,
            calls
                .iter()
                .take(covered.len())
                .map(|call| call.id)
                .collect::<Vec<_>>()
        );
        let requests = provider.requests();
        assert_eq!(requests.len(), 17);
        for (index, request) in requests.iter().enumerate().skip(1) {
            assert!(request.messages.len() <= 8);
            assert!(
                request
                    .messages
                    .iter()
                    .any(|m| matches!(m.content().first(), Some(swage_core::ContentPart::Text { text }) if text == "Count sixteen times"))
            );
            let transcript = swage_core::transcript_for_model_context(&request.messages);
            assert!(
                transcript.contains(&format!("count-{index}")),
                "{transcript}"
            );
            for (pos, message) in request.messages.iter().enumerate() {
                if message.carries_tool_result() {
                    assert!(pos > 0 && request.messages[pos - 1].role() == Role::Assistant);
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn temporary_history_leaves_the_first_saved_stretch_for_tool_rounds() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let mut steps = counting_rounds(5);
        steps.push(done());
        let provider = Arc::new(StreamingProvider::new(steps));
        let writer = Arc::new(Notes::default());
        let mut config = resolved_config("agent-a");
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(4);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(CountingTool::new()) as Arc<dyn Tool>
            ]))
            .compaction_summariser(writer.clone())
            .build()
            .unwrap();
        let mut request = test_request(topic.id, session.id, thread.id, "Count five times", None);
        // History supplied by the caller has no corresponding message rows.
        for i in 1..=4 {
            request.assembled_context.insert(
                0,
                ChatMessage::new(
                    Role::Assistant,
                    format!("Temporary working notes for this turn, part {i}."),
                ),
            );
        }
        let response = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        assert_eq!(response.response, "Finished.");
        let history = storage.conversation_stretches(thread.id).await.unwrap();
        assert!(history.len() >= 2);
        assert_eq!(history[0].sequence, 1);
        assert!(history[0].account.is_none());
        assert_eq!(history[1].sequence, 2);
        assert!(history[1].account.is_some());
        let sent = provider.requests();
        for request in &sent {
            let body = swage_core::transcript_for_model_context(&request.messages);
            assert!(body.contains("Progress 1") && !body.contains("Temporary working notes"));
        }
        // The temporary material is available to this turn alone, including
        // when a later account is made from saved tool rounds.
        assert!(
            writer
                .0
                .lock()
                .unwrap()
                .iter()
                .skip(1)
                .all(|r| !r.contains("Progress 1"))
        );
        agent
            .process_turn_streaming(
                test_request(topic.id, session.id, thread.id, "What happened?", None),
                mpsc::unbounded_channel().0,
            )
            .await
            .unwrap();
        let requests = provider.requests();
        let next = swage_core::transcript_for_model_context(&requests.last().unwrap().messages);
        assert!(next.contains(history.last().unwrap().account.as_ref().unwrap()));
        assert!(!next.contains("Progress 1"));
    }

    struct ConversationReader;

    #[async_trait]
    impl Tool for ConversationReader {
        fn name(&self) -> &str {
            "conversation"
        }

        fn description(&self) -> &str {
            "Reads conversations."
        }

        fn parameters(&self) -> serde_json::Value {
            json!({ "type": "object", "properties": {} })
        }

        async fn execute(
            &self,
            _: serde_json::Value,
            _: &dyn swage_tool::context::ToolContext,
        ) -> Result<serde_json::Value, ToolError> {
            Ok(json!({}))
        }
    }

    struct Journal {
        requests: Mutex<Vec<String>>,
        fail_update: bool,
    }

    #[async_trait]
    impl CompactionSummariser for Journal {
        async fn summarise(
            &self,
            request: CompletionRequest,
            _: &mut Vec<SuccessionCall>,
        ) -> Result<String, SuccessionError> {
            let mut requests = self.requests.lock().expect("journal requests");
            requests.push(swage_core::transcript_for_model_context(&request.messages));
            let summary = match requests.len() {
                1 => Ok("No glue. Chose oak. Offcuts in bin 17."),
                2 => Ok("The legs were turned and are ready to fit."),
                3 => Ok("No glue. Chose oak. Fit legs next."),
                4 => Ok("All four legs are on the table. Still needs oil."),
                5 if self.fail_update => Err("account unavailable"),
                5 | 6 => Ok("No glue. Chose oak. Legs fitted. Oil next."),
                _ => panic!("rewrote a saved stretch"),
            };
            summary
                .map(str::to_owned)
                .map_err(|reason| SuccessionError::Summariser(reason.into()))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_account_uses_the_original_stretches_and_a_later_turn_reuses_it() {
        for fail_update in [false, true] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let writer = Arc::new(Journal {
                requests: Mutex::default(),
                fail_update,
            });
            let provider = Arc::new(StreamingProvider::new(vec![done(); 5]));
            for (index, task) in [
                "Do not use glue. We decided to use oak. Put the offcuts in bin 17.",
                "Turn the legs.",
                "Fit all four legs.",
                "What remains to do?",
                "Remind me of the rules.",
            ]
            .iter()
            .enumerate()
            {
                let mut config = resolved_config("agent-a");
                // Each log fits one writer request, so every update can
                // be traced back to its original stretch.
                config.context_window = Some(8192);
                config.compaction_threshold = swage_agent::CompactionThreshold::TokenCount(900);
                let mut agent = AgentBuilder::new()
                    .config(config)
                    .provider(provider.clone())
                    .storage(storage.clone())
                    .compaction_summariser(writer.clone());
                if index == 4 {
                    agent = agent
                        .tool_dispatcher(ToolDispatcher::allow_all([
                            Arc::new(ConversationReader) as Arc<dyn Tool>
                        ]));
                }
                let agent = agent.build().unwrap();
                storage
                    .append_message(swage_storage::fixtures::append_message(
                        thread.id,
                        Role::User,
                        *task,
                    ))
                    .await
                    .unwrap();
                let mut request = test_request(topic.id, session.id, thread.id, task, None);
                request.assembled_context = storage
                    .list_messages_by_thread(thread.id)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|m| ChatMessage::new(m.role, m.content).with_record_id(m.id))
                    .collect();
                agent
                    .process_turn_streaming(request, mpsc::unbounded_channel().0)
                    .await
                    .unwrap();
                if index < 3 {
                    storage
                        .append_message(swage_storage::fixtures::append_message(
                            thread.id,
                            Role::Assistant,
                            format!("workshop log {index} {}", " board".repeat(1100)),
                        ))
                        .await
                        .unwrap();
                }
                let history = storage.conversation_stretches(thread.id).await.unwrap();
                assert_eq!(history.len(), index.min(3));
                if index == 3 && fail_update {
                    assert!(history[2].account.is_none());
                    let fallback = swage_core::transcript_for_model_context(
                        &provider.requests()[index].messages,
                    );
                    assert!(
                        fallback.contains("Fit legs next") && fallback.contains("Still needs oil")
                    );
                }
            }
            let history = storage.conversation_stretches(thread.id).await.unwrap();
            assert!(history[0].account.is_none());
            assert!(history[0].summary.contains("bin 17"));
            assert!(history[1].account.is_some() && history[2].account.is_some());
            let sent = provider.requests();
            let last = swage_core::transcript_for_model_context(&sent[4].messages);
            assert!(last.contains("No glue. Chose oak.") && last.contains("Oil next."));
            assert!(!last.contains("bin 17") && !last.contains("workshop log"));
            // Only an agent that can open the thread is told where the rest is.
            assert!(last.contains(&thread.id.to_string()));
            let without = swage_core::transcript_for_model_context(&sent[3].messages);
            assert!(!without.contains(&thread.id.to_string()));
            let requests = writer.requests.lock().unwrap();
            assert_eq!(requests.len(), if fail_update { 6 } else { 5 });
            for (index, part) in [0, 1, 3].into_iter().enumerate() {
                assert!(requests[part].contains(&format!("workshop log {index}")));
                assert_eq!(requests[part].matches("workshop log").count(), 1);
            }
            for update in &requests[4..] {
                for stretch in &history {
                    assert!(update.contains(&stretch.summary));
                }
            }
        }
    }

    struct StopDuringUpdate(CancellationToken, AtomicUsize);

    #[async_trait]
    impl CompactionSummariser for StopDuringUpdate {
        async fn summarise(
            &self,
            _: CompletionRequest,
            _: &mut Vec<SuccessionCall>,
        ) -> Result<String, SuccessionError> {
            let call = self.1.fetch_add(1, Ordering::SeqCst);
            if call == 2 {
                self.0.cancel();
                return std::future::pending().await;
            }
            Ok(format!("Recorded step {call}."))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_during_a_mid_turn_account_write_keeps_both_completed_stretches() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let steps = (1..=8)
            .map(|i| {
                vec![
                    StreamChunk::ToolUse {
                        call_id: format!("step-{i}"),
                        name: "counting".into(),
                        arguments: json!({}),
                    },
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::ToolUse),
                    },
                ]
            })
            .collect();
        let provider = Arc::new(StreamingProvider::new(steps));
        let counting = Arc::new(CountingTool::new());
        let mut config = resolved_config("agent-a");
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(6);
        let request = test_request(topic.id, session.id, thread.id, "Take eight steps", None);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                counting.clone() as Arc<dyn Tool>
            ]))
            .compaction_summariser(Arc::new(StopDuringUpdate(
                request.cancellation_token.clone(),
                AtomicUsize::new(0),
            )))
            .build()
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            agent.process_turn_streaming(request, mpsc::unbounded_channel().0),
        )
        .await
        .expect("Stop must drop the outstanding call");
        assert!(matches!(result, Err(AgentError::Cancelled)));
        let saved = storage.conversation_stretches(thread.id).await.unwrap();
        assert_eq!(saved.len(), 2);
        assert!(saved.iter().all(|s| s.account.is_none()));
        assert_eq!(provider.call_count(), counting.call_count());
        assert!(counting.call_count() < 8);
    }

    #[derive(Default)]
    struct ArchiveWriter {
        refused: AtomicUsize,
        accepted: Notes,
    }

    #[async_trait]
    impl CompactionSummariser for ArchiveWriter {
        async fn summarise(
            &self,
            request: CompletionRequest,
            calls: &mut Vec<SuccessionCall>,
        ) -> Result<String, SuccessionError> {
            use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
            if TiktokenTokeniser::new("streaming-mock").count_messages(&request.messages) > 4096 {
                self.refused.fetch_add(1, Ordering::SeqCst);
                return Err(ProviderError::HttpError {
                    status: 400,
                    body: r#"{"error":{"code":"context_length_exceeded"}}"#.into(),
                }
                .into());
            }
            self.accepted.summarise(request, calls).await
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn moving_to_a_small_window_combines_every_part_of_an_interrupted_account() {
        for window in [Some(4096), None] {
            resume_archive(window).await;
        }
    }

    async fn resume_archive(window: Option<u64>) {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let prior = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent-a".into(),
                state: TurnState::Completed,
                user_input: Some("Organise the archive".into()),
                parent_turn_id: None,
            })
            .await
            .expect("create the archive turn");
        for sequence in 1..=20 {
            let row = storage
                .append_message(swage_storage::fixtures::append_message(
                    thread.id,
                    Role::Assistant,
                    format!("Volume {sequence}"),
                ))
                .await
                .expect("record the volume");
            storage
                .save_stretch(swage_storage::ConversationStretch {
                    turn_id: prior.id,
                    thread_id: thread.id,
                    sequence,
                    round: sequence,
                    covered: vec![row.id],
                    summary: format!("Volume #{sequence}:{}", " catalogue".repeat(300)),
                    account: (sequence > 1 && sequence < 20)
                        .then(|| "Previously catalogued".to_owned()),
                    reason: "Low space".to_owned(),
                    follows: None,
                    verbatim: false,
                })
                .await
                .expect("save its summary");
        }
        let writer = Arc::new(ArchiveWriter::default());
        let provider = Arc::new(StreamingProvider::new(vec![done()]));
        let mut config = resolved_config("agent-a");
        config.context_window = window;
        config.compaction_threshold = swage_agent::CompactionThreshold::for_window(4096, None);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .compaction_summariser(writer.clone())
            .build()
            .expect("build the archive agent");
        let request = test_request(topic.id, session.id, thread.id, "Where were we?", None);
        agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .expect("resume the archive");
        let saved = storage
            .conversation_stretches(thread.id)
            .await
            .expect("read the updated archive");
        let last = saved
            .last()
            .expect("saved stretches")
            .account
            .as_deref()
            .expect("completed account");
        assert!(
            provider.requests()[0]
                .messages
                .iter()
                .any(|m| m.text_content().contains(last))
        );
        assert_eq!(writer.refused.load(Ordering::SeqCst) > 0, window.is_none());
        let requests = writer.accepted.0.lock().expect("accepted archive requests");
        assert!(requests.len() > 2);
        let combined = requests.join("\n");
        for sequence in 1..=20 {
            assert_eq!(combined.matches(&format!("Volume #{sequence}:")).count(), 1);
        }
        // However many steps the parts are joined in, each is joined once.
        for index in 1..requests.len() {
            let part = format!("Progress {index}");
            let uses = |request: &String| request.lines().filter(|line| *line == part).count();
            assert_eq!(
                requests[index..].iter().map(uses).sum::<usize>(),
                1,
                "{part}"
            );
        }
    }

    /// A provider that says how large a request is only the first time.
    struct CountsOnce {
        first: u64,
        counted: AtomicUsize,
        replies: StreamingProvider,
    }

    #[async_trait]
    impl LlmProvider for CountsOnce {
        fn model_id(&self) -> &str {
            "counts-once"
        }

        async fn count_tokens(&self, _: &CompletionRequest) -> Result<Option<u64>, ProviderError> {
            Ok((self.counted.fetch_add(1, Ordering::SeqCst) == 0).then_some(self.first))
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("the summaries have a writer of their own")
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("the turn streams")
        }

        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            self.replies.stream(request)
        }
    }

    /// Without a window only the provider can say that a request is too
    /// long, so losing its count partway is no reason to end the turn.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_unknown_window_leaves_an_uncounted_request_to_the_provider() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(CountsOnce {
            first: 40_000,
            counted: AtomicUsize::new(0),
            replies: StreamingProvider::new(vec![done()]),
        });
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider.clone())
            .storage(storage)
            .compaction_summariser(Arc::new(Notes::default()))
            .build()
            .unwrap();
        // Too many bytes to be known to be short, and few enough tokens.
        let asked = format!("What of these? {}", " sample".repeat(5_000));
        let mut request = test_request(topic.id, session.id, thread.id, &asked, None);
        request.assembled_context.insert(
            0,
            ChatMessage::new(Role::Assistant, "A long report. ".repeat(12_000)),
        );
        let result = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await;
        assert_eq!(result.expect("the provider decides").response, "Finished.");
        let sent = provider.replies.requests();
        assert_eq!(sent.len(), 1);
        assert!(
            sent[0]
                .messages
                .iter()
                .any(|m| m.text_content().contains("Progress"))
        );
    }

    fn length_refusal() -> Vec<StreamChunk> {
        vec![StreamChunk::Error {
            message: "maximum context length exceeded".into(),
        }]
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_length_refusal_is_not_answered_with_a_request_as_long() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(vec![length_refusal(), done()]));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider.clone())
            .storage(storage)
            .compaction_summariser(Arc::new(Notes::default()))
            .build()
            .unwrap();
        // All that can go is shorter than what would introduce its summary.
        let mut request = test_request(topic.id, session.id, thread.id, "Paint the room", None);
        request.assembled_context.insert(
            0,
            ChatMessage::new(Role::Assistant, "The sample looks good."),
        );
        let result = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await;
        assert!(matches!(result, Err(AgentError::ContextTooLong)));
        assert_eq!(
            provider.call_count(),
            1,
            "the second try would be no shorter"
        );
    }

    struct TellsAgain {
        told: Vec<String>,
        now: String,
    }

    impl swage_agent::compaction::StandingChanges for TellsAgain {
        fn restate(&self, messages: &mut [ChatMessage], on: usize) {
            swage_context::opening::restated(messages, on, &self.told, Some(&self.now));
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn several_changes_are_told_again_once_however_often_the_turn_is_cut() {
        use swage_context::opening::{OpeningChange, change_note, noted};
        let change = |name: &str| OpeningChange {
            element: "guidance".into(),
            key: name.into(),
            label: name.into(),
            text: Some(format!("{name}, as it now stands")),
            earlier: None,
        };
        let (first, second) = (change("House rules"), change("Paint list"));
        let told = [&first, &second]
            .map(|change| change_note(std::slice::from_ref(change)).unwrap())
            .to_vec();
        let now = change_note(&[first, second]).unwrap();
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(counting_rounds(12)));
        let mut config = resolved_config("agent-a");
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(6);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(CountingTool::new()) as Arc<dyn Tool>
            ]))
            .compaction_summariser(Arc::new(Notes::default()))
            .standing_changes(Arc::new(TellsAgain {
                told: told.clone(),
                now,
            }))
            .build()
            .unwrap();
        let mut request = test_request(topic.id, session.id, thread.id, "Count", None);
        request.assembled_context = vec![
            noted(ChatMessage::new(Role::User, "Hello"), &told[0]),
            noted(ChatMessage::new(Role::User, "Count"), &told[1]),
        ];
        agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        assert!(
            storage
                .conversation_stretches(thread.id)
                .await
                .unwrap()
                .len()
                > 2
        );
        let sent = provider.requests();
        let last = swage_core::transcript_for_model_context(&sent.last().unwrap().messages);
        for text in [
            "House rules, as it now stands",
            "Paint list, as it now stands",
        ] {
            assert_eq!(last.matches(text).count(), 1, "{last}");
        }
    }

    const METRIC: &str = "Use metric units for this answer.";

    /// Repeats what it was given to sum up, so what a summary covers can be
    /// read from the summary.
    struct Covers(&'static CompactionWording);

    #[async_trait]
    impl CompactionSummariser for Covers {
        async fn wording(&self) -> Result<&'static CompactionWording, String> {
            Ok(self.0)
        }

        async fn summarise(
            &self,
            request: CompletionRequest,
            _: &mut Vec<SuccessionCall>,
        ) -> Result<String, SuccessionError> {
            let body = request.messages.last().expect("the request").text_content();
            if (body.contains("A passing note.") || body.contains("A later note."))
                && !body.contains("It says a little more.")
            {
                return Ok("Details: An unnecessarily elaborate replacement for the note.".into());
            }
            let facts = counts_in_order(&body, &["passing note", "later note", METRIC]);
            Ok(format!("From the log: {}", facts.join(", ")))
        }
    }

    fn counts_in_order<'a>(body: &str, extra: &[&'a str]) -> Vec<&'a str> {
        let mut seen = ["count-1", "count-2", "count-3", "count-4", "count-5"]
            .into_iter()
            .chain(extra.iter().copied())
            .filter_map(|text| body.find(text).map(|at| (at, text)))
            .collect::<Vec<_>>();
        seen.sort_unstable();
        seen.into_iter().map(|(_, text)| text).collect()
    }

    const NOTE_SPEAKERS: [(TextRole, bool); 3] = [
        (TextRole::Assistant, false),
        (TextRole::User, false),
        (TextRole::User, true),
    ];

    struct SuppliesNote {
        speaker: (TextRole, bool),
        padding: usize,
        before_request: Option<usize>,
        after_results: Vec<usize>,
        numbered: bool,
    }

    #[async_trait]
    impl swage_agent::ModelCallSteps for SuppliesNote {
        async fn before(&self, round: usize, messages: Vec<ChatMessage>) -> Vec<ChatMessage> {
            let mut request = swage_agent::model_request(&messages);
            let (role, delivered) = self.speaker;
            let note = |name| {
                let mut text = if self.numbered {
                    format!("Update #{round}.")
                } else {
                    format!("A {name} note.")
                };
                text.push_str(&" It says a little more.".repeat(self.padding));
                swage_agent::StepMessage::Text {
                    role,
                    content: text,
                    delivered,
                    supplied_reasoning: None,
                }
            };
            if self.before_request == Some(round) {
                let at = messages
                    .iter()
                    .position(|m| m.role() == Role::User)
                    .expect("the person's request");
                request.messages.insert(at, note("passing"));
            }
            if self.after_results.contains(&round) {
                let first =
                    self.before_request.is_none() && self.after_results.first() == Some(&round);
                request
                    .messages
                    .push(note(if first { "passing" } else { "later" }));
            }
            swage_agent::accept_request(request).expect("valid note from the plugin")
        }

        fn serves_after(&self) -> bool {
            false
        }

        async fn after(
            &self,
            _: usize,
            reply: swage_agent::ModelReply,
            _: swage_agent::ReplyCalls,
        ) -> swage_agent::ModelReply {
            reply
        }
    }

    // Replay the original request, one stored call per round, any input
    // offered between rounds, and the completed reply. Preserve
    // the record IDs used by the gateway when rebuilding a thread.
    async fn replay_tool_rounds(
        storage: &SqliteStorage,
        turn_id: Uuid,
        mut history: Vec<ChatMessage>,
        correction: Option<(usize, &ChatMessage)>,
        reply: ChatMessage,
    ) -> Vec<ChatMessage> {
        let calls = storage
            .list_tool_calls_by_turn(turn_id)
            .await
            .expect("stored calls");
        for (index, call) in calls.into_iter().enumerate() {
            if let Some((after, message)) = correction
                && index == after
            {
                history.push(message.clone());
            }
            let mut messages = swage_core::build_tool_round_messages(
                &[swage_core::ToolCall {
                    name: call.tool,
                    call_id: call.call_id.clone(),
                    arguments: serde_json::from_str(&call.arguments).expect("valid arguments"),
                }],
                &[swage_core::ToolResult {
                    call_id: call.call_id,
                    content: call.model_result.expect("stored result"),
                    is_error: false,
                }],
                "",
            );
            messages[0] = messages[0].clone().with_record_id(call.id);
            history.extend(messages);
        }
        history.push(reply);
        history
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bulleted_receipts_stay_on_the_right_side_of_each_note() {
        check_invoice_list(ReceiptList::bulleted(str::to_owned), 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bulleted_receipts_with_full_stops_stay_in_order() {
        check_invoice_list(ReceiptList::bulleted(|r| format!("{r}.")), 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bulleted_receipts_with_a_repeated_verb_stay_in_order() {
        check_invoice_list(ReceiptList::bulleted(|r| format!("Confirmed {r}")), 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_colon_after_each_receipt_keeps_the_payment_in_order() {
        check_invoice_list(ReceiptList::bulleted(|r| format!("{r}: confirmed")), 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn parentheses_around_each_receipt_keep_the_payment_in_order() {
        check_invoice_list(ReceiptList::bulleted(|r| format!("Confirmed ({r}).")), 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_receipt_and_its_confirmation_stay_together() {
        run_invoices(
            swage_agent::CompactionThreshold::MessageCount(5),
            Some(NOTE_SPEAKERS[2]),
            1,
            ReceiptList::bulleted(|r| format!("{r} confirmed.")),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn brief_payment_reports_fit_between_updates() {
        check_invoice_list(ReceiptList::Brief, 1).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invoice_numbers_and_receipts_stay_together_between_updates() {
        check_invoice_list(
            ReceiptList::Numbered {
                with_branch: false,
                varied: false,
            },
            1,
        )
        .await;
        run_invoices(
            swage_agent::CompactionThreshold::MessageCount(5),
            Some(NOTE_SPEAKERS[2]),
            1,
            ReceiptList::Numbered {
                with_branch: true,
                varied: false,
            },
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn varying_reports_keep_the_invoice_branch_and_receipt_between_updates() {
        check_invoice_list(
            ReceiptList::Numbered {
                with_branch: true,
                varied: true,
            },
            1,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_invoice_keeps_its_copy_status_between_updates() {
        check_invoice_list(
            ReceiptList::Copies {
                status_first: false,
            },
            1,
        )
        .await;
        for interval in [1, 2] {
            run_invoices(
                swage_agent::CompactionThreshold::MessageCount(5),
                Some(NOTE_SPEAKERS[2]),
                interval,
                ReceiptList::Copies { status_first: true },
            )
            .await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn field_labelled_receipts_stay_with_their_updates() {
        check_invoice_list(
            ReceiptList::Points {
                single: |r| format!("receipt={r}"),
                joined: |r| format!("{r}: confirmed"),
            },
            1,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_description_unique_to_one_invoice_can_recur_in_every_point() {
        check_invoice_list(
            ReceiptList::Points {
                single: |r| {
                    if r == "invoice-09-paid" {
                        format!("Confirmed {r}")
                    } else {
                        r.to_owned()
                    }
                },
                joined: |r| format!("Confirmed ({r})."),
            },
            1,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_result_between_two_repeated_descriptions_keeps_its_place() {
        run_invoices(
            swage_agent::CompactionThreshold::for_window(4096, None),
            Some(NOTE_SPEAKERS[0]),
            1,
            ReceiptList::Points {
                single: |r| format!("({r}): the assistant found this payment in the signed register and matched it to its delivery."),
                joined: |r| format!("Paid: {r}"),
            },
        ).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn swapped_files_and_receipts_cannot_cross_an_update() {
        for repeat_file in [false, true] {
            run_invoices(
                swage_agent::CompactionThreshold::MessageCount(5),
                Some(NOTE_SPEAKERS[2]),
                1,
                ReceiptList::Swapped { repeat_file },
            )
            .await;
        }
    }

    async fn check_invoice_list(list: ReceiptList, interval: usize) {
        use swage_agent::CompactionThreshold;
        let five = CompactionThreshold::MessageCount(5);
        run_invoices(five.clone(), None, interval, list).await;
        for speaker in NOTE_SPEAKERS {
            for threshold in [five.clone(), CompactionThreshold::for_window(4096, None)] {
                run_invoices(threshold, Some(speaker), interval, list).await;
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn work_after_a_correction_still_fits_after_many_cuts() {
        use ReceiptList::{Inline, Varied};
        let five = swage_agent::CompactionThreshold::MessageCount(5);
        const BRIEF: &str = "Details: Checked";
        const FULL: &str = "Asked for:\n- The user asked the assistant to check the invoices and \
            include the June deliveries.\nDone:\n- The assistant checked the invoice records and \
            confirmed the payments shown in the register.\nDetails:\n- The following receipts \
            confirm which invoices have been paid.";
        for (description, interval) in [(BRIEF, 2), (PAYMENTS, 1), (FULL, 2)] {
            check_invoice_list(Inline(description), interval).await;
        }
        run_invoices(five.clone(), Some(NOTE_SPEAKERS[2]), 1, Inline(BRIEF)).await;
        run_invoices(five.clone(), Some(NOTE_SPEAKERS[1]), 1, Inline(FULL)).await;
        // Also vary the descriptions from one summary to the next.
        run_invoices(five, Some(NOTE_SPEAKERS[0]), 1, Varied).await;
    }

    fn check_copy_statuses(text: &str, completed: usize) {
        let status = |words: &str| {
            (
                words.contains("copy delivered") || words.contains("already received"),
                words.contains("copy outstanding") || words.contains("still needs"),
            )
        };
        let separator = |c: char| !c.is_alphanumeric();
        for number in 1..=completed.min(INVOICE_RUN) {
            let receipt = format!("invoice-{number:02}-paid");
            let line = text
                .lines()
                .find(|line| line.contains(&receipt))
                .expect("invoice");
            // Either read the outcome directly or find the name shared
            // by the result and its description in this same input.
            let mut outcome = status(line);
            if outcome == (false, false) {
                let (before, _) = line.split_once(&receipt).expect("receipt");
                // A source heading can recur too. Only follow a name
                // that brackets an outcome before its first receipt.
                let prior = text.split_once(&receipt).expect("receipt").0;
                let words = prior
                    .split(separator)
                    .filter(|word| !word.is_empty())
                    .collect::<Vec<_>>();
                outcome = before
                    .rsplit(separator)
                    .filter(|name| name.chars().any(char::is_alphabetic))
                    .find_map(|name| {
                        let mut mentions = words.split(|word| *word == name);
                        let description = mentions.nth(1)?;
                        mentions.next()?;
                        let value = status(&description.join(" "));
                        (!description.contains(&"paid") && value != (false, false)).then_some(value)
                    })
                    .unwrap_or_else(|| panic!("no copy status for {receipt} in {line}"));
            }
            assert_eq!(
                outcome,
                (number % 3 == 0, number % 3 != 0),
                "after {completed} invoices: {receipt} in {line}"
            );
        }
    }

    async fn run_invoices(
        threshold: swage_agent::CompactionThreshold,
        notes: Option<(TextRole, bool)>,
        interval: usize,
        list: ReceiptList,
    ) {
        // The earlier account cannot cross the correction. There is room
        // for the receipts, but not a separate summary for every invoice.
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let mut rounds = (1..=INVOICE_RUN)
            .map(|number| {
                vec![
                    StreamChunk::ToolUse {
                        call_id: format!("read-{number}"),
                        name: "invoice".into(),
                        arguments: json!({"number":number}),
                    },
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::ToolUse),
                    },
                ]
            })
            .collect::<Vec<_>>();
        rounds.extend([done(), done()]);
        let provider = Arc::new(Receipts {
            list,
            wording: &swage_context::succession::compacting::SUMMARY_AND_ACCOUNT,
            conversation: StreamingProvider {
                input_limit: Some(4096),
                ..StreamingProvider::new(rounds)
            },
            writing: Mutex::default(),
        });
        let mut config = resolved_config("agent-a");
        config.context_window = Some(4096);
        config.compaction_threshold = threshold;
        let amendment = "Include June.";
        let builder = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .request_inputs(Arc::new(Correction {
                after_round: 2,
                text: Some(amendment),
                ..Default::default()
            }))
            .tool_dispatcher(ToolDispatcher::allow_all([Arc::new(InvoiceReader {
                terms_before_receipt: 0,
                copies: matches!(list, ReceiptList::Copies { .. }),
                branch: matches!(
                    list,
                    ReceiptList::Numbered {
                        with_branch: true,
                        ..
                    }
                ),
            }) as Arc<dyn Tool>]));
        let agent = if let Some(speaker) = notes {
            builder.model_call_steps(Arc::new(SuppliesNote {
                speaker,
                padding: 0,
                before_request: None,
                after_results: (4..=INVOICE_RUN).step_by(interval).collect(),
                numbered: true,
            }))
        } else {
            builder
        }
        .build()
        .expect("build the invoice agent");
        let task = if matches!(list, ReceiptList::Copies { .. }) {
            "Check the invoices. Which customers still need receipt copies?"
        } else {
            "Check the invoices."
        };
        let mut request = test_request(topic.id, session.id, thread.id, task, None);
        request
            .assembled_context
            .insert(0, ChatMessage::new(Role::System, " guidance".repeat(1780)));
        let opening = request.assembled_context.clone();
        let result = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .expect("finish the invoices");
        let saved = storage
            .conversation_stretches(thread.id)
            .await
            .expect("stored stretches");
        if matches!(list, ReceiptList::Swapped { .. }) {
            assert!(
                saved
                    .iter()
                    .filter_map(|s| s.account.as_deref())
                    .any(|account| account
                        .contains("Checked beta.csv for order-08 (invoice-09-paid)")
                        && account.contains("Verified alpha.csv for order-09 (invoice-08-paid)")),
                "the writer actually exchanged the files and receipts in a synthesis"
            );
        }
        assert!(saved.len() > 10);
        for stretch in &saved {
            assert!(!stretch.summary.contains("Update #"));
            assert!(
                !stretch
                    .account
                    .as_deref()
                    .unwrap_or_default()
                    .contains("Update #")
            );
        }
        let sent = provider.conversation.requests();
        assert_eq!(sent.len(), INVOICE_RUN + 1);
        let offered = sent[2]
            .messages
            .iter()
            .find(|m| m.text_content() == amendment)
            .expect("correction after invoice two");
        let mut history = replay_tool_rounds(
            &storage,
            result.turn_id,
            opening,
            Some((2, offered)),
            ChatMessage::new(Role::Assistant, result.response),
        )
        .await;
        let mut next = test_request(topic.id, session.id, thread.id, "What is left?", None);
        history.append(&mut next.assembled_context);
        next.assembled_context = history;
        let mut config = resolved_config("agent-a");
        config.context_window = Some(4096);
        AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .build()
            .expect("build the follow-up agent")
            .process_turn_streaming(next, mpsc::unbounded_channel().0)
            .await
            .expect("continue after restoring the invoices");
        let sent = provider.conversation.requests();
        assert_eq!(sent.len(), INVOICE_RUN + 2);
        for (completed, request) in sent.iter().enumerate().skip(2) {
            let text = swage_core::transcript_for_model_context(&request.messages);
            if notes.is_some() && completed <= INVOICE_RUN {
                for round in (4..=(completed + 1).min(INVOICE_RUN)).step_by(interval) {
                    let note = format!("Update #{round}.");
                    assert_eq!(text.matches(&note).count(), 1, "after {completed}: {note}");
                    let (before, after) = text.split_once(&note).expect("note in the ongoing turn");
                    assert!(before.contains(&format!("invoice-{:02}-paid", round - 1)));
                    if round <= completed {
                        assert!(after.contains(&format!("invoice-{round:02}-paid")));
                    }
                }
            } else {
                assert!(!text.contains("Update #"));
            }
            if let ReceiptList::Swapped { repeat_file } = list {
                // Check each result from the send that first uses its
                // saved summary, including the restored conversation.
                for (file, result, before_note) in [
                    (
                        "alpha.csv",
                        "Checked alpha.csv for order-08 receipt=invoice-08-paid",
                        true,
                    ),
                    (
                        "beta.csv",
                        "Verified beta.csv for order-09 receipt=invoice-09-paid",
                        false,
                    ),
                ] {
                    let stored = saved
                        .iter()
                        .find(|s| s.summary.contains(result))
                        .expect("original result");
                    if completed + 1 < stored.round {
                        continue;
                    }
                    assert_eq!(text.matches(result).count(), 1, "after {completed}");
                    // The second writer names the file again under Details.
                    assert_eq!(text.matches(file).count(), if repeat_file { 2 } else { 1 });
                    if completed <= INVOICE_RUN {
                        let (before, after) = text.split_once("Update #9.").expect("ninth update");
                        assert!(!if before_note { after } else { before }.contains(file));
                    }
                }
            }
            if matches!(list, ReceiptList::Copies { .. }) {
                check_copy_statuses(&text, completed);
            }
            let after_request = text.split_once(task).expect("original task").1;
            let (before, after) = after_request
                .split_once(amendment)
                .expect("correction after the task");
            let mut remaining = text.as_str();
            for i in 1..=completed.min(INVOICE_RUN) {
                let receipt = format!("invoice-{i:02}-paid");
                let (since_previous, rest) = remaining
                    .split_once(&receipt)
                    .expect("receipts in check order");
                if let ReceiptList::Numbered { with_branch, .. } = list
                    && saved
                        .iter()
                        .any(|s| s.round <= completed + 1 && s.summary.contains(&receipt))
                {
                    let number = format!("{i:02}");
                    let mut values = since_previous.split(|c: char| !c.is_alphanumeric());
                    assert!(
                        values.any(|word| word == number),
                        "invoice number missing for {receipt} after {completed}: {since_previous}"
                    );
                    if with_branch {
                        let branch = format!("7{number}");
                        assert!(
                            values.any(|word| word == branch),
                            "branch missing for {receipt} after {completed}: {since_previous}"
                        );
                    }
                }
                remaining = rest;
                assert_eq!(
                    text.matches(&receipt).count(),
                    1,
                    "after {completed} invoices: {receipt}"
                );
                assert!(if i <= 2 { before } else { after }.contains(&receipt));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn each_cut_keeps_completed_work_after_the_uninterrupted_request() {
        use swage_context::succession::compacting::{SINGLE_SUMMARY, SUMMARY_AND_ACCOUNT};
        for wording in [&SUMMARY_AND_ACCOUNT, &SINGLE_SUMMARY] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let provider = Arc::new(StreamingProvider::new(counting_rounds(5)));
            let mut config = resolved_config("agent-a");
            config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(5);
            let task = "Count the deliveries.";
            let agent = AgentBuilder::new()
                .config(config)
                .storage(storage.clone())
                .provider(provider.clone())
                .tool_dispatcher(ToolDispatcher::allow_all([
                    Arc::new(CountingTool::new()) as Arc<dyn Tool>
                ]))
                .compaction_summariser(Arc::new(Covers(wording)))
                .build()
                .unwrap();
            agent
                .process_turn_streaming(
                    test_request(topic.id, session.id, thread.id, task, None),
                    mpsc::unbounded_channel().0,
                )
                .await
                .unwrap();
            let saved = storage.conversation_stretches(thread.id).await.unwrap();
            assert!(saved.len() >= 3);
            for (round, request) in (1..).zip(provider.requests()) {
                let text = swage_core::transcript_for_model_context(&request.messages);
                assert_eq!(text.matches(task).count(), 1);
                let after = text.split_once(task).unwrap().1;
                for i in 1..round {
                    let fact = format!("count-{i}");
                    assert!(
                        after.contains(&fact),
                        "{round}: {fact} missing after request"
                    );
                    if saved
                        .iter()
                        .any(|s| s.round <= round && s.summary.contains(&fact))
                    {
                        assert_eq!(text.matches(&fact).count(), 1);
                    }
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_old_request_can_give_way_to_its_saved_work_when_the_window_shrinks() {
        for window in [Some(4096), None] {
            shrink_restored_history(window, None, 0).await;
            for speaker in NOTE_SPEAKERS {
                // Before and after the earlier correction, then a note
                // that must itself be shortened to fit.
                for (at, padding) in [(1, 0), (2, 0), (2, 5000)] {
                    shrink_restored_history(window, Some((speaker, at)), padding).await;
                }
            }
        }
    }

    async fn shrink_restored_history(
        window: Option<u64>,
        note: Option<((TextRole, bool), usize)>,
        padding: usize,
    ) {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let prior = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent-a".into(),
                state: TurnState::Completed,
                user_input: Some("Count boxes".into()),
                parent_turn_id: None,
            })
            .await
            .expect("earlier turn");
        let mut history = Vec::new();
        for (role, text) in [
            (Role::User, " box".repeat(5000)),
            (Role::User, "Just the blue ones.".into()),
            (Role::Assistant, "I counted six.".into()),
        ] {
            let row = storage
                .append_message(swage_storage::fixtures::append_message(
                    thread.id, role, text,
                ))
                .await
                .expect("history");
            history.push(ChatMessage::new(role, row.content).with_record_id(row.id));
        }
        storage
            .save_stretch(swage_storage::ConversationStretch {
                thread_id: thread.id,
                sequence: 1,
                turn_id: prior.id,
                round: 2,
                covered: vec![history[2].id()],
                summary: "Six blue boxes.".into(),
                account: None,
                reason: "Low space".into(),
                follows: None,
                verbatim: false,
            })
            .await
            .expect("saved count");
        let provider = Arc::new(StreamingProvider {
            input_limit: Some(4096),
            ..StreamingProvider::new(vec![done()])
        });
        let mut config = resolved_config("agent-a");
        config.context_window = window;
        let mut request = test_request(topic.id, session.id, thread.id, "How many again?", None);
        if let Some(((role, delivered), at)) = note {
            history.insert(
                at,
                ChatMessage::new(
                    role.into(),
                    format!("{METRIC}{}", " measurement".repeat(padding)),
                )
                .with_delivered(delivered),
            );
        }
        history.append(&mut request.assembled_context);
        request.assembled_context = history;
        AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .compaction_summariser(Arc::new(Covers(
                &swage_context::succession::compacting::SUMMARY_AND_ACCOUNT,
            )))
            .build()
            .expect("small-window agent")
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .expect("continue with the saved count");
        let sent = provider.requests();
        assert_eq!(sent.len(), 1 + usize::from(window.is_none()));
        let body =
            swage_core::transcript_for_model_context(&sent.last().expect("follow-up").messages);
        for request in &sent {
            let text = swage_core::transcript_for_model_context(&request.messages);
            let (before, _) = text.split_once("Six blue boxes.").expect("saved count");
            assert_eq!(
                text.matches(METRIC).count(),
                usize::from(note.is_some()),
                "{note:?} {window:?}"
            );
            assert_eq!(
                before.matches(METRIC).count(),
                usize::from(note.is_some()),
                "{note:?} {window:?}"
            );
        }
        assert_eq!(body.matches("Six blue boxes.").count(), 1);
        assert!(
            body.split_once("Six blue boxes.")
                .expect("count")
                .1
                .contains("How many again?")
        );
        assert_eq!(
            storage
                .conversation_stretches(thread.id)
                .await
                .expect("original summary")
                .len(),
            1
        );
    }

    #[derive(Clone, Copy, PartialEq)]
    enum FollowUp {
        Restore,
        EmptyAccount,
        CompleteAccount,
        LongReply,
        SplitResult,
        RetryAnswer,
    }

    const JUNE_DELIVERIES: &str =
        "Include June. Keep the exact dispatch code for the fifth delivery.";
    const DISPATCH: &str = "dispatch-5-verified";

    // The writer saves the detail from the tool when asked for it.
    // An account can carry it on only if a summary includes it.
    struct CountHistory {
        wording: &'static CompactionWording,
        follow_up: FollowUp,
        requested_detail: (&'static str, &'static str, &'static str),
        new_inputs: Vec<&'static str>,
        requests: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl CompactionSummariser for CountHistory {
        async fn wording(&self) -> Result<&'static CompactionWording, String> {
            Ok(self.wording)
        }

        async fn summarise(
            &self,
            request: CompletionRequest,
            _: &mut Vec<SuccessionCall>,
        ) -> Result<String, SuccessionError> {
            let body = request
                .messages
                .last()
                .expect("material to summarise")
                .text_content();
            let (instruction, source, detail) = self.requested_detail;
            let mut requests = self.requests.lock().expect("writing requests");
            let repeat = self.follow_up == FollowUp::RetryAnswer
                && body.contains(source)
                && !requests.iter().any(|s| s.contains(source));
            requests.push(body.clone());
            let summary = if repeat {
                // Leave the answer for the next cut after saving its question.
                body
            } else if self.follow_up == FollowUp::EmptyAccount
                && body.contains("count-1")
                && body.contains("Finished.")
            {
                String::new()
            } else {
                let mut details = vec!["Finished.", "Check July.", "depot"];
                details.extend_from_slice(&self.new_inputs);
                if body.contains(instruction) || !body.contains(source) {
                    details.push(detail);
                }
                let facts = counts_in_order(&body, &details);
                if facts.is_empty() {
                    "Details: Depot data.".into()
                } else {
                    facts.join(" ")
                }
            };
            Ok(summary)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_historical_answer_keeps_its_question_when_current_work_is_cut_too() {
        use swage_context::succession::compacting::{SINGLE_SUMMARY, SUMMARY_AND_ACCOUNT};
        for wording in [&SUMMARY_AND_ACCOUNT, &SINGLE_SUMMARY] {
            mixed_history(wording, None, FollowUp::CompleteAccount).await;
            mixed_history(wording, None, FollowUp::Restore).await;
            for speaker in [
                (Role::User, false),
                (Role::User, true),
                (Role::Assistant, false),
            ] {
                mixed_history(wording, Some(speaker), FollowUp::CompleteAccount).await;
                mixed_history(wording, Some(speaker), FollowUp::RetryAnswer).await;
                mixed_history(wording, Some(speaker), FollowUp::Restore).await;
            }
        }
    }

    async fn mixed_history(
        wording: &'static CompactionWording,
        speaker: Option<(Role, bool)>,
        follow_up: FollowUp,
    ) {
        const ASK: &str = "List the boxes. Keep the reference.";
        const REFERENCE: &str = "carton-ref-44";
        const NOTE: &str = "A temporary instruction.";
        const CURRENT: &str = "What arrived?";
        const SEAL: &str = "seal-88-checked";
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let mut history = Vec::new();
        for (role, text) in [
            (Role::User, ASK),
            (
                Role::Assistant,
                "The packing list shows three large boxes with reference carton-ref-44.",
            ),
        ] {
            let row = storage
                .append_message(swage_storage::fixtures::append_message(
                    thread.id, role, text,
                ))
                .await
                .expect("stored exchange");
            history.push(ChatMessage::new(role, row.content).with_record_id(row.id));
        }
        if follow_up == FollowUp::Restore {
            // Restore either a saved question awaiting its answer or
            // a complete exchange now interrupted by a temporary note.
            let prior = storage
                .create_turn(NewTurn {
                    thread_id: thread.id,
                    agent_id: "agent-a".into(),
                    state: TurnState::Completed,
                    user_input: Some(ASK.into()),
                    parent_turn_id: None,
                })
                .await
                .expect("earlier turn");
            storage
                .save_stretch(swage_storage::ConversationStretch {
                    thread_id: thread.id,
                    sequence: 1,
                    turn_id: prior.id,
                    round: 1,
                    covered: if speaker.is_some() {
                        history.iter().map(ChatMessage::id).collect()
                    } else {
                        vec![history[0].id()]
                    },
                    summary: if speaker.is_some() {
                        format!("Three boxes with reference {REFERENCE}.")
                    } else {
                        "Asked for the boxes and their reference.".into()
                    },
                    account: None,
                    reason: "Low space".into(),
                    follows: None,
                    verbatim: false,
                })
                .await
                .expect("saved question");
        }
        let mut request = test_request(topic.id, session.id, thread.id, CURRENT, None);
        history.append(&mut request.assembled_context);
        request.assembled_context = history.clone();
        if let Some((role, delivered)) = speaker {
            request
                .assembled_context
                .insert(1, ChatMessage::new(role, NOTE).with_delivered(delivered));
        }
        let mut config = resolved_config("agent-a");
        config.context_window = Some(4096);
        let retry = follow_up == FollowUp::RetryAnswer;
        config.compaction_threshold =
            swage_agent::CompactionThreshold::MessageCount(if retry { 5 } else { 6 });
        let writer = Arc::new(CountHistory {
            wording,
            follow_up,
            new_inputs: vec![NOTE, SEAL],
            requested_detail: (ASK, "packing list", REFERENCE),
            requests: Mutex::default(),
        });
        let provider = Arc::new(StreamingProvider::new(counting_rounds(2)));
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([Arc::new(CountingTool {
                result: |call| {
                    if call == 1 {
                        json!({"call": call, "packing": " paper".repeat(600), "seal": SEAL})
                    } else {
                        json!({"call": call})
                    }
                },
                ..CountingTool::new()
            }) as Arc<dyn Tool>]))
            .compaction_summariser(writer.clone())
            .build()
            .expect("agent");
        let result = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .expect("count arrivals");
        let saved = storage
            .conversation_stretches(thread.id)
            .await
            .expect("saved work");
        let requests = writer.requests.lock().expect("writer requests").clone();
        let answers = requests
            .iter()
            .filter(|body| body.contains("packing list"))
            .collect::<Vec<_>>();
        assert_eq!(answers.len(), 1 + usize::from(retry));
        for answer in answers {
            assert_eq!(answer.matches(ASK).count(), 1, "{answer}");
            assert!(!answer.contains(NOTE));
            assert!(!answer.contains(CURRENT));
        }
        let work = requests
            .iter()
            .find(|body| body.contains("count-1") && body.contains(CURRENT))
            .expect("current work");
        assert!(!work.contains(ASK) && !work.contains(REFERENCE));
        assert!(saved[0].account.is_none());
        let covered: Vec<_> = saved.iter().flat_map(|s| &s.covered).copied().collect();
        assert_eq!(covered.len(), 3);
        assert_eq!(&covered[..2], &[history[0].id(), history[1].id()]);
        assert_eq!(
            saved
                .iter()
                .filter(|s| s.summary.contains(REFERENCE))
                .count(),
            1
        );
        for stretch in &saved {
            assert!(!stretch.summary.contains(NOTE));
            assert!(
                !stretch
                    .account
                    .as_deref()
                    .unwrap_or_default()
                    .contains(NOTE)
            );
        }
        let history = replay_tool_rounds(
            &storage,
            result.turn_id,
            history,
            None,
            ChatMessage::new(Role::Assistant, result.response),
        )
        .await;
        // A real follow-up unpins the earlier request. The stored tool
        // preview lacks the seal, so only the saved work can supply it.
        assert!(!swage_core::transcript_for_model_context(&history).contains(SEAL));
        assert!(saved.iter().any(|s| s.summary.contains(SEAL)));
        let mut next = test_request(
            topic.id,
            session.id,
            thread.id,
            "Was the seal checked?",
            None,
        );
        next.assembled_context.splice(..0, history.iter().cloned());
        let provider_next = Arc::new(StreamingProvider::new(vec![done()]));
        AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .storage(storage.clone())
            .provider(provider_next.clone())
            .compaction_summariser(writer.clone())
            .build()
            .expect("follow-up agent")
            .process_turn_streaming(next, mpsc::unbounded_channel().0)
            .await
            .expect("ask about the seal");
        let follow_up = provider_next.requests();
        let continued = swage_core::transcript_for_model_context(&follow_up[0].messages);
        assert_eq!(continued.matches(SEAL).count(), 1, "{continued}");
        assert!(!continued.contains("three large boxes"));
        assert!(!continued.contains("paper paper"));
        // An unfinished account can be retried from the summaries.
        // The original exchange and tool rounds must not be rewritten.
        for body in &writer.requests.lock().expect("requests")[requests.len()..] {
            assert!(body.contains(REFERENCE) && body.contains(SEAL), "{body}");
            assert!(!body.contains("packing list") && !body.contains("paper paper"));
        }

        let replay = agent
            .restored_conversation(thread.id, history)
            .await
            .expect("replay");
        let sent = provider.requests();
        let last = &sent.last().expect("continuing request").messages;
        for (messages, notes) in [
            (last, usize::from(speaker.is_some())),
            (&replay, 0),
            (&follow_up[0].messages, 0),
        ] {
            let text = swage_core::transcript_for_model_context(messages);
            assert_eq!(text.matches(NOTE).count(), notes);
            assert_eq!(text.matches(REFERENCE).count(), 1);
            assert_eq!(text.matches("count-1").count(), 1);
            let (before, after) = text.split_once(CURRENT).expect("current request");
            assert!(after.contains("count-1"));
            assert!(before.contains(REFERENCE));
            if notes == 1 {
                assert!(before.split_once(NOTE).expect("note").1.contains(REFERENCE));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_saved_account_can_span_a_recorded_request_on_a_later_turn() {
        let (storage, _, _, thread) = setup_conversation("agent-a").await;
        let turn = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent-a".into(),
                state: TurnState::Completed,
                user_input: Some("Check the seal.".into()),
                parent_turn_id: None,
            })
            .await
            .expect("completed turn");
        let mut history = Vec::new();
        for (role, text) in [
            (Role::User, "Count the boxes."),
            (Role::Assistant, "I found three."),
            (Role::User, "Check the seal."),
            (Role::Assistant, "The seal was intact."),
            (Role::Assistant, "All done."),
            (Role::User, "What is left?"),
        ] {
            let row = storage
                .append_message(swage_storage::fixtures::append_message(
                    thread.id, role, text,
                ))
                .await
                .expect("recorded message");
            history.push(ChatMessage::new(role, row.content).with_record_id(row.id));
        }
        // The first summary was written while the request to check
        // the seal was still live, so that request stays visible.
        for (sequence, covered, summary, account) in [
            (
                1,
                vec![history[0].id(), history[1].id(), history[3].id()],
                "Three boxes, seal 88 intact.",
                None,
            ),
            (
                2,
                vec![history[4].id()],
                "Finished.",
                Some("All three boxes checked with seal 88 intact.".into()),
            ),
        ] {
            storage
                .save_stretch(swage_storage::ConversationStretch {
                    thread_id: thread.id,
                    sequence,
                    turn_id: turn.id,
                    round: sequence,
                    covered,
                    summary: summary.into(),
                    account,
                    reason: "Low space".into(),
                    follows: None,
                    verbatim: false,
                })
                .await
                .expect("saved work");
        }
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(Arc::new(StreamingProvider::new(vec![])))
            .storage(storage)
            .build()
            .expect("agent");
        let restored = agent
            .restored_conversation(thread.id, history)
            .await
            .expect("replay");
        let body = swage_core::transcript_for_model_context(&restored);
        assert!(!body.contains("I found three."), "{body}");
        let after = body.split_once("Check the seal.").expect("request").1;
        assert_eq!(
            after
                .matches("All three boxes checked with seal 88 intact.")
                .count(),
            1
        );
        assert_eq!(body.matches("seal 88").count(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_split_reply_has_only_its_own_instructions_even_across_a_temporary_note() {
        for (size, with_note) in [(0, false), (2500, false), (0, true), (2500, true)] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let mut history = Vec::new();
            let mut stored = Vec::new();
            for (question, detail) in [
                ("List the boxes.", " carton"),
                ("List the letters.", " envelope"),
            ] {
                for (role, text) in [
                    (
                        Role::User,
                        format!("{question}{} Keep the reference.", " list".repeat(size)),
                    ),
                    (Role::Assistant, detail.repeat(5000)),
                ] {
                    if with_note && role == Role::Assistant {
                        history.push(ChatMessage::new(Role::User, "A temporary instruction."));
                    }
                    let row = storage
                        .append_message(swage_storage::fixtures::append_message(
                            thread.id, role, text,
                        ))
                        .await
                        .expect("stored message");
                    stored.push(row.id);
                    history.push(ChatMessage::new(role, row.content).with_record_id(row.id));
                }
            }
            let mut request = test_request(topic.id, session.id, thread.id, "What arrived?", None);
            history.append(&mut request.assembled_context);
            request.assembled_context = history;
            let mut config = resolved_config("agent-a");
            config.context_window = Some(4096);
            let notes = Arc::new(Notes::default());
            AgentBuilder::new()
                .config(config)
                .provider(Arc::new(StreamingProvider::new(vec![done()])))
                .storage(storage.clone())
                .compaction_summariser(notes.clone())
                .build()
                .expect("agent")
                .process_turn_streaming(request, mpsc::unbounded_channel().0)
                .await
                .expect("follow-up");
            let stretches = storage
                .conversation_stretches(thread.id)
                .await
                .expect("stretches");
            let covered: Vec<_> = stretches
                .iter()
                .flat_map(|s| s.covered.iter().copied())
                .collect();
            assert_eq!(covered, stored);
            let requests = notes.0.lock().expect("writing requests");
            for (question, other, detail) in [
                ("List the boxes.", "List the letters.", "carton carton"),
                ("List the letters.", "List the boxes.", "envelope envelope"),
            ] {
                let portions = requests
                    .iter()
                    .filter(|body| body.contains(detail))
                    .collect::<Vec<_>>();
                assert!(portions.len() > 1);
                for body in portions {
                    assert_eq!(
                        body.matches(question).count(),
                        1,
                        "missing {question} after {size} with_note={with_note}"
                    );
                    assert!(
                        !body.contains(other),
                        "unexpected {other} with_note={with_note}"
                    );
                    assert!(body.contains("Keep the reference."));
                    assert!(!body.contains("A temporary instruction."));
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn corrections_stay_between_the_steps_done_before_and_after_them() {
        use swage_context::succession::compacting::{SINGLE_SUMMARY, SUMMARY_AND_ACCOUNT};
        for wording in [&SUMMARY_AND_ACCOUNT, &SINGLE_SUMMARY] {
            resume_counting(wording, 5, true, 2, FollowUp::LongReply, None).await;
            for speaker in NOTE_SPEAKERS {
                for follow_up in [FollowUp::LongReply, FollowUp::Restore] {
                    // At five messages the first two results have separate
                    // summaries. At nine they share one.
                    for threshold in [5, 9] {
                        for after in [0, 1] {
                            resume_counting(
                                wording,
                                threshold,
                                true,
                                2,
                                follow_up,
                                Some((speaker, after)),
                            )
                            .await;
                        }
                    }
                }
            }
            for (threshold, board) in [(5, false), (9, false), (5, true), (9, true)] {
                for follow_up in [
                    FollowUp::Restore,
                    FollowUp::EmptyAccount,
                    FollowUp::CompleteAccount,
                ] {
                    resume_counting(wording, threshold, board, 2, follow_up, None).await;
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_correction_guides_each_part_of_the_restored_exchange() {
        use swage_context::succession::compacting::{SINGLE_SUMMARY, SUMMARY_AND_ACCOUNT};
        for wording in [&SUMMARY_AND_ACCOUNT, &SINGLE_SUMMARY] {
            for threshold in [9, 99] {
                for board in [false, true] {
                    for follow_up in [FollowUp::SplitResult, FollowUp::LongReply] {
                        resume_counting(wording, threshold, board, 4, follow_up, None).await;
                    }
                }
            }
        }
    }

    async fn resume_counting(
        wording: &'static CompactionWording,
        threshold: u32,
        board: bool,
        after_round: usize,
        follow_up: FollowUp,
        note: Option<((TextRole, bool), usize)>,
    ) {
        const NOTE: &str = "A temporary observation.";
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let mut rounds = counting_rounds(5);
        if follow_up == FollowUp::LongReply {
            rounds[5].insert(
                0,
                StreamChunk::Delta {
                    content: " depot".repeat(5000),
                },
            );
        }
        rounds.push(done());
        let provider = Arc::new(StreamingProvider::new(rounds));
        let mut config = resolved_config("agent-a");
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(threshold);
        let amendment = Arc::new(Correction {
            origin: board.then(|| InputOrigin::Board {
                run_id: Uuid::new_v4(),
                post_id: Uuid::new_v4(),
                member_id: Uuid::new_v4(),
                author_id: Uuid::new_v4(),
                source: swage_protocol::client::workflow::WorkflowRunEventSource {
                    surface: "board".into(),
                    agent_id: None,
                    agent_display_name: None,
                    session_id: None,
                    turn_id: None,
                },
            }),
            after_round,
            text: Some(JUNE_DELIVERIES),
            ..Default::default()
        });
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .request_inputs(amendment.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([Arc::new(CountingTool {
                result: if follow_up == FollowUp::SplitResult {
                    // Dense enough to split, short enough to survive the stored preview.
                    |call| match call {
                        5 => json!({ "call": call, "data": "aB3!".repeat(420), "dispatch_code": DISPATCH }),
                        _ => json!({ "call": call }),
                    }
                } else {
                    |call| match call {
                        5 => json!({ "call": call, "dispatch_code": DISPATCH }),
                        _ => json!({ "call": call }),
                    }
                },
                ..CountingTool::new()
            }) as Arc<dyn Tool>]))
            .compaction_summariser(Arc::new(Covers(wording)))
            .build()
            .expect("counting agent");
        let task = "Count the deliveries.";
        let mut request = test_request(topic.id, session.id, thread.id, task, None);
        let ask = storage
            .append_message(swage_storage::fixtures::append_message(
                thread.id,
                Role::User,
                task,
            ))
            .await
            .expect("stored request");
        request.assembled_context[0] = request.assembled_context[0].clone().with_record_id(ask.id);
        let mut change =
            swage_storage::fixtures::append_message(thread.id, Role::User, JUNE_DELIVERIES);
        change.delivered = board;
        let change = storage
            .append_message(change)
            .await
            .expect("stored correction");
        let opening = request.assembled_context.clone();
        let result = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .expect("count deliveries");
        let sent = provider.requests();
        let offers = amendment.offers.lock().expect("offers").clone();
        assert_eq!(offers.len(), 1);
        let offered = &sent[after_round].messages[offers[0].position];
        assert_eq!(offered.text_content(), JUNE_DELIVERIES);
        assert_eq!(offered.is_delivered(), board);
        let reply = storage
            .list_messages_by_thread(thread.id)
            .await
            .expect("stored messages")
            .into_iter()
            .find(|m| m.turn_id == Some(result.turn_id) && m.role == Role::Assistant)
            .expect("stored answer");
        let mut history = replay_tool_rounds(
            &storage,
            result.turn_id,
            opening,
            Some((after_round, &offered.clone().with_record_id(change.id))),
            ChatMessage::new(Role::Assistant, reply.content).with_record_id(reply.id),
        )
        .await;
        // A later request which really does belong in the new stretch
        // must not reset the position of that stretch on another replay.
        if follow_up == FollowUp::CompleteAccount {
            let july = storage
                .append_message(swage_storage::fixtures::append_message(
                    thread.id,
                    Role::User,
                    "Check July.",
                ))
                .await
                .expect("later request");
            history.push(ChatMessage::new(Role::User, july.content).with_record_id(july.id));
        }
        let mut next = test_request(topic.id, session.id, thread.id, "What is left?", None);
        history.append(&mut next.assembled_context);
        next.assembled_context = history.clone();
        if let Some(((role, delivered), after)) = note {
            let at = if after == 0 {
                1
            } else {
                history
                    .iter()
                    .position(ChatMessage::carries_tool_result)
                    .expect("first result")
                    + 1
            };
            next.assembled_context.insert(
                at,
                ChatMessage::new(role.into(), NOTE).with_delivered(delivered),
            );
        }
        let mut config = resolved_config("agent-a");
        if matches!(follow_up, FollowUp::LongReply | FollowUp::SplitResult) {
            config.context_window = Some(4096);
        }
        if follow_up != FollowUp::Restore {
            config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(3);
        }
        let first_cut = threshold == 99;
        let late = after_round == 4;
        let mut new_inputs = vec![NOTE];
        if first_cut {
            new_inputs.push(task);
        }
        if late {
            new_inputs.push(JUNE_DELIVERIES);
        }
        let writer = Arc::new(CountHistory {
            new_inputs,
            wording,
            follow_up,
            requested_detail: (JUNE_DELIVERIES, "dispatch_code", DISPATCH),
            requests: Mutex::default(),
        });
        let next_agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .compaction_summariser(writer.clone())
            .build()
            .expect("follow-up agent");
        next_agent
            .process_turn_streaming(next, mpsc::unbounded_channel().0)
            .await
            .expect("follow-up turn");
        let sent = provider.requests();
        assert_eq!(amendment.offers.lock().expect("offers").len(), 1);
        let saved = storage
            .conversation_stretches(thread.id)
            .await
            .expect("saved stretches");
        if follow_up != FollowUp::Restore {
            let requests = writer.requests.lock().expect("writing requests");
            let last = saved.last().expect("new stretch");
            assert!(last.covered.contains(&reply.id));
            assert_eq!(
                last.account.is_some(),
                !first_cut && follow_up != FollowUp::EmptyAccount
            );
            if let Some(account) = &last.account {
                assert!(account.contains(DISPATCH));
            }
            let portions = requests
                .iter()
                .filter(|body| {
                    body.contains("dispatch_code")
                        || body.contains("depot depot")
                        || body.contains("aB3!")
                })
                .collect::<Vec<_>>();
            assert!(portions.iter().any(|body| body.contains(DISPATCH)));
            if follow_up == FollowUp::LongReply {
                assert!(portions.len() > 1);
            }
            for body in requests.iter().filter(|body| body.contains(NOTE)) {
                assert!(
                    !body.contains(JUNE_DELIVERIES),
                    "correction applied too early"
                );
            }
            for tail in portions {
                assert!(
                    !tail.contains(NOTE),
                    "temporary material reached the saved summary"
                );
                for instruction in [task, JUNE_DELIVERIES] {
                    assert_eq!(
                        tail.matches(instruction).count(),
                        1,
                        "missing context: {instruction}"
                    );
                }
                let rest = tail.split_once(task).expect("original task").1;
                let rest = rest.split_once(JUNE_DELIVERIES).expect("correction").1;
                assert!(
                    rest.contains(DISPATCH)
                        || rest.contains("depot depot")
                        || rest.contains("aB3!")
                );
                assert!(!tail.contains("What is left?"));
                if late {
                    for count in ["count-1", "count-2", "count-3", "count-4"] {
                        assert!(!rest.contains(count), "correction before {count}");
                    }
                } else {
                    assert!(!tail.contains("count-1"));
                }
            }
            assert!(last.summary.contains(DISPATCH));
            assert_eq!(last.covered.contains(&ask.id), first_cut);
            assert_eq!(last.covered.contains(&change.id), late);
            for id in [ask.id, change.id, reply.id] {
                assert!(saved.iter().filter(|s| s.covered.contains(&id)).count() <= 1);
            }
            let mut rest = if first_cut {
                assert_eq!(saved.len(), 1);
                last.summary.as_str()
            } else {
                let account = requests
                    .iter()
                    .find(|body| body.contains("Finished.") && body.contains("count-1"))
                    .expect("updated account");
                assert!(!account.contains(task));
                assert_eq!(account.contains(JUNE_DELIVERIES), late);
                account.as_str()
            };
            for fact in [
                "count-1",
                "count-2",
                "count-3",
                "count-4",
                "count-5",
                DISPATCH,
                "Finished.",
            ] {
                rest = rest.split_once(fact).expect("account in order").1;
            }
        }
        let continuation = swage_core::transcript_for_model_context(
            &sent.last().expect("continuing request").messages,
        );
        assert_eq!(
            continuation.matches(NOTE).count(),
            usize::from(note.is_some())
        );
        if let Some((_, after)) = note {
            let (earlier, later) = if after == 0 {
                (task, "count-1")
            } else {
                ("count-1", "count-2")
            };
            let after_task = continuation.split_once(earlier).expect("earlier message").1;
            let before_work = after_task.split_once(later).expect("following work").0;
            assert!(before_work.contains(NOTE), "{note:?}: {continuation}");
            assert!(saved.iter().all(|s| !s.summary.contains(NOTE)
                && !s.account.as_deref().unwrap_or_default().contains(NOTE)));
        }
        let replay = next_agent
            .restored_conversation(thread.id, history)
            .await
            .expect("reopen the thread after the follow-up cut");
        assert!(!swage_core::transcript_for_model_context(&replay).contains(NOTE));
        for (round, messages) in (1..)
            .zip(sent.iter().map(|r| &r.messages).chain([&replay]))
            .skip(after_round)
        {
            let text = swage_core::transcript_for_model_context(messages);
            assert_eq!(text.matches(task).count(), 1);
            assert_eq!(text.matches(JUNE_DELIVERIES).count(), 1);
            let mut rest = text.split_once(task).expect("the original request").1;
            for i in 1..round.min(6) {
                let fact = format!("count-{i}");
                if saved.iter().any(|s| {
                    (s.turn_id == result.turn_id || round > 6)
                        && s.round <= round
                        && s.summary.contains(&fact)
                }) {
                    // A native result also cites its call id. Count the call or
                    // the fact in the text that has replaced it.
                    let occurrences = messages
                        .iter()
                        .map(|m| {
                            m.raised_call_ids().filter(|id| *id == fact).count()
                                + m.text_content().matches(&fact).count()
                        })
                        .sum::<usize>();
                    assert_eq!(occurrences, 1, "{round}: {fact}");
                }
                rest = rest
                    .split_once(&fact)
                    .unwrap_or_else(|| panic!("round {round}: {fact} missing or out of order"))
                    .1;
                if i == after_round {
                    rest = rest
                        .split_once(JUNE_DELIVERIES)
                        .expect("correction between counts")
                        .1;
                }
            }
            if round > 6 {
                assert_eq!(text.matches(DISPATCH).count(), 1);
                rest = rest
                    .split_once(DISPATCH)
                    .expect("dispatch code with the fifth result")
                    .1;
                rest = rest
                    .split_once("Finished.")
                    .expect("reply after the last count")
                    .1;
                if follow_up == FollowUp::CompleteAccount {
                    rest = rest
                        .split_once("Check July.")
                        .expect("new request after the reply")
                        .1;
                }
                assert!(rest.contains("What is left?"));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_was_supplied_for_one_turn_is_never_saved_and_stays_in_its_place() {
        use swage_context::succession::compacting::{SINGLE_SUMMARY, SUMMARY_AND_ACCOUNT};
        for ((wording, short), speaker) in [
            (&SUMMARY_AND_ACCOUNT, true),
            (&SINGLE_SUMMARY, true),
            (&SUMMARY_AND_ACCOUNT, false),
            (&SINGLE_SUMMARY, false),
        ]
        .into_iter()
        .flat_map(|case| NOTE_SPEAKERS.map(|speaker| (case, speaker)))
        {
            // A note before any work, between two results, after the latest
            // result held whole, or between results taken in the same cut.
            for (before_request, after_results, threshold) in [
                (Some(1), &[][..], 5),
                (Some(3), &[], 5),
                (None, &[1], 5),
                (None, &[2], 5),
                (None, &[2], 3),
                (None, &[2], 7),
                (Some(1), &[2], 5),
                (None, &[2, 4], 5),
            ] {
                let (storage, topic, session, thread) = setup_conversation("agent-a").await;
                let mut rounds = counting_rounds(5);
                rounds.push(done());
                let provider = Arc::new(StreamingProvider::new(rounds));
                let mut config = resolved_config("agent-a");
                config.compaction_threshold =
                    swage_agent::CompactionThreshold::MessageCount(threshold);
                let agent = |steps: bool| {
                    let builder = AgentBuilder::new()
                        .config(config.clone())
                        .provider(provider.clone())
                        .storage(storage.clone())
                        .tool_dispatcher(ToolDispatcher::allow_all([
                            Arc::new(CountingTool::new()) as Arc<dyn Tool>
                        ]))
                        .compaction_summariser(Arc::new(Covers(wording)));
                    if steps {
                        builder.model_call_steps(Arc::new(SuppliesNote {
                            speaker,
                            padding: if short { 0 } else { 20 },
                            before_request,
                            after_results: after_results.to_vec(),
                            numbered: false,
                        }))
                    } else {
                        builder
                    }
                    .build()
                    .unwrap()
                };
                let request = test_request(topic.id, session.id, thread.id, "Count", None);
                agent(true)
                    .process_turn_streaming(request, mpsc::unbounded_channel().0)
                    .await
                    .unwrap();
                let saved = storage.conversation_stretches(thread.id).await.unwrap();
                assert!(saved.iter().any(|s| s.account.is_some()), "{saved:?}");
                for stretch in &saved {
                    for text in std::iter::once(&stretch.summary).chain(&stretch.account) {
                        assert!(
                            !text.contains("passing note") && !text.contains("later note"),
                            "{stretch:?}"
                        );
                    }
                }
                let sent = provider.requests();
                let mut notes = Vec::new();
                if let Some(round) = before_request {
                    notes.push((round, 0));
                }
                notes.extend(after_results.iter().map(|&round| (round, round - 1)));
                for (index, (from, after)) in notes.into_iter().enumerate() {
                    let name = if index == 0 {
                        "passing note"
                    } else {
                        "later note"
                    };
                    for (round, request) in (1..).zip(&sent).skip(from - 1) {
                        let text = swage_core::transcript_for_model_context(&request.messages);
                        assert!(!text.contains("elaborate replacement"), "{text}");
                        assert_eq!(text.matches(name).count(), 1, "{text}");
                        if short {
                            assert!(text.contains(&format!("A {name}.")), "{text}");
                        }
                        let (earlier, later) = text.split_once(name).unwrap();
                        assert_eq!(
                            earlier.contains("Count"),
                            before_request != Some(from),
                            "round {round}: {name} on the wrong side of the request"
                        );
                        for count in 1..round {
                            let fact = format!("count-{count}");
                            // A live call and its result share an ID. Once
                            // summarised it belongs in just one place.
                            if saved
                                .iter()
                                .any(|s| s.round <= round && s.summary.contains(&fact))
                            {
                                assert_eq!(text.matches(&fact).count(), 1, "round {round}: {text}");
                            }
                            assert_eq!(
                                (earlier.contains(&fact), later.contains(&fact)),
                                (count <= after, count > after),
                                "round {round}, {fact} on the wrong side of {name}: {text}"
                            );
                        }
                    }
                }

                agent(false)
                    .process_turn_streaming(
                        test_request(topic.id, session.id, thread.id, "What now?", None),
                        mpsc::unbounded_channel().0,
                    )
                    .await
                    .unwrap();
                let sent = provider.requests();
                let next = swage_core::transcript_for_model_context(&sent.last().unwrap().messages);
                assert!(
                    !next.contains("passing note") && !next.contains("later note"),
                    "{next}"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_empty_reply_after_a_length_refusal_is_no_unreported_tool_work() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let empty = vec![StreamChunk::Done {
            finish_reason: Some(FinishReason::Stop),
        }];
        let provider = Arc::new(StreamingProvider::new(vec![
            length_refusal(),
            empty,
            done(),
        ]));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider.clone())
            .storage(storage)
            .compaction_summariser(Arc::new(Notes::default()))
            .build()
            .unwrap();
        let mut request = test_request(topic.id, session.id, thread.id, "Hello", None);
        request.assembled_context.insert(
            0,
            ChatMessage::new(Role::Assistant, "A long report. ".repeat(100)),
        );
        let reply = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        assert_eq!(reply.response, "");
        assert_eq!(provider.call_count(), 2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn thinking_shown_before_a_length_refusal_is_kept() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(vec![
            vec![
                StreamChunk::Reasoning {
                    content: "The walls were white.".into(),
                    details: None,
                },
                StreamChunk::Error {
                    message: "maximum context length exceeded".into(),
                },
            ],
            done(),
        ]));
        let agent = AgentBuilder::new()
            .config(resolved_config("agent-a"))
            .provider(provider)
            .storage(storage.clone())
            .compaction_summariser(Arc::new(Notes::default()))
            .build()
            .unwrap();
        let mut request = test_request(topic.id, session.id, thread.id, "Hello", None);
        request.assembled_context.insert(
            0,
            ChatMessage::new(Role::Assistant, "A long report. ".repeat(100)),
        );
        let reply = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        let kept = storage
            .list_provider_round_text(reply.turn_id)
            .await
            .unwrap()
            .into_iter()
            .flat_map(|round| round.reasoning.unwrap_or_default())
            .map(|passage| passage.text)
            .collect::<Vec<_>>();
        assert_eq!(kept, ["The walls were white."]);
    }

    /// Whatever ended the turn, its record says what was summed up and which
    /// requests that took.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_during_the_account_leaves_the_compaction_on_record() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(counting_rounds(8)));
        let mut config = resolved_config("agent-a");
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(6);
        let request = test_request(topic.id, session.id, thread.id, "Take eight steps", None);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider)
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(CountingTool::new()) as Arc<dyn Tool>
            ]))
            .compaction_summariser(Arc::new(StopDuringUpdate(
                request.cancellation_token.clone(),
                AtomicUsize::new(0),
            )))
            .build()
            .unwrap();
        let (events, received) = mpsc::unbounded_channel();
        let result = agent.process_turn_streaming(request, events).await;
        assert!(matches!(result, Err(AgentError::Cancelled)));
        let records = drain_events(received)
            .into_iter()
            .filter_map(|event| match event {
                AgentEvent::CompactionApplied { record, .. } => Some(record),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(records.len(), 2);
        let stopped = &records[1];
        assert!(stopped.messages_removed > 0);
        assert!(stopped.tokens_after < stopped.tokens_before);
        assert!(stopped.failure_reason.is_some());
    }

    /// Losing the count of a request that was cut to a fraction of the
    /// counted one is no reason to stop, known window or not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_count_that_fails_after_a_deep_cut_does_not_end_the_turn() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(CountsOnce {
            first: 60_000,
            counted: AtomicUsize::new(0),
            replies: StreamingProvider {
                input_limit: Some(32_768),
                ..StreamingProvider::new(vec![done()])
            },
        });
        let mut config = resolved_config("agent-a");
        config.context_window = Some(32_768);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage)
            .compaction_summariser(Arc::new(Notes::default()))
            .build()
            .unwrap();
        let asked = format!("What of these? {}", " sample".repeat(5_000));
        let mut request = test_request(topic.id, session.id, thread.id, &asked, None);
        request.assembled_context.insert(
            0,
            ChatMessage::new(Role::Assistant, "A long report. ".repeat(12_000)),
        );
        let reply = agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        assert_eq!(reply.response, "Finished.");
        assert_eq!(provider.replies.call_count(), 1);
    }

    /// Writes a complete summary that the local tokeniser counts well above
    /// the limit the writing model was given and kept to.
    struct CountsItsOwnWay;

    #[async_trait]
    impl CompactionSummariser for CountsItsOwnWay {
        async fn summarise(
            &self,
            request: CompletionRequest,
            _: &mut Vec<SuccessionCall>,
        ) -> Result<String, SuccessionError> {
            let limit = request.max_tokens.expect("a limit") as usize;
            Ok(format!("Oak it is.{}", " ᚠᛇᚻ".repeat(limit / 8)))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_complete_summary_stands_whatever_another_tokeniser_makes_of_it() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(vec![done()]));
        let mut config = resolved_config("agent-a");
        config.context_window = Some(16_000);
        config.compaction_threshold = swage_agent::CompactionThreshold::TokenCount(6_000);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage)
            .compaction_summariser(Arc::new(CountsItsOwnWay))
            .build()
            .unwrap();
        let mut request = test_request(topic.id, session.id, thread.id, "And now?", None);
        request.assembled_context.insert(
            0,
            ChatMessage::new(Role::Assistant, "A long report. ".repeat(2_500)),
        );
        agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        let sent = swage_core::transcript_for_model_context(&provider.requests()[0].messages);
        assert!(sent.contains("Oak it is.") && !sent.contains("A long report."));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_put_together_without_its_history_gets_no_account_of_it() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let prior = storage
            .create_turn(NewTurn {
                thread_id: thread.id,
                agent_id: "agent-a".into(),
                state: TurnState::Completed,
                user_input: Some("Choose the wood".into()),
                parent_turn_id: None,
            })
            .await
            .unwrap();
        let row = storage
            .append_message(swage_storage::fixtures::append_message(
                thread.id,
                Role::Assistant,
                "We chose oak.",
            ))
            .await
            .unwrap();
        storage
            .save_stretch(swage_storage::ConversationStretch {
                turn_id: prior.id,
                thread_id: thread.id,
                sequence: 1,
                round: 1,
                covered: vec![row.id],
                summary: "Chose oak.".into(),
                account: None,
                reason: "Low space".into(),
                follows: None,
                verbatim: false,
            })
            .await
            .unwrap();
        let mut rounds = counting_rounds(6);
        rounds.extend([done(), done()]);
        let provider = Arc::new(StreamingProvider::new(rounds));
        let mut config = resolved_config("agent-a");
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(5);
        let agent = |left_out: bool| {
            AgentBuilder::new()
                .config(config.clone())
                .provider(provider.clone())
                .storage(storage.clone())
                .tool_dispatcher(ToolDispatcher::allow_all([
                    Arc::new(CountingTool::new()) as Arc<dyn Tool>
                ]))
                .compaction_summariser(Arc::new(Notes::default()))
                .history_left_out(left_out)
                .build()
                .unwrap()
        };
        let request = || test_request(topic.id, session.id, thread.id, "Count", None);
        agent(true)
            .process_turn_streaming(request(), mpsc::unbounded_channel().0)
            .await
            .unwrap();
        let sent = provider.requests();
        let last = swage_core::transcript_for_model_context(&sent.last().unwrap().messages);
        assert!(last.contains("Progress"), "the turn itself is still cut");
        for request in &sent {
            let body = swage_core::transcript_for_model_context(&request.messages);
            assert!(!body.contains("Chose oak."), "{body}");
        }
        let saved = storage.conversation_stretches(thread.id).await.unwrap();
        assert_eq!(
            saved.len(),
            1,
            "what a turn did apart is no stretch of the whole"
        );

        // Declared left out, and yet a message the summary covers is there:
        // the assembly passed the history on by hand.
        let mut by_hand = request();
        by_hand.assembled_context.insert(
            0,
            ChatMessage::new(Role::Assistant, "We chose oak.").with_record_id(row.id),
        );
        agent(true)
            .process_turn_streaming(by_hand, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        let sent = provider.requests();
        let last = swage_core::transcript_for_model_context(&sent.last().unwrap().messages);
        assert!(last.contains("Chose oak.") && !last.contains("We chose oak."));
    }

    /// Keeps the requests it is sent, and answers with less than it was given.
    #[derive(Default)]
    struct KeepsRequests(Mutex<Vec<CompletionRequest>>);

    #[async_trait]
    impl CompactionSummariser for KeepsRequests {
        async fn summarise(
            &self,
            request: CompletionRequest,
            _: &mut Vec<SuccessionCall>,
        ) -> Result<String, SuccessionError> {
            let mut requests = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            requests.push(request);
            Ok(format!("Text {}", requests.len()))
        }
    }

    /// In the middle of a turn the writer has the request that the work was
    /// for, where it was made, and is told that it stays as it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_summary_of_work_is_written_beside_the_request_it_was_for() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let provider = Arc::new(StreamingProvider::new(counting_rounds(8)));
        let writer = Arc::new(KeepsRequests::default());
        let mut config = resolved_config("agent-a");
        config.compaction_threshold = swage_agent::CompactionThreshold::MessageCount(6);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(provider.clone())
            .storage(storage.clone())
            .tool_dispatcher(ToolDispatcher::allow_all([
                Arc::new(CountingTool::new()) as Arc<dyn Tool>
            ]))
            .compaction_summariser(writer.clone())
            .build()
            .unwrap();
        let mut request = test_request(topic.id, session.id, thread.id, "Take stock", None);
        request
            .assembled_context
            .insert(0, ChatMessage::new(Role::System, "Work in the archive."));
        agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        let requests = std::mem::take(&mut *writer.0.lock().unwrap());
        let first = requests[0].messages[1].text_content();
        let (standing, work) = first.split_once("Take stock").unwrap();
        assert!(standing.contains("Work in the archive."));
        assert!(work.contains("counting") && !work.contains("Take stock"));

        // Each account gets the numbered summaries in order and only the
        // previous account. The person's request stays out of it.
        let saved = storage.conversation_stretches(thread.id).await.unwrap();
        assert!(saved.len() > 2);
        let accounts = requests
            .iter()
            .map(|request| request.messages[1].text_content())
            .filter(|material| material.contains(&saved[0].summary))
            .collect::<Vec<_>>();
        assert_eq!(accounts.len(), saved.len() - 1);
        for (index, material) in accounts.iter().enumerate() {
            assert!(!material.contains("Take stock"));
            for stretch in &saved {
                if let Some(account) = &stretch.account {
                    assert_eq!(material.contains(account), stretch.sequence == index + 1);
                }
            }
            let mut rest = material.as_str();
            for stretch in &saved[..index + 2] {
                let (before, after) = rest.split_once(&stretch.summary).unwrap();
                assert!(before.contains(&stretch.sequence.to_string()), "{material}");
                rest = after;
            }
        }
        // The person should not appear to have written the summary on
        // the next cut. The assistant gets the latest steps once, after
        // the request, preceded by the account of work already done on it.
        for request in &requests {
            let material = request.messages[1].text_content();
            if material.contains("Take stock") {
                assert!(!material.contains("Text "));
            }
        }
        let sent = provider.requests();
        for (index, stretch) in saved.iter().enumerate() {
            let messages = &sent[stretch.round - 1].messages;
            let current = messages
                .iter()
                .find(|m| m.text_content().starts_with("Take stock"))
                .unwrap();
            let words = current.text_content();
            let text = swage_core::transcript_for_model_context(messages);
            assert_eq!(text.matches("Take stock").count(), 1);
            let (before_latest, _) = words.split_once(&stretch.summary).unwrap();
            assert_eq!(text.matches(&stretch.summary).count(), 1);
            if index > 0 {
                let prior = &saved[index - 1];
                let earlier = prior.account.as_ref().unwrap_or(&prior.summary);
                assert!(before_latest.contains(earlier));
                assert_eq!(text.matches(earlier).count(), 1);
                assert!(!text.contains(stretch.account.as_deref().unwrap()));
            }
            // One account covers all the older steps, even after many cuts.
            assert_eq!(text.matches("Text ").count(), (index + 1).min(2));
        }
    }

    /// A provider whose model thinks unless it is told not to, where it can
    /// be told.
    struct Thinks {
        can_stop: bool,
        replies: StreamingProvider,
    }

    #[async_trait]
    impl LlmProvider for Thinks {
        fn model_id(&self) -> &str {
            "thinks"
        }

        fn effort_capability(&self, _: &str) -> Option<swage_core::EffortCapability> {
            Some(swage_core::EffortCapability::Levels {
                levels: vec![swage_core::Effort::Low, swage_core::Effort::High],
                can_disable: self.can_stop,
            })
        }

        async fn complete(
            &self,
            _: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("the summaries have a writer of their own")
        }

        async fn complete_with_tools(
            &self,
            _: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("the turn streams")
        }

        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            self.replies.stream(request)
        }
    }

    /// Thinking comes out of the same reply as the summary, and a summary
    /// that is cut off is lost.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_summary_is_asked_for_with_the_least_thinking_and_room_for_what_is_left_of_it() {
        let mut limits = Vec::new();
        for can_stop in [true, false] {
            let (storage, topic, session, thread) = setup_conversation("agent-a").await;
            let writer = Arc::new(KeepsRequests::default());
            let mut config = resolved_config("agent-a");
            config.context_window = Some(8_192);
            config.compaction_threshold = swage_agent::CompactionThreshold::TokenCount(2_000);
            let agent = AgentBuilder::new()
                .config(config)
                .provider(Arc::new(Thinks {
                    can_stop,
                    replies: StreamingProvider::new(vec![done()]),
                }))
                .storage(storage)
                .compaction_summariser(writer.clone())
                .build()
                .unwrap();
            let mut request = test_request(topic.id, session.id, thread.id, "And now?", None);
            request.assembled_context.insert(
                0,
                ChatMessage::new(Role::Assistant, "A long report. ".repeat(600)),
            );
            agent
                .process_turn_streaming(request, mpsc::unbounded_channel().0)
                .await
                .unwrap();
            let asked = writer.0.lock().unwrap()[0].clone();
            let control = asked.effort.unwrap().control;
            if can_stop {
                assert_eq!(control, swage_core::EffortControl::Disabled);
            } else {
                assert_eq!(
                    control,
                    swage_core::EffortControl::Level {
                        level: swage_core::Effort::Low
                    }
                );
            }
            limits.push(asked.max_tokens.unwrap());
        }
        assert!(limits[1] >= 2 * limits[0], "{limits:?}");
    }

    /// What has to be read in parts takes no more requests than its size
    /// calls for, whatever short message stands before it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_short_message_before_a_very_long_one_gets_no_request_of_its_own() {
        let (storage, topic, session, thread) = setup_conversation("agent-a").await;
        let writer = Arc::new(KeepsRequests::default());
        let mut config = resolved_config("agent-a");
        config.context_window = Some(16_384);
        config.compaction_threshold = swage_agent::CompactionThreshold::TokenCount(4_000);
        let agent = AgentBuilder::new()
            .config(config)
            .provider(Arc::new(StreamingProvider::new(vec![done()])))
            .storage(storage)
            .compaction_summariser(writer.clone())
            .build()
            .unwrap();
        let mut request = test_request(topic.id, session.id, thread.id, "And now?", None);
        request.assembled_context.splice(
            0..0,
            [
                ChatMessage::new(Role::User, "Review the minutes."),
                ChatMessage::new(Role::Assistant, " meeting".repeat(12_000)),
            ],
        );
        agent
            .process_turn_streaming(request, mpsc::unbounded_channel().0)
            .await
            .unwrap();
        let requests = writer.0.lock().unwrap();
        assert_eq!(requests.len(), 3, "two parts, then one text from both");
        let first = requests[0].messages[1].text_content();
        assert!(first.contains("Review the minutes.") && first.contains(" meeting meeting"));
    }
}
