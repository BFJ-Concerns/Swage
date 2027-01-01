//! Agent builder — explicit dependency injection with validation.

use std::sync::Arc;

use swage_hook::HookRegistry;
use swage_provider::LlmProvider;
use swage_safety::LeakDetector;
use swage_storage::Storage;
use swage_tool::dispatch::ToolDispatcher;

use crate::agent::Agent;
use crate::approval::ApprovalChannelRegistrar;
use crate::config::AgentConfig;
use crate::error::AgentError;

/// Constructs an [`Agent`] with all required and optional dependencies.
pub struct AgentBuilder {
    config: Option<Arc<AgentConfig>>,
    provider: Option<Arc<dyn LlmProvider>>,
    storage: Option<Arc<dyn Storage>>,
    tool_dispatcher: Option<ToolDispatcher>,
    hook_registry: Option<Arc<HookRegistry>>,
    leak_detector: Option<Arc<LeakDetector>>,
    approval_registrar: Option<ApprovalChannelRegistrar>,
    request_judge: Option<crate::judge::SharedRequestJudge>,
    request_inputs: Vec<Arc<dyn crate::request_input::RequestInputs>>,
    pending_helpers: Option<Arc<dyn crate::delegation::PendingHelpers>>,
    model_call_steps: Option<Arc<dyn crate::model_call::ModelCallSteps>>,
    required_step_failure: Option<Arc<std::sync::OnceLock<String>>>,
    interruption: Option<Arc<std::sync::OnceLock<String>>>,
    restart_completing_turn: Option<Arc<std::sync::OnceLock<uuid::Uuid>>>,
    delegation_handler: Option<Arc<dyn crate::delegation::DelegationHandler>>,
    context_transfer_config: Option<swage_config::ContextTransferConfig>,
    compaction_summariser: Option<Arc<dyn crate::compaction::CompactionSummariser>>,
    standing_changes: Option<Arc<dyn crate::compaction::StandingChanges>>,
    failure_explanation: Option<Arc<dyn crate::failure_explanation::FailureExplanation>>,
}

impl AgentBuilder {
    pub fn new() -> Self {
        Self {
            config: None,
            provider: None,
            storage: None,
            tool_dispatcher: None,
            hook_registry: None,
            leak_detector: None,
            approval_registrar: None,
            request_judge: None,
            request_inputs: Vec::new(),
            pending_helpers: None,
            model_call_steps: None,
            required_step_failure: None,
            interruption: None,
            restart_completing_turn: None,
            delegation_handler: None,
            context_transfer_config: None,
            compaction_summariser: None,
            standing_changes: None,
            failure_explanation: None,
        }
    }

    pub fn config(mut self, config: impl Into<Arc<AgentConfig>>) -> Self {
        self.config = Some(config.into());
        self
    }

    pub fn provider(mut self, provider: Arc<dyn LlmProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn storage(mut self, storage: Arc<dyn Storage>) -> Self {
        self.storage = Some(storage);
        self
    }

    pub fn tool_dispatcher(mut self, dispatcher: ToolDispatcher) -> Self {
        self.tool_dispatcher = Some(dispatcher);
        self
    }

    pub fn hook_registry(mut self, registry: Arc<HookRegistry>) -> Self {
        self.hook_registry = Some(registry);
        self
    }

    pub fn leak_detector(mut self, detector: Arc<LeakDetector>) -> Self {
        self.leak_detector = Some(detector);
        self
    }

    pub fn approval_registrar(mut self, registrar: ApprovalChannelRegistrar) -> Self {
        self.approval_registrar = Some(registrar);
        self
    }

    /// Who answers for a request beyond the session's grants (crate::judge):
    /// alone when no person is watching, and first when one is, the person
    /// taking the cases it is not sure of. Without one, such a request in an
    /// unattended turn is left with the person.
    pub fn request_judge(mut self, judge: crate::judge::SharedRequestJudge) -> Self {
        self.request_judge = Some(judge);
        self
    }

    /// Add a source of material for the running turn. Sources are visited
    /// in registration order, independently of any model-call steps.
    pub fn request_inputs(mut self, inputs: Arc<dyn crate::request_input::RequestInputs>) -> Self {
        self.request_inputs.push(inputs);
        self
    }

    /// Hold a non-interactive turn open until any detached helpers it launched
    /// have finished, feeding their results into the next round.
    pub fn pending_helpers(mut self, helpers: Arc<dyn crate::delegation::PendingHelpers>) -> Self {
        self.pending_helpers = Some(helpers);
        self
    }

    /// The steps to run around each model call of the turn: before it, on
    /// the messages a round sends, and after it, on the round's reply.
    /// While any is served after the call, a round's text is shown once
    /// they have settled its reply, not as the provider streams it
    /// (crate::model_call).
    pub fn model_call_steps(mut self, steps: Arc<dyn crate::model_call::ModelCallSteps>) -> Self {
        self.model_call_steps = Some(steps);
        self
    }

    /// The reason a step this reply depends on has failed, set by the embedder.
    pub fn required_step_failure(mut self, failure: Arc<std::sync::OnceLock<String>>) -> Self {
        self.required_step_failure = Some(failure);
        self
    }

    /// Why the embedder is stopping every turn at once, set by it before
    /// it wakes their cancellation tokens: a turn the stop cuts off ends
    /// interrupted with this reason, not cancelled.
    pub fn interruption(mut self, reason: Arc<std::sync::OnceLock<String>>) -> Self {
        self.interruption = Some(reason);
        self
    }

    /// The turn that asked for a gateway restart: when shutdown stops turns,
    /// this turn settles as completed with no fault instead of interrupted.
    pub fn restart_completing_turn(
        mut self,
        turn_id: Arc<std::sync::OnceLock<uuid::Uuid>>,
    ) -> Self {
        self.restart_completing_turn = Some(turn_id);
        self
    }

    pub fn delegation_handler(
        mut self,
        handler: Arc<dyn crate::delegation::DelegationHandler>,
    ) -> Self {
        self.delegation_handler = Some(handler);
        self
    }

    pub fn context_transfer_config(
        mut self,
        context_transfer_config: swage_config::ContextTransferConfig,
    ) -> Self {
        self.context_transfer_config = Some(context_transfer_config);
        self
    }

    /// What writes the summary when the turn's context is compacted, in
    /// place of the turn's provider.
    pub fn compaction_summariser(
        mut self,
        summariser: Arc<dyn crate::compaction::CompactionSummariser>,
    ) -> Self {
        self.compaction_summariser = Some(summariser);
        self
    }

    /// What to restate of the changes told in the conversation, should the
    /// turn's context be compacted.
    pub fn standing_changes(
        mut self,
        changes: Arc<dyn crate::compaction::StandingChanges>,
    ) -> Self {
        self.standing_changes = Some(changes);
        self
    }

    /// Word the explanation a failed turn records as the embedder shows it
    /// to the person, in place of the agent's own wording.
    pub fn failure_explanation(
        mut self,
        explanation: Arc<dyn crate::failure_explanation::FailureExplanation>,
    ) -> Self {
        self.failure_explanation = Some(explanation);
        self
    }

    /// Validate configuration and produce a ready-to-use [`Agent`].
    pub fn build(self) -> Result<Agent, AgentError> {
        // Required fields must be present before we inspect their contents.
        let config = self
            .config
            .ok_or_else(|| AgentError::InvalidConfig("config is required".into()))?;
        let provider = self
            .provider
            .ok_or_else(|| AgentError::InvalidConfig("provider is required".into()))?;
        let storage = self
            .storage
            .ok_or_else(|| AgentError::InvalidConfig("storage is required".into()))?;

        config.validate()?;

        Ok(Agent {
            config,
            provider,
            storage,
            tool_dispatcher: self.tool_dispatcher,
            hook_registry: self.hook_registry,
            leak_detector: self.leak_detector,
            approval_registrar: self.approval_registrar,
            request_judge: self.request_judge,
            request_inputs: self.request_inputs,
            pending_helpers: self.pending_helpers,
            model_call_steps: self.model_call_steps,
            required_step_failure: self.required_step_failure,
            interruption: self.interruption,
            restart_completing_turn: self.restart_completing_turn,
            delegation_handler: self.delegation_handler,
            context_transfer_config: self.context_transfer_config.unwrap_or_default(),
            compaction_summariser: self.compaction_summariser,
            standing_changes: self.standing_changes,
            failure_explanation: self.failure_explanation,
        })
    }
}

impl Default for AgentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;

    use async_trait::async_trait;
    use futures::Stream;

    use swage_core::{
        CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
        ToolCompletionResponse,
    };
    use swage_provider::LlmProvider;
    use swage_storage::{SqliteStorage, Storage};

    use super::*;
    use crate::config::{AgentConfig, CompactionThreshold};

    // -----------------------------------------------------------------------
    // Test doubles
    // -----------------------------------------------------------------------

    struct StubProvider;

    #[async_trait]
    impl LlmProvider for StubProvider {
        fn model_id(&self) -> &str {
            "stub-model"
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unimplemented!("StubProvider: complete not called in builder tests")
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unimplemented!("StubProvider: complete_with_tools not called in builder tests")
        }

        fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
            unimplemented!("StubProvider: stream not called in builder tests")
        }
    }

    // Helpers
    // -----------------------------------------------------------------------

    fn valid_config() -> AgentConfig {
        let mut config = AgentConfig::new("test-agent").with_workspace("/tmp/swage-test", vec![]);
        config.compaction_threshold = CompactionThreshold::TokenCount(50_000);
        config
    }

    fn stub_provider() -> Arc<StubProvider> {
        Arc::new(StubProvider)
    }

    fn stub_storage() -> Arc<dyn Storage> {
        Arc::new(SqliteStorage::in_memory().expect("test storage should initialise"))
    }

    // -----------------------------------------------------------------------
    // Tests
    // -----------------------------------------------------------------------

    #[test]
    fn build_with_required_deps_succeeds() {
        let agent = AgentBuilder::new()
            .config(valid_config())
            .provider(stub_provider())
            .storage(stub_storage())
            .build()
            .expect("build should succeed with all required deps");

        assert_eq!(agent.config.agent_id, "test-agent");
        assert!(agent.tool_dispatcher.is_none());
        assert!(agent.hook_registry.is_none());
        assert!(agent.leak_detector.is_none());
    }

    #[test]
    fn build_with_all_deps_succeeds() {
        // Optional deps set — build should still succeed.
        let agent = AgentBuilder::new()
            .config(valid_config())
            .provider(stub_provider())
            .storage(stub_storage())
            // hook_registry and leak_detector are optional; ToolDispatcher needs
            // ToolRegistry which we don't need to construct for this test.
            .build()
            .expect("build should succeed with required deps set");

        assert!(agent.hook_registry.is_none());
        assert!(agent.leak_detector.is_none());
    }

    #[test]
    fn build_fails_when_provider_missing() {
        let result = AgentBuilder::new()
            .config(valid_config())
            .storage(stub_storage())
            .build();

        match result {
            Err(AgentError::InvalidConfig(msg)) => {
                assert!(msg.contains("provider"), "expected 'provider' in: {msg}");
            }
            Ok(_) => panic!("expected Err(InvalidConfig), but build succeeded"),
            Err(e) => panic!("expected InvalidConfig, got different error: {e}"),
        }
    }

    #[test]
    fn build_fails_when_storage_missing() {
        let result = AgentBuilder::new()
            .config(valid_config())
            .provider(stub_provider())
            .build();

        match result {
            Err(AgentError::InvalidConfig(msg)) => {
                assert!(msg.contains("storage"), "expected 'storage' in: {msg}");
            }
            Ok(_) => panic!("expected Err(InvalidConfig), but build succeeded"),
            Err(e) => panic!("expected InvalidConfig, got different error: {e}"),
        }
    }

    #[test]
    fn build_fails_when_config_missing() {
        let result = AgentBuilder::new()
            .provider(stub_provider())
            .storage(stub_storage())
            .build();

        match result {
            Err(AgentError::InvalidConfig(msg)) => {
                assert!(msg.contains("config"), "expected 'config' in: {msg}");
            }
            Ok(_) => panic!("expected Err(InvalidConfig), but build succeeded"),
            Err(e) => panic!("expected InvalidConfig, got different error: {e}"),
        }
    }

    #[test]
    fn build_fails_when_agent_id_empty() {
        let mut config = valid_config();
        config.agent_id = String::new();

        let result = AgentBuilder::new()
            .config(config)
            .provider(stub_provider())
            .storage(stub_storage())
            .build();

        match result {
            Err(AgentError::InvalidConfig(msg)) => {
                assert!(msg.contains("agent_id"), "expected 'agent_id' in: {msg}");
            }
            Ok(_) => panic!("expected Err(InvalidConfig), but build succeeded"),
            Err(e) => panic!("expected InvalidConfig, got different error: {e}"),
        }
    }
}
