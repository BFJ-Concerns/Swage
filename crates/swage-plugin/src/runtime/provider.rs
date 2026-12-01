//! Isolate translations used by a host implementing `LlmProvider`. Calls
//! carry no session host. The endpoint request belongs to the caller's
//! cancellable provider future or stream, outside the isolate queue.

use serde_json::Value;
use swage_core::CompletionRequest;
use swage_protocol::client::settings::DiscoveredModel;
use swage_protocol::plugin::provider::{ProviderInput, ProviderReply};

use super::{InvocationKind, PluginError, PluginRuntime};

impl PluginRuntime {
    /// Decode the configured endpoint's model catalogue for ordinary discovery.
    pub async fn provider_models(
        &self,
        name: &str,
        body: &Value,
    ) -> Result<Vec<DiscoveredModel>, PluginError> {
        self.invoke(InvocationKind::ProviderModels, name, body, None)
            .await
    }

    /// Prepare one attempt's body once. The host sends this value and records
    /// its redacted snapshot. Re-running a stateful script to reconstruct an
    /// attempt could produce a different body.
    pub async fn provider_request(
        &self,
        name: &str,
        default_model: &str,
        request: &CompletionRequest,
    ) -> Result<Value, PluginError> {
        let input = ProviderInput {
            model: request.model.as_deref().unwrap_or(default_model).to_owned(),
            messages: request
                .messages
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<_, _>>()
                .map_err(|error| PluginError::Engine(error.to_string()))?,
            tool_definitions: request.tool_definitions.clone(),
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            stop_sequences: request.stop_sequences.clone(),
            effort: request.effort.as_ref().map(|effort| effort.control),
            metadata: request.metadata.clone(),
        };
        self.invoke(InvocationKind::ProviderRequest, name, &input, None)
            .await
    }

    /// Decode one endpoint reply. The host feeds its output and accounting
    /// into the selected LlmProvider's normal turn stream.
    pub async fn provider_reply(
        &self,
        name: &str,
        body: &Value,
    ) -> Result<ProviderReply, PluginError> {
        self.invoke(InvocationKind::ProviderReply, name, body, None)
            .await
    }
}
