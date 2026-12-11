//! Isolate translations used by a host implementing `LlmProvider`. Calls
//! carry no session context. The endpoint request belongs to the caller's
//! cancellable provider future or stream, outside the isolate queue.
//!
//! # The settings a translation is given
//!
//! A completion round is for one model of the catalogue, and its two
//! translations, `request` and `reply`, are both given the settings saved
//! for that model's catalogue key: the caller names the round once, as an
//! [`AdapterRound`], and passes the same one to both. Listing an
//! endpoint's models is for no model, so `models` is given each section's
//! shared values.

use std::sync::Arc;

use serde_json::Value;
use swage_core::CompletionRequest;
use swage_protocol::client::settings::DiscoveredModel;
use swage_protocol::plugin::provider::{ProviderInput, ProviderReply};

use super::{InvocationKind, PluginError, PluginHost, PluginRuntime, SettingsModel};

/// One completion round an adapter translates: the provider the plugin
/// declares, and the catalogue key of the model selected for the round,
/// which is the key Settings saves a model's values under and not the
/// endpoint's own name for the model.
#[derive(Debug, Clone, Copy)]
pub struct AdapterRound<'a> {
    pub provider: &'a str,
    pub catalogue_key: &'a str,
}

impl PluginRuntime {
    /// Decode the configured endpoint's model catalogue for ordinary
    /// discovery. No model is selected, so the handler's settings are each
    /// section's shared values.
    pub async fn provider_models(
        &self,
        name: &str,
        body: &Value,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<Vec<DiscoveredModel>, PluginError> {
        self.invoke(InvocationKind::ProviderModels, name, body, None, host)
            .await
    }

    /// Prepare one attempt's body once. The host sends this value and records
    /// its redacted snapshot. Re-running a stateful script to reconstruct an
    /// attempt could produce a different body.
    pub async fn provider_request(
        &self,
        round: AdapterRound<'_>,
        default_model: &str,
        request: &CompletionRequest,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<Value, PluginError> {
        let input = ProviderInput {
            model: request.model.as_deref().unwrap_or(default_model).to_owned(),
            messages: request
                .messages
                .iter()
                .map(|message| message.as_ref().clone())
                .collect(),
            tool_definitions: request.tool_definitions.clone(),
            max_tokens: request.max_tokens,
            temperature: request.temperature,
            stop_sequences: request.stop_sequences.clone(),
            effort: request.effort.as_ref().map(|effort| effort.control),
            metadata: request.metadata.clone(),
        };
        self.translate(InvocationKind::ProviderRequest, round, &input, host)
            .await
    }

    /// Decode one endpoint reply. The host feeds its output and accounting
    /// into the selected LlmProvider's normal turn stream.
    pub async fn provider_reply(
        &self,
        round: AdapterRound<'_>,
        body: &Value,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<ProviderReply, PluginError> {
        self.translate(InvocationKind::ProviderReply, round, body, host)
            .await
    }

    /// Run one of `round`'s translations under the settings of the model
    /// the round is for.
    async fn translate<T: serde::de::DeserializeOwned>(
        &self,
        kind: InvocationKind,
        round: AdapterRound<'_>,
        input: &impl serde::Serialize,
        host: Option<Arc<dyn PluginHost>>,
    ) -> Result<T, PluginError> {
        self.invoke_with_settings(
            kind,
            round.provider,
            input,
            None,
            SettingsModel::Selected(round.catalogue_key),
            host,
            Arc::default(),
            None,
        )
        .await
    }
}
