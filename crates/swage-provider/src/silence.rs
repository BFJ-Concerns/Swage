//! Whether whoever asked for a provider call takes silence for an answer.
//!
//! A completed reply with nothing in it is ordinarily a failure, to be tried
//! again or sent to another provider. A caller whose request asks for
//! nothing more than silence says so here, and an adapter then settles the
//! empty reply as the completion it is. Like [`crate::withdrawal`], this
//! follows the call onto the tasks its layers run on.

use std::future::Future;
use std::pin::Pin;

use futures::Stream;
use swage_core::StreamChunk;

tokio::task_local! {
    static TAKEN: bool;
}

/// The stream `make` opens, for a caller that takes an empty reply for an
/// answer where `taken` says so.
///
/// Said again at every poll, because a wrapper may open the stream beneath
/// it only once it is read.
pub fn taken_where(
    taken: bool,
    make: impl FnOnce() -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>>,
) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
    let mut stream = TAKEN.sync_scope(taken, make);
    Box::pin(futures::stream::poll_fn(move |cx| {
        TAKEN.sync_scope(taken, || stream.as_mut().poll_next(cx))
    }))
}

/// Whether the call running on this task may be answered with silence.
pub(crate) fn is_taken() -> bool {
    TAKEN.try_with(|taken| *taken).unwrap_or(false)
}

/// Run `future` as part of a call answered the same way as `taken` says.
pub(crate) fn within<F: Future>(taken: bool, future: F) -> impl Future<Output = F::Output> {
    TAKEN.scope(taken, future)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use futures::StreamExt;
    use swage_core::{FinishReason, StreamChunk};

    use super::*;
    use crate::anthropic::AnthropicProvider;
    use crate::openai::OpenAiProvider;
    use crate::provider::{LlmProvider, ProviderConfig};
    use crate::retry::{RetryConfig, RetryProvider};
    use crate::test_support::{empty_completion_request, serve_sse_once};

    /// Each endpoint answers once, so a reply taken for a failure and tried
    /// again could not end this way.
    #[tokio::test]
    async fn silence_is_an_answer_where_the_caller_takes_it() {
        let anthropic = serve_sse_once(
            concat!(
                "event: message_delta\n",
                r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}}"#,
                "\n\nevent: message_stop\n",
                r#"data: {"type":"message_stop"}"#,
                "\n\n",
            )
            .to_owned(),
        );
        let openai = serve_sse_once(
            concat!(
                r#"data: {"choices":[{"delta":{"content":""},"finish_reason":"stop"}]}"#,
                "\n\ndata: [DONE]\n\n",
            )
            .to_owned(),
        );
        let config = |url: String| ProviderConfig::new("key", "model", url);
        let adapters: [Box<dyn LlmProvider>; 2] = [
            Box::new(AnthropicProvider::from_config(config(anthropic.base_url()))),
            Box::new(OpenAiProvider::from_config(config(openai.base_url()))),
        ];
        for adapter in adapters {
            let retrying = RetryProvider::new_erased(
                adapter,
                RetryConfig {
                    max_retries: 1,
                    initial_backoff: Duration::ZERO,
                    max_backoff: Duration::ZERO,
                },
            );
            let chunks: Vec<_> = taken_where(true, || retrying.stream(empty_completion_request()))
                .collect()
                .await;
            assert_eq!(
                chunks.last(),
                Some(&StreamChunk::Done {
                    finish_reason: Some(FinishReason::Stop)
                }),
                "{chunks:?}"
            );
        }
    }
}
