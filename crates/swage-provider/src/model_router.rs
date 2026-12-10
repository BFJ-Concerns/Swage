//! One provider handle over several models, each request answered by the
//! model it names.
//!
//! A catalogue of models is served through one handle so that a request can
//! name any of them. [`ModelRouterProvider`] sends each request to the
//! provider configured for the model the request names, or to the lead
//! provider when it names none or one no provider serves, and that provider
//! alone answers: a failure is the request's own, with its own reason, and is
//! never passed to a provider serving a model nobody asked for.

use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use futures::{Stream, StreamExt};
use swage_core::{
    CompletionRequest, CompletionResponse, EffortCapability, ProviderAttemptDestination,
    ProviderError, StreamChunk, ToolCompletionRequest, ToolCompletionResponse,
};

use crate::provider::{CallReport, LlmProvider, chain_route_id};

/// Routes each request to the provider for the model it names.
///
/// Providers keep the order they were given; the first is the lead. A request
/// naming a model goes to the first provider whose `model_id` is that model;
/// any other request goes to the lead. Attempts are recorded under the
/// provider's position, as `FailoverProvider` records them, so a record says
/// which configured provider opened each attempt.
pub struct ModelRouterProvider {
    providers: Vec<Arc<dyn LlmProvider>>,
}

impl ModelRouterProvider {
    /// Route over `lead` and then `others`, in that order.
    pub fn new(
        lead: Arc<dyn LlmProvider>,
        others: impl IntoIterator<Item = Arc<dyn LlmProvider>>,
    ) -> Self {
        let mut providers = vec![lead];
        providers.extend(others);
        Self { providers }
    }

    /// The position of the provider that serves `requested_model`.
    fn slot_for(&self, requested_model: Option<&str>) -> usize {
        requested_model
            .and_then(|model| {
                self.providers
                    .iter()
                    .position(|provider| provider.model_id() == model)
            })
            .unwrap_or(0)
    }

    fn provider_for(&self, requested_model: Option<&str>) -> &Arc<dyn LlmProvider> {
        &self.providers[self.slot_for(requested_model)]
    }
}

#[async_trait]
impl LlmProvider for ModelRouterProvider {
    /// The lead provider's model, which serves a request that names none.
    fn model_id(&self) -> &str {
        self.providers[0].model_id()
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        self.provider_for(Some(model)).effort_capability(model)
    }

    fn output_limit(&self, model: &str) -> Option<u32> {
        self.provider_for(Some(model)).output_limit(model)
    }

    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        self.provider_for(request.model.as_deref())
            .provider_request_snapshot(request, stream)
    }

    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        self.provider_for(request.model.as_deref())
            .provider_request_destination(request, stream)
    }

    fn sends_requests(&self, request: &CompletionRequest) -> bool {
        self.provider_for(request.model.as_deref())
            .sends_requests(request)
    }

    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        self.provider_for(request.model.as_deref())
            .count_tokens(request)
            .await
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.provider_for(request.model.as_deref())
            .complete(request)
            .await
    }

    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.provider_for(request.model.as_deref())
            .complete_with_tools(request)
            .await
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        self.provider_for(request.model.as_deref())
            .complete_reporting(request, report)
            .await
    }

    async fn complete_with_tools_reporting(
        &self,
        request: ToolCompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.provider_for(request.model.as_deref())
            .complete_with_tools_reporting(request, report)
            .await
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let slot = self.slot_for(request.model.as_deref());
        Box::pin(
            self.providers[slot]
                .stream(request)
                .map(move |chunk| match chunk {
                    StreamChunk::ProviderAttempt(mut record) => {
                        record.route_id = chain_route_id(slot, &record.route_id);
                        StreamChunk::ProviderAttempt(record)
                    }
                    chunk => chunk,
                }),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use swage_core::{FinishReason, ProviderAttemptOutcome, ProviderAttemptRecord};

    use super::*;

    /// A provider for one model that fails every request with a transient
    /// error, or answers with its own model's name, and counts its calls.
    struct OneModel {
        model: &'static str,
        fails: bool,
        calls: AtomicUsize,
        seen_models: Mutex<Vec<Option<String>>>,
    }

    impl OneModel {
        fn new(model: &'static str, fails: bool) -> Arc<Self> {
            Arc::new(Self {
                model,
                fails,
                calls: AtomicUsize::new(0),
                seen_models: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }

        fn answer(&self, requested: Option<String>) -> Result<CompletionResponse, ProviderError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.seen_models.lock().unwrap().push(requested);
            if self.fails {
                return Err(ProviderError::Network {
                    provider: "fixture".into(),
                    message: format!("{} is unreachable", self.model),
                });
            }
            Ok(CompletionResponse {
                content: self.model.to_owned(),
                input_tokens: 1,
                output_tokens: 1,
                usage_reported: true,
                finish_reason: FinishReason::Stop,
                provider_stop_reason: None,
                cost: None,
                model: Some(self.model.to_owned()),
            })
        }
    }

    #[async_trait]
    impl LlmProvider for OneModel {
        fn model_id(&self) -> &str {
            self.model
        }

        fn output_limit(&self, _model: &str) -> Option<u32> {
            Some(if self.model == "lead" { 100 } else { 200 })
        }

        async fn complete(
            &self,
            request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            self.answer(request.model)
        }

        async fn complete_with_tools(
            &self,
            request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            self.answer(request.model)
                .map(|response| ToolCompletionResponse {
                    content: response.content,
                    input_tokens: response.input_tokens,
                    output_tokens: response.output_tokens,
                    usage_reported: true,
                    finish_reason: response.finish_reason,
                    cost: None,
                    tool_calls: Vec::new(),
                    model: response.model,
                })
        }

        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            let attempt = StreamChunk::ProviderAttempt(ProviderAttemptRecord {
                id: "attempt".into(),
                round: 0,
                attempt: 1,
                provider: "fixture".into(),
                model_id: self.model.into(),
                route_id: "direct".into(),
                destination: None,
                request: None,
                started_at_ms: 0,
                ended_at_ms: None,
                outcome: ProviderAttemptOutcome::Outstanding,
                usage: None,
                error: None,
            });
            let last = match self.answer(request.model) {
                Ok(response) => StreamChunk::Delta {
                    content: response.content,
                },
                Err(error) => StreamChunk::Error {
                    message: error.to_string(),
                },
            };
            Box::pin(futures::stream::iter(vec![attempt, last]))
        }
    }

    fn request(model: Option<&str>) -> CompletionRequest {
        CompletionRequest {
            effort: None,
            messages: vec![],
            model: model.map(str::to_owned),
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    fn router(lead: &Arc<OneModel>, other: &Arc<OneModel>) -> ModelRouterProvider {
        ModelRouterProvider::new(
            Arc::clone(lead) as Arc<dyn LlmProvider>,
            [Arc::clone(other) as Arc<dyn LlmProvider>],
        )
    }

    #[tokio::test]
    async fn a_request_naming_no_model_fails_on_the_lead_without_trying_another() {
        let lead = OneModel::new("lead", true);
        let other = OneModel::new("other", false);

        let error = router(&lead, &other)
            .complete(request(None))
            .await
            .expect_err("the lead's failure is the request's");

        assert!(error.to_string().contains("lead is unreachable"), "{error}");
        assert_eq!((lead.calls(), other.calls()), (1, 0));
    }

    #[tokio::test]
    async fn a_request_naming_a_model_is_answered_by_that_model_alone() {
        let lead = OneModel::new("lead", false);
        let other = OneModel::new("other", true);
        let router = router(&lead, &other);

        let error = router
            .complete(request(Some("other")))
            .await
            .expect_err("the named model's failure is the request's");
        assert!(
            error.to_string().contains("other is unreachable"),
            "{error}"
        );
        assert_eq!((lead.calls(), other.calls()), (0, 1));
        assert_eq!(router.output_limit("other"), Some(200));
        assert_eq!(router.output_limit("lead"), Some(100));
    }

    #[tokio::test]
    async fn a_request_naming_a_model_nobody_serves_goes_to_the_lead() {
        let lead = OneModel::new("lead", false);
        let other = OneModel::new("other", false);

        let response = router(&lead, &other)
            .complete(request(Some("elsewhere")))
            .await
            .expect("the lead answers");

        assert_eq!(response.content, "lead");
        assert_eq!(
            *lead.seen_models.lock().unwrap(),
            vec![Some("elsewhere".to_owned())]
        );
        assert_eq!(other.calls(), 0);
    }

    #[tokio::test]
    async fn a_failed_stream_ends_with_its_own_error_under_its_slot() {
        let lead = OneModel::new("lead", false);
        let other = OneModel::new("other", true);

        let chunks: Vec<_> = router(&lead, &other)
            .stream(request(Some("other")))
            .collect()
            .await;

        assert!(
            matches!(
                chunks.as_slice(),
                [
                    StreamChunk::ProviderAttempt(record),
                    StreamChunk::Error { message },
                ] if record.route_id == "1" && message.contains("other is unreachable")
            ),
            "{chunks:?}"
        );
        assert_eq!(lead.calls(), 0);
    }

    #[tokio::test]
    async fn a_tool_completion_naming_no_model_goes_to_the_lead_alone() {
        let lead = OneModel::new("lead", true);
        let other = OneModel::new("other", false);

        let result = router(&lead, &other)
            .complete_with_tools(ToolCompletionRequest {
                messages: vec![],
                model: None,
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await;

        assert!(result.is_err());
        assert_eq!((lead.calls(), other.calls()), (1, 0));
    }
}
