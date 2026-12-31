//! An agent that sends a helper off and ends its reply while the helper is
//! still at work.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures::{StreamExt, stream};
use swage_core::{
    ChatMessage, CompletionRequest, CompletionResponse, ProviderError, StreamChunk,
    ToolCompletionRequest, ToolCompletionResponse,
};
use swage_provider::LlmProvider;
use tokio::sync::Notify;

/// Runs the agent and its helper, `agent-b`. The agent says how things stand
/// while the helper works, and answers for good once it has its result.
#[derive(Clone, Default)]
pub(crate) struct SendsAHelper {
    /// The agent has ended its reply.
    pub(crate) replied: Arc<Notify>,
    /// The helper is at work.
    pub(crate) helper_started: Arc<Notify>,
    /// Lets the helper finish.
    pub(crate) helper_may_finish: Arc<Notify>,
    /// Keeps the agent from ending the reply it sends a helper in.
    pub(crate) keeps_replying: Arc<AtomicBool>,
    /// The agent is in a reply it is kept from ending.
    pub(crate) still_replying: Arc<Notify>,
}

impl SendsAHelper {
    const TASK: &str = "Measure the sample";
    const FOUND: &str = "32 millimetres";
    pub(crate) const MEANWHILE: &str = "A helper is measuring it.";
    pub(crate) const ANSWER: &str = "It fits, at 32 millimetres.";
}

fn says(content: &str) -> Vec<StreamChunk> {
    vec![
        StreamChunk::Delta {
            content: content.into(),
        },
        StreamChunk::Done {
            finish_reason: None,
        },
    ]
}

#[async_trait]
impl LlmProvider for SendsAHelper {
    fn model_id(&self) -> &str {
        "mock-sends-a-helper"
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
        let text = request
            .messages
            .iter()
            .map(ChatMessage::text_content)
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.contains(&format!("Delegated Task\n\n{}", Self::TASK)) {
            self.helper_started.notify_one();
            let finish = self.helper_may_finish.clone();
            return Box::pin(
                stream::once(async move {
                    finish.notified().await;
                    stream::iter(says(Self::FOUND))
                })
                .flatten(),
            );
        }
        if text.contains(Self::FOUND) {
            return Box::pin(stream::iter(says(Self::ANSWER)));
        }
        if request
            .messages
            .last()
            .is_some_and(|message| message.tool_replay().is_some())
        {
            if self.keeps_replying.load(Ordering::SeqCst) {
                self.still_replying.notify_one();
                return Box::pin(stream::pending());
            }
            self.replied.notify_one();
            return Box::pin(stream::iter(says(Self::MEANWHILE)));
        }
        Box::pin(stream::iter(vec![
            StreamChunk::ToolUse {
                call_id: "send-a-helper".into(),
                name: "delegate".into(),
                arguments: serde_json::json!({
                    "target_agent": "agent-b",
                    "task": Self::TASK,
                }),
            },
            StreamChunk::Done {
                finish_reason: None,
            },
        ]))
    }
}
