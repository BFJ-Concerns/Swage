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
    pub(super) completions: AtomicUsize,
    /// Each held count or completion waits for a reply. Closing the
    /// receiver tells the test when it was answered or dropped.
    pub(super) hold: Option<mpsc::UnboundedSender<mpsc::Sender<()>>>,
    pub(super) streamed: std::sync::Mutex<Vec<CompletionRequest>>,
}

pub(super) const SUCCESSOR_SUMMARY: &str = "The plot is twelve metres by eight.";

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
        self.hold_request().await;
        Ok(self.hold.as_ref().map(|_| 1))
    }

    async fn complete(
        &self,
        _request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.completions.fetch_add(1, Ordering::SeqCst);
        self.hold_request().await;
        Ok(CompletionResponse {
            content: SUCCESSOR_SUMMARY.into(),
            input_tokens: 1,
            output_tokens: 1,
            usage_reported: true,
            finish_reason: FinishReason::Stop,
            provider_stop_reason: None,
            cost: None,
            model: None,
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
        Box::pin(stream::iter(provider_witness_chunks()))
    }
}

/// A long session of tool use as the history element hands it to a pass: a
/// person's request, `rounds` tool rounds, and the person's newest message.
/// Each round is a call and its result, the result `result_words(round)`
/// words long, so a test chooses where the size sits — in a real session a
/// few large results hold most of it. Every message carries a marker of its
/// own, returned beside the history, for [`times_sent`] to find it by.
pub(super) fn tool_round_history(
    rounds: usize,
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
        let call = format!("[call-{round:04}]");
        let result = format!("[result-{round:04}]");
        history.extend(build_tool_round_messages(
            &[ToolCall {
                call_id: format!("call-{round}"),
                name: "file_read".into(),
                arguments: serde_json::json!({"path": format!("notes/{round}.md")}),
            }],
            &[ToolResult {
                call_id: format!("call-{round}"),
                content: format!("{result} {}", "word ".repeat(result_words(round))),
                is_error: false,
            }],
            &call,
        ));
        markers.extend([call, result]);
    }
    history.push(ChatMessage::new(Role::User, "[newest] and now?"));
    markers.push("[newest]".to_owned());
    (history, markers)
}

/// How many of `requests` carry each of `markers`: what the completions a
/// pass made were sent of a [`tool_round_history`], message by message.
pub(super) fn times_sent(requests: &[CompletionRequest], markers: &[String]) -> Vec<usize> {
    let texts: Vec<String> = requests
        .iter()
        .map(|request| {
            request
                .messages
                .iter()
                .map(swage_core::ChatMessage::text_content)
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    markers
        .iter()
        .map(|marker| texts.iter().filter(|text| text.contains(marker)).count())
        .collect()
}
