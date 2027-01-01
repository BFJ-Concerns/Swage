//! Fixtures the succession test modules share: a thread with history
//! behind it, a provider that answers a summary request with a summary, and
//! the readers of what a continued turn recorded.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::stream;
use swage_core::{
    CompletionRequest, CompletionResponse, FinishReason, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_provider::LlmProvider;
use swage_storage::store::{MessageStore, ThreadStore};
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use crate::state::AppState;
use crate::subscription::SubscriptionState;
use crate::test_support::{InMemoryDb, MockStorage, provider_witness_chunks};
use crate::turn::{TurnInput, process_turn};

pub(super) async fn seed_history(storage: &MockStorage, session_id: Uuid, count: usize) -> Uuid {
    let thread_id = storage
        .list_by_session(session_id)
        .await
        .expect("list test thread")
        .into_iter()
        .next()
        .expect("default thread")
        .id;
    for index in 0..count {
        let role = if index % 2 == 0 {
            swage_core::Role::User
        } else {
            swage_core::Role::Assistant
        };
        storage
            .append_message(swage_storage::fixtures::append_message(
                thread_id,
                role,
                format!("history message {index}"),
            ))
            .await
            .expect("seed history over the compaction threshold");
    }
    thread_id
}

pub(super) fn only_snapshot_records(db: &InMemoryDb) -> Vec<serde_json::Value> {
    let (report_json, _) = db
        .snapshots
        .values()
        .next()
        .expect("the turn's context snapshot");
    let report: serde_json::Value = serde_json::from_str(report_json).expect("report JSON");
    report["compaction_applied"]
        .as_array()
        .expect("compaction records")
        .clone()
}

pub(super) async fn run_continue_turn(state: &AppState, session_id: Uuid) {
    let (tx, _rx) = mpsc::unbounded_channel();
    process_turn(
        state,
        session_id,
        None,
        TurnInput::from("continue"),
        tx,
        Arc::new(Mutex::new(SubscriptionState::new(true))),
        None,
    )
    .await
    .expect("the turn runs");
}

/// Summarises every plain completion as `SUCCESSOR_SUMMARY`, counting
/// them, and records each streamed turn request.
#[derive(Default)]
pub(super) struct SummarisingCapturingProvider {
    pub(super) first_reply: Option<&'static str>,
    pub(super) reply: Option<&'static str>,
    pub(super) completions: AtomicUsize,
    /// The plain completion, counted from nought, that the key is refused for.
    pub(super) key_refused_at: Option<usize>,
    pub(super) hold_counts: bool,
    pub(super) hold_stream: bool,
    /// Each held count or completion waits for a reply. Closing the
    /// receiver tells the test when it was answered or dropped.
    pub(super) hold: Option<mpsc::UnboundedSender<mpsc::Sender<()>>>,
    pub(super) streamed: std::sync::Mutex<Vec<CompletionRequest>>,
    /// Each plain completion's request, in the order asked.
    pub(super) asked: std::sync::Mutex<Vec<CompletionRequest>>,
}

pub(super) const SUCCESSOR_SUMMARY: &str = "Details: The plot is twelve metres by eight.";

impl SummarisingCapturingProvider {
    async fn hold_request(&self) {
        if let Some(queue) = &self.hold {
            let (release, mut wait) = mpsc::channel(1);
            queue.send(release).unwrap();
            wait.recv().await.unwrap();
        }
    }
}

#[async_trait]
impl LlmProvider for SummarisingCapturingProvider {
    fn model_id(&self) -> &str {
        "mock-summarising-capturing"
    }

    async fn count_tokens(&self, _: &CompletionRequest) -> Result<Option<u64>, ProviderError> {
        if self.hold_counts {
            self.hold_request().await;
            return Ok(Some(1));
        }
        Ok(None)
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &swage_provider::CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        report(swage_provider::CallObservation::RequestSent {
            model: request.model.as_deref().unwrap_or(self.model_id()).into(),
            request: swage_context::succession::summary_request_record(&request),
        });
        self.complete(request).await
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        let number = self.completions.fetch_add(1, Ordering::SeqCst);
        if self.key_refused_at == Some(number) {
            return Err(ProviderError::Auth {
                model: None,
                provider: "mock".into(),
            });
        }
        let first = number == 0;
        let reply = if first {
            self.first_reply.or(self.reply)
        } else {
            self.reply
        };
        self.asked.lock().expect("asked requests").push(request);
        self.hold_request().await;
        Ok(CompletionResponse {
            content: reply.unwrap_or(SUCCESSOR_SUMMARY).into(),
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
        unimplemented!("turns stream")
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
        self.streamed
            .lock()
            .expect("streamed requests")
            .push(request);
        if self.hold_stream {
            return Box::pin(stream::pending());
        }
        Box::pin(stream::iter(provider_witness_chunks()))
    }
}

/// A long session of tool use as the history element hands it to a pass: a
/// person's request, `rounds` provider rounds of `calls_per_round` calls
/// each, and the person's newest message. A round is one message pair, as
/// the gateway replays it: the calls together, then their results together,
/// so a pass can divide the history between rounds and never within one.
/// Each result in a round is `result_words(round)` words long, so a test
/// chooses where the size sits — in a real session a few rounds of large
/// reads hold most of it. Every round's call message and every result
/// carries a marker of its own, returned beside the history, for
/// [`times_sent`] to find it by.
pub(super) fn tool_round_history(
    rounds: usize,
    calls_per_round: usize,
    result_words: impl Fn(usize) -> usize,
) -> (Vec<swage_core::ChatMessage>, Vec<String>) {
    use swage_core::tool::{ToolCall, ToolResult, build_tool_round_messages};
    use swage_core::{ChatMessage, Role};

    let mut history = vec![ChatMessage::new(
        Role::User,
        "[request] look through the notes",
    )];
    let mut markers = vec!["[request]".to_owned()];
    for round in 0..rounds {
        let text = format!("[round-{round:04}]");
        let calls: Vec<ToolCall> = (0..calls_per_round)
            .map(|call| ToolCall {
                call_id: format!("call-{round}-{call}"),
                name: "file_read".into(),
                arguments: serde_json::json!({"path": format!("notes/{round}/{call}.md")}),
            })
            .collect();
        let results: Vec<ToolResult> = (0..calls_per_round)
            .map(|call| {
                let marker = format!("[result-{round:04}-{call:03}]");
                let content = format!("{marker} {}", "word ".repeat(result_words(round)));
                markers.push(marker);
                ToolResult {
                    call_id: format!("call-{round}-{call}"),
                    content,
                    is_error: false,
                }
            })
            .collect();
        history.extend(build_tool_round_messages(&calls, &results, &text));
        markers.push(text);
    }
    history.push(ChatMessage::new(Role::User, "[newest] and now?"));
    markers.push("[newest]".to_owned());
    (history, markers)
}

/// A stored session of tool use at the scale a person meets: `turns`
/// finished turns, each a person's request, `rounds_per_turn` provider
/// rounds sharing the turn's calls and the agent's reply, with `calls`
/// calls in all, spread as evenly as they go. The gateway's own history
/// builder groups them into one message pair per round. Every result and
/// every request carries a marker of its own, returned with the thread for
/// [`times_sent`]; a result is `result_words(turn)` words long.
pub(super) async fn seed_tool_heavy_session(
    storage: &MockStorage,
    session_id: Uuid,
    turns: usize,
    rounds_per_turn: usize,
    calls: usize,
    result_words: impl Fn(usize) -> usize,
) -> (Uuid, Vec<String>) {
    use swage_storage::{NewToolCall, NewTurn, ToolCallStore, TurnState, TurnStore};
    let thread_id = seed_history(storage, session_id, 0).await;
    let rounds = turns * rounds_per_turn;
    let mut markers = Vec::new();
    let mut placed = 0;
    for turn_index in 0..turns {
        let request = format!("[asked-{turn_index:03}]");
        let turn = storage
            .create_turn(NewTurn {
                thread_id,
                agent_id: "gateway".to_string(),
                state: TurnState::Completed,
                user_input: Some(request.clone()),
                parent_turn_id: None,
            })
            .await
            .expect("seed a turn");
        storage
            .append_message(swage_storage::model::AppendMessage {
                turn_id: Some(turn.id),
                ..swage_storage::fixtures::append_message(
                    thread_id,
                    swage_core::Role::User,
                    format!("{request} read the next batch of notes"),
                )
            })
            .await
            .expect("seed the turn's request");
        markers.push(request);
        for round_in_turn in 0..rounds_per_turn {
            let round = turn_index * rounds_per_turn + round_in_turn;
            let in_round = calls * (round + 1) / rounds - calls * round / rounds;
            for position in 0..in_round {
                let marker = format!("[result-{placed:04}]");
                let result = format!("{marker} {}", "word ".repeat(result_words(turn_index)));
                storage
                    .create_tool_call(NewToolCall {
                        execution: None,
                        turn_id: turn.id,
                        agent_id: "gateway".to_string(),
                        call_id: format!("call-{placed}"),
                        tool: "file_read".to_string(),
                        arguments: serde_json::json!({"path": format!("notes/{placed}.md")})
                            .to_string(),
                        result: Some(result.clone()),
                        model_result: Some(result),
                        status: Some("success".to_string()),
                        duration_ms: Some(1),
                        truncated: false,
                        total_bytes: None,
                        provider_round: i32::try_from(round_in_turn + 1).expect("round"),
                        position: i32::try_from(position).expect("position"),
                        parent_call_id: None,
                        display_summary: None,
                    })
                    .await
                    .expect("seed a tool call");
                markers.push(marker);
                placed += 1;
            }
        }
        storage
            .append_message(swage_storage::model::AppendMessage {
                turn_id: Some(turn.id),
                origin: swage_storage::MessageOrigin::Assistant,
                ..swage_storage::fixtures::append_message(
                    thread_id,
                    swage_core::Role::Assistant,
                    format!("[replied-{turn_index:03}] done with this batch"),
                )
            })
            .await
            .expect("seed the turn's reply");
        markers.push(format!("[replied-{turn_index:03}]"));
    }
    assert_eq!(placed, calls);
    (thread_id, markers)
}

/// How many of `requests` carry each of `markers`: what the completions a
/// pass made were sent of a [`tool_round_history`], message by message.
pub(super) fn times_sent(requests: &[CompletionRequest], markers: &[String]) -> Vec<usize> {
    // Rendered as a model reads it, so a request that carries tool calls
    // and results as parts of its messages is counted with them.
    let texts: Vec<String> = requests
        .iter()
        .map(|request| swage_core::transcript_for_model_context(&request.messages))
        .collect();
    markers
        .iter()
        .map(|marker| texts.iter().filter(|text| text.contains(marker)).count())
        .collect()
}
