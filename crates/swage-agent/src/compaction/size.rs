use crate::CompactionThreshold;
use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
use swage_core::{ChatMessage, CompletionRequest, ContentPart, ProviderError};
use swage_provider::LlmProvider;

/// Byte-equivalent allowance for provider framing around each text message.
///
/// The fast path only applies to text-only messages with no tool payloads.
/// Sixteen bytes per message leaves room for roles and provider framing while
/// keeping clearly small contexts off the counting endpoint.
const PER_MESSAGE_TOKEN_OVERHEAD_BYTES: u64 = 16;

/// Whether the model a context is measured for is sent the reasoning a step
/// supplied on its messages. A model that does not accept supplied
/// reasoning is sent none, so it takes no room in what is measured and
/// never costs the conversation history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuppliedReasoning {
    Sent,
    LeftOut,
}

impl SuppliedReasoning {
    /// As the model's own answer to whether it accepts supplied reasoning.
    pub fn for_model(accepts: bool) -> Self {
        if accepts { Self::Sent } else { Self::LeftOut }
    }

    /// `messages` as the model receives them.
    fn as_sent(self, messages: &[ChatMessage]) -> std::borrow::Cow<'_, [ChatMessage]> {
        if self == Self::Sent
            || messages
                .iter()
                .all(|message| message.supplied_reasoning().is_none())
        {
            return std::borrow::Cow::Borrowed(messages);
        }
        std::borrow::Cow::Owned(
            messages
                .iter()
                .map(|message| message.clone().with_supplied_reasoning(None))
                .collect(),
        )
    }
}

/// Result of checking a prompt against its compaction threshold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThresholdEvaluation {
    pub exceeds: bool,
    pub native_breach: bool,
}

/// Check whether the message history exceeds the compaction threshold for the
/// model that will receive the completion, measured as that model receives
/// it (`supplied`).
///
/// `threshold_known_exceeded` preserves a previously established native-token
/// breach if a later provider count is unavailable, unless the current
/// text-only prompt has a byte upper bound within the threshold. Estimate-only
/// breaches do not set that flag and continue to fall back to the local estimate.
/// A failed key stops the turn here, before another request can use it.
pub async fn exceeds_threshold_with_model(
    messages: &[ChatMessage],
    threshold: &CompactionThreshold,
    provider: &dyn LlmProvider,
    model: Option<&str>,
    supplied: SuppliedReasoning,
    threshold_known_exceeded: bool,
) -> Result<ThresholdEvaluation, ProviderError> {
    let request = CompletionRequest {
        messages: supplied.as_sent(messages).into_owned(),
        model: model.map(str::to_owned),
        effort: None,
        max_tokens: None,
        temperature: None,
        stop_sequences: None,
        metadata: None,
        tool_definitions: vec![],
    };
    if let CompactionThreshold::MessageCount(count) = threshold {
        return Ok(ThresholdEvaluation {
            exceeds: messages.len() > *count as usize,
            native_breach: false,
        });
    }
    let CompactionThreshold::TokenCount(limit) = threshold else {
        unreachable!()
    };
    let size = measure(&request, provider, *limit, true).await?;
    Ok(ThresholdEvaluation {
        exceeds: size.tokens > *limit || (threshold_known_exceeded && !size.confirmed),
        native_breach: if size.confirmed {
            size.tokens > *limit
        } else {
            threshold_known_exceeded
        },
    })
}

pub(super) struct Size {
    pub tokens: u64,
    pub confirmed: bool,
}

impl Size {
    /// Estimate a part of a request in the same units as its first count.
    pub(super) fn scaled(&self, part: u64, whole: u64) -> u64 {
        self.tokens.saturating_mul(part) / whole.max(1)
    }
}

/// Measure the same tools, output rules, reasoning and media the model gets.
/// A cheap upper bound avoids a network round trip for short requests.
pub(super) async fn measure(
    request: &CompletionRequest,
    provider: &dyn LlmProvider,
    limit: u64,
    accepts: bool,
) -> Result<Size, ProviderError> {
    let messages = SuppliedReasoning::for_model(accepts).as_sent(&request.messages);
    let tools = tools_text(request);
    let small = token_count_byte_upper_bound(&messages)
        .is_some_and(|n| n.saturating_add(tools.len() as u64) <= limit);
    if !small {
        let adjusted;
        let counting = match &messages {
            std::borrow::Cow::Borrowed(_) => request,
            std::borrow::Cow::Owned(filtered) => {
                adjusted = CompletionRequest {
                    messages: filtered.clone(),
                    ..request.clone()
                };
                &adjusted
            }
        };
        match provider.count_tokens(counting).await {
            Ok(Some(tokens)) => {
                return Ok(Size {
                    tokens,
                    confirmed: true,
                });
            }
            Err(error) if error.is_key_failure() => return Err(error),
            _ => {}
        }
    }
    Ok(Size {
        tokens: estimated(request, &messages, &tools, provider),
        confirmed: small,
    })
}

/// The size of `request` by the local tokeniser alone, for setting one
/// request beside another.
pub(super) fn estimate(
    request: &CompletionRequest,
    provider: &dyn LlmProvider,
    accepts: bool,
) -> u64 {
    let messages = SuppliedReasoning::for_model(accepts).as_sent(&request.messages);
    estimated(request, &messages, &tools_text(request), provider)
}

fn tools_text(request: &CompletionRequest) -> String {
    if request.tool_definitions.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&request.tool_definitions).expect("JSON tool definitions")
    }
}

fn estimated(
    request: &CompletionRequest,
    messages: &[ChatMessage],
    tools: &str,
    provider: &dyn LlmProvider,
) -> u64 {
    let codec = TiktokenTokeniser::new(
        request
            .model
            .as_deref()
            .unwrap_or_else(|| provider.model_id()),
    );
    (codec.count_messages(messages) + codec.count_text(tools)) as u64
}

/// Return a safe byte upper bound for a text-only prompt.
///
/// A BPE token occupies at least one byte. Image, tool and reasoning
/// payloads, replayed or supplied, have provider-specific token costs outside
/// this bound, so they deliberately bypass the fast path and are counted by
/// the provider instead.
fn token_count_byte_upper_bound(messages: &[ChatMessage]) -> Option<u64> {
    messages.iter().try_fold(0_u64, |total, message| {
        if message.tool_calls().is_some()
            || message.tool_replay().is_some()
            || !message.reasoning().is_empty()
            || message.supplied_reasoning().is_some()
        {
            return None;
        }

        let text_bytes = message.content().iter().try_fold(0_u64, |sum, part| {
            let ContentPart::Text { text } = part else {
                return None;
            };
            Some(sum.saturating_add(text.len() as u64))
        })?;

        Some(
            total
                .saturating_add(text_bytes)
                .saturating_add(PER_MESSAGE_TOKEN_OVERHEAD_BYTES),
        )
    })
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use futures::Stream;

    use swage_core::{
        CompletionRequest, CompletionResponse, ProviderError, Role, StreamChunk,
        ToolCompletionRequest, ToolCompletionResponse, ToolReplayPart,
    };
    use swage_provider::LlmProvider;

    use super::*;
    use crate::config::CompactionThreshold;
    #[derive(Clone, Copy)]
    enum CountOutcome {
        Count(u64),
        Unavailable,
        Failed,
    }

    /// Count-only provider that captures the exact request it receives.
    struct CapturingCountProvider {
        outcome: CountOutcome,
        count_requests: Mutex<Vec<CompletionRequest>>,
    }

    impl CapturingCountProvider {
        fn new(outcome: CountOutcome) -> Arc<Self> {
            Arc::new(Self {
                outcome,
                count_requests: Mutex::new(Vec::new()),
            })
        }
    }

    #[async_trait]
    impl LlmProvider for CapturingCountProvider {
        fn model_id(&self) -> &str {
            "counting-model"
        }

        async fn count_tokens(
            &self,
            request: &CompletionRequest,
        ) -> Result<Option<u64>, ProviderError> {
            self.count_requests
                .lock()
                .expect("count request lock")
                .push(request.clone());
            match self.outcome {
                CountOutcome::Count(count) => Ok(Some(count)),
                CountOutcome::Unavailable => Ok(None),
                CountOutcome::Failed => Err(ProviderError::InvalidResponse(
                    "counting unavailable in test".into(),
                )),
            }
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("count-only provider")
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("count-only provider")
        }

        fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            unreachable!("count-only provider")
        }
    }

    // Helpers
    // -----------------------------------------------------------------------

    fn text_msg(role: Role, text: &str) -> ChatMessage {
        ChatMessage::new(role, text)
    }

    #[test]
    fn replayed_reasoning_counts_towards_the_estimate_and_skips_the_byte_bound() {
        let reply = text_msg(Role::Assistant, "Counted.");
        let reasoning = swage_core::NativeReasoning {
            format: swage_core::NativeReasoningFormat::OpenaiResponses,
            provider: "house".into(),
            model: "reasoning-model".into(),
            item: serde_json::json!({"type": "reasoning", "encrypted_content": "x".repeat(4000)}),
        };
        let with_reasoning = reply.clone().with_reasoning(vec![reasoning]);
        assert_eq!(
            TiktokenTokeniser::new("").count_messages(std::slice::from_ref(&with_reasoning)),
            TiktokenTokeniser::new("").count_messages(std::slice::from_ref(&reply))
                + with_reasoning.reasoning_token_estimate()
        );
        assert!(token_count_byte_upper_bound(&[reply]).is_some());
        assert_eq!(token_count_byte_upper_bound(&[with_reasoning]), None);
    }

    /// A tool round's calls and results are what a request carries of it,
    /// so where the provider counts nothing they are what the estimate
    /// reads: a conversation whose bulk is tool output passes a token
    /// threshold as it would were the same text in its content.
    #[tokio::test]
    async fn tool_calls_and_results_count_where_the_provider_counts_nothing() {
        let output = "x".repeat(4000);
        let round = vec![
            ChatMessage::with_tool_replay(
                Role::Assistant,
                vec![ToolReplayPart::ToolCall {
                    call_id: "call-1".into(),
                    name: "read_file".into(),
                    arguments: serde_json::json!({"path": "notes.txt"}),
                }],
            ),
            ChatMessage::with_tool_replay(
                Role::User,
                vec![ToolReplayPart::ToolResult {
                    call_id: "call-1".into(),
                    content: output.clone(),
                    is_error: false,
                    images: Vec::new(),
                }],
            ),
        ];
        assert!(
            TiktokenTokeniser::new("").count_messages(&round)
                >= TiktokenTokeniser::new("").count_messages(&[text_msg(Role::User, &output)]),
            "a result counts at least what the same text as content does"
        );
        for outcome in [CountOutcome::Unavailable, CountOutcome::Failed] {
            let provider = CapturingCountProvider::new(outcome);
            let evaluation = exceeds_threshold_with_model(
                &round,
                &CompactionThreshold::TokenCount(500),
                provider.as_ref(),
                None,
                SuppliedReasoning::LeftOut,
                false,
            )
            .await
            .unwrap();
            assert!(evaluation.exceeds, "1000 estimated tokens pass 500");
            assert!(!evaluation.native_breach);
        }
    }

    #[test]
    fn supplied_reasoning_counts_towards_the_estimate_and_skips_the_byte_bound() {
        let reply = text_msg(Role::Assistant, "Counted.");
        let supplied = reply
            .clone()
            .with_supplied_reasoning(Some("x".repeat(4000)));
        assert_eq!(
            TiktokenTokeniser::new("").count_messages(std::slice::from_ref(&supplied)),
            TiktokenTokeniser::new("").count_messages(std::slice::from_ref(&reply)) + 1000
        );
        assert!(token_count_byte_upper_bound(&[reply]).is_some());
        assert_eq!(token_count_byte_upper_bound(&[supplied]), None);
    }

    /// Reasoning a step supplied for a model that does not accept it is left
    /// out of the request, so it neither crosses the threshold nor compacts
    /// history; where the model accepts it, it counts.
    #[tokio::test]
    async fn supplied_reasoning_the_model_is_not_sent_compacts_nothing() {
        let messages = vec![
            text_msg(Role::User, "one"),
            text_msg(Role::Assistant, "two").with_supplied_reasoning(Some("x".repeat(16_000))),
            text_msg(Role::User, "three"),
            text_msg(Role::Assistant, "four"),
            text_msg(Role::User, "five"),
        ];
        let threshold = CompactionThreshold::TokenCount(1000);
        let estimated = CapturingCountProvider::new(CountOutcome::Unavailable);
        for (supplied, exceeds) in [
            (SuppliedReasoning::LeftOut, false),
            (SuppliedReasoning::Sent, true),
        ] {
            assert_eq!(
                exceeds_threshold_with_model(
                    &messages,
                    &threshold,
                    estimated.as_ref(),
                    None,
                    supplied,
                    false,
                )
                .await
                .unwrap()
                .exceeds,
                exceeds,
                "{supplied:?}"
            );
        }
        let counted = CapturingCountProvider::new(CountOutcome::Count(10));
        exceeds_threshold_with_model(
            &messages,
            &CompactionThreshold::TokenCount(50),
            counted.as_ref(),
            None,
            SuppliedReasoning::LeftOut,
            false,
        )
        .await
        .unwrap();
        let counted = counted.count_requests.lock().unwrap();
        assert_eq!(counted.len(), 1);
        assert!(
            counted.iter().all(|request| request
                .messages
                .iter()
                .all(|message| message.supplied_reasoning().is_none())),
            "the count was asked with the reasoning left out"
        );
    }

    #[tokio::test]
    async fn below_message_count_threshold_returns_false() {
        let messages = vec![
            text_msg(Role::User, "hello"),
            text_msg(Role::Assistant, "hi there"),
        ];
        let provider = CapturingCountProvider::new(CountOutcome::Count(0));

        assert!(
            !exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::MessageCount(5),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
    }

    #[tokio::test]
    async fn at_message_count_threshold_returns_false() {
        // len == threshold is NOT exceeding (strictly greater than).
        let messages = vec![
            text_msg(Role::User, "a"),
            text_msg(Role::User, "b"),
            text_msg(Role::User, "c"),
        ];
        let provider = CapturingCountProvider::new(CountOutcome::Count(0));

        assert!(
            !exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::MessageCount(3),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
    }

    #[tokio::test]
    async fn above_message_count_threshold_returns_true() {
        let messages = vec![
            text_msg(Role::User, "a"),
            text_msg(Role::User, "b"),
            text_msg(Role::User, "c"),
            text_msg(Role::User, "d"),
        ];
        let provider = CapturingCountProvider::new(CountOutcome::Count(0));

        assert!(
            exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::MessageCount(3),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
    }

    #[tokio::test]
    async fn token_count_threshold_based_on_char_estimate() {
        // "hello world" = 11 chars -> ~2 tokens (11/4 = 2). Threshold of 1
        // should exceed; threshold of 10 should not.
        let messages = vec![text_msg(Role::User, "hello world")];
        let provider = CapturingCountProvider::new(CountOutcome::Unavailable);

        assert!(
            exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::TokenCount(1),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
        assert!(
            !exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::TokenCount(10),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );

        // The estimate sums all characters before dividing. Three short
        // messages therefore contain an estimated two tokens (9/4), rather
        // than zero tokens from flooring each message independently.
        let short_messages = vec![
            text_msg(Role::User, "abc"),
            text_msg(Role::Assistant, "abc"),
            text_msg(Role::User, "abc"),
        ];
        assert!(
            exceeds_threshold_with_model(
                &short_messages,
                &CompactionThreshold::TokenCount(1),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
    }

    #[tokio::test]
    async fn message_count_threshold_is_unchanged_and_never_counts() {
        let messages = vec![
            text_msg(Role::User, "hello"),
            text_msg(Role::Assistant, "hi there"),
        ];
        let provider = CapturingCountProvider::new(CountOutcome::Count(0));

        assert!(
            exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::MessageCount(1),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
        assert!(
            provider
                .count_requests
                .lock()
                .expect("count request lock")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn byte_bound_screen_skips_provider_counting() {
        let messages = vec![text_msg(Role::User, "small")];
        let provider = CapturingCountProvider::new(CountOutcome::Count(999));

        assert!(
            !exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::TokenCount(100),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
        assert!(
            provider
                .count_requests
                .lock()
                .expect("count request lock")
                .is_empty()
        );
    }

    #[tokio::test]
    async fn token_count_uses_provider_request_and_decision_over_estimate() {
        // Eight characters estimate to two tokens, below this threshold; the
        // provider's real count is five, so the result proves it was consulted.
        let messages = vec![text_msg(Role::User, "abcdefgh")];
        let provider = CapturingCountProvider::new(CountOutcome::Count(5));

        assert!(
            exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::TokenCount(4),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );

        let requests = provider.count_requests.lock().expect("count request lock");
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.messages, messages);
        assert!(request.model.is_none());
        assert!(request.effort.is_none());
        assert!(request.max_tokens.is_none());
        assert!(request.temperature.is_none());
        assert!(request.stop_sequences.is_none());
        assert!(request.metadata.is_none());
        assert!(request.tool_definitions.is_empty());
    }

    #[tokio::test]
    async fn unavailable_provider_counting_falls_back_to_estimate() {
        let messages = vec![text_msg(Role::User, "abcdefgh")];
        let provider = CapturingCountProvider::new(CountOutcome::Unavailable);

        assert!(
            exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::TokenCount(1),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
        assert_eq!(
            provider
                .count_requests
                .lock()
                .expect("count request lock")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn failed_provider_counting_falls_back_to_estimate() {
        let messages = vec![text_msg(Role::User, "abcdefgh")];
        let provider = CapturingCountProvider::new(CountOutcome::Failed);

        assert!(
            exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::TokenCount(1),
                provider.as_ref(),
                None,
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
        assert_eq!(
            provider
                .count_requests
                .lock()
                .expect("count request lock")
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn counting_uses_the_selected_completion_model() {
        let messages = vec![text_msg(Role::User, "abcdefgh")];
        let provider = CapturingCountProvider::new(CountOutcome::Count(10));

        assert!(
            exceeds_threshold_with_model(
                &messages,
                &CompactionThreshold::TokenCount(1),
                provider.as_ref(),
                Some("selected-completion-model"),
                SuppliedReasoning::Sent,
                false,
            )
            .await
            .unwrap()
            .exceeds
        );
        let requests = provider.count_requests.lock().expect("count request lock");
        assert_eq!(
            requests[0].model.as_deref(),
            Some("selected-completion-model")
        );
    }
}
