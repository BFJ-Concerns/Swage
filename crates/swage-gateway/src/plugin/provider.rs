//! An installed plugin's model provider, as a configured provider entry
//! reaches it.
//!
//! A `plugin` provider entry names its adapter as `<plugin>/<provider>`.
//! The plugin's isolate translates: it reads the endpoint's model listing
//! into the catalogue Settings offers, turns each round's request into the
//! endpoint's body and the endpoint's answer back into ordered output.
//! Everything else is the gateway's, as for a built-in adapter: the address
//! and credential come from the provider entry and the governed secret
//! system, the request is sent by [`swage_provider::TranslatedProvider`]
//! under the turn's cancellation, and the body sent is the one recorded.
//!
//! The adapter is looked up at each call, so an upgrade, a reload after a
//! termination or a change of enablement takes effect at the next round
//! without rebuilding the provider. Enablement is read for the topic of the
//! session the round serves — its own answer where it gave one, the
//! install's otherwise — as for the plugin's tools, slots and hooks. A
//! plugin not installed, not serving or not enabled there serves nothing
//! and sends nothing.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use swage_core::{CompletionRequest, ProviderError};
use swage_plugin::{PluginError, PluginRuntime, ProviderDeclaration};
use swage_protocol::client::settings::DiscoveredModel;
use swage_protocol::plugin::provider::ProviderReply;
use swage_provider::EndpointTranslator;
use swage_storage::store::Storage;
use uuid::Uuid;

use super::{Execution, PluginService};

tokio::task_local! {
    /// The plugin whose invocation is waiting on the completion being
    /// served on this task: its own `complete` host call.
    static WAITING_PLUGIN: String;
}

/// Run `completion` as one `plugin` asked for from inside an invocation.
/// Its invocations run one at a time, so its own adapter could not serve
/// the completion until that invocation ended: the adapter refuses it
/// instead of waiting for ever.
pub(crate) async fn completion_for_plugin<F: std::future::Future>(
    plugin: &str,
    completion: F,
) -> F::Output {
    WAITING_PLUGIN.scope(plugin.to_owned(), completion).await
}

/// The adapter a `plugin` provider entry names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterRef {
    pub plugin: String,
    pub provider: String,
}

impl AdapterRef {
    /// Read `<plugin>/<provider>`; configuration validation refuses any
    /// other form, so `None` here is an entry that did not validate.
    pub fn parse(adapter: &str) -> Option<Self> {
        let (plugin, provider) = adapter.split_once('/')?;
        (!plugin.is_empty() && !provider.is_empty()).then(|| Self {
            plugin: plugin.to_owned(),
            provider: provider.to_owned(),
        })
    }

    fn label(&self) -> String {
        format!("{}/{}", self.plugin, self.provider)
    }
}

impl PluginService {
    /// The isolate and declaration serving `adapter` for a session in
    /// `topic_id` (none: the install's scope), when its plugin is installed,
    /// serving, enabled there, and declares it.
    pub fn provider_adapter(
        &self,
        adapter: &AdapterRef,
        topic_id: Option<Uuid>,
    ) -> Option<(Arc<PluginRuntime>, ProviderDeclaration)> {
        let Execution::Isolate(runtime) = self.execution_of(&adapter.plugin, topic_id)? else {
            return None;
        };
        let declaration = self
            .read()
            .get(&adapter.plugin)?
            .manifest
            .provides
            .providers
            .iter()
            .find(|declared| declared.name == adapter.provider)?
            .clone();
        Some((runtime, declaration))
    }

    /// The declaration of `adapter` while its plugin is installed and
    /// declares it, whatever its enablement: the route a request would take.
    fn provider_declaration(&self, adapter: &AdapterRef) -> Option<ProviderDeclaration> {
        self.read()
            .get(&adapter.plugin)?
            .manifest
            .provides
            .providers
            .iter()
            .find(|declared| declared.name == adapter.provider)
            .cloned()
    }
}

/// Translates through an installed plugin's isolate.
pub struct PluginEndpointTranslator {
    plugins: Arc<PluginService>,
    storage: Arc<dyn Storage>,
    adapter: AdapterRef,
    label: String,
}

impl PluginEndpointTranslator {
    pub fn new(
        plugins: Arc<PluginService>,
        storage: Arc<dyn Storage>,
        adapter: AdapterRef,
    ) -> Self {
        let label = adapter.label();
        Self {
            plugins,
            storage,
            adapter,
            label,
        }
    }

    /// The isolate serving this round, enabled for the topic of the session
    /// the round serves; a call made for no session reads the install's
    /// answer.
    async fn runtime(&self) -> Result<Arc<PluginRuntime>, ProviderError> {
        if WAITING_PLUGIN
            .try_with(|waiting| *waiting == self.adapter.plugin)
            .unwrap_or(false)
        {
            return Err(ProviderError::InvalidConfig {
                message: format!(
                    "the plugin '{}' asked for this completion, so its own adapter '{}' cannot \
                     serve it: the plugin handles one call at a time and is still waiting on \
                     this one",
                    self.adapter.plugin, self.label
                ),
            });
        }
        let topic_id = match swage_provider::attribution::current_attribution() {
            Some(attribution) => self
                .storage
                .get_session(attribution.session_id)
                .await
                .map_err(|error| ProviderError::InvalidConfig {
                    message: format!(
                        "the topic of the session this round serves could not be read, so \
                         the plugin '{}' is not used: {error}",
                        self.adapter.plugin
                    ),
                })?
                .map(|session| session.topic_id),
            None => None,
        };
        self.plugins
            .provider_adapter(&self.adapter, topic_id)
            .map(|(runtime, _)| runtime)
            .ok_or_else(|| unavailable(&self.adapter))
    }

    /// A failed translation, its termination recorded where the isolate
    /// hit a limit.
    async fn failed(&self, step: &str, error: PluginError) -> ProviderError {
        record_if_terminated(self.storage.as_ref(), &self.adapter, step, &error).await;
        ProviderError::ProviderAnomaly(format!(
            "the adapter '{}' could not {step}: {error}",
            self.label
        ))
    }
}

/// Record a termination at the isolate's heap or time limit while the
/// adapter was translating `step`, as for any other door into the plugin,
/// attributed to the session the call serves where there is one.
async fn record_if_terminated(
    storage: &dyn Storage,
    adapter: &AdapterRef,
    step: &str,
    error: &PluginError,
) {
    if let PluginError::Terminated(termination) = error {
        super::record_termination(
            storage,
            swage_provider::attribution::current_attribution()
                .map(|attribution| attribution.session_id),
            &adapter.plugin,
            &adapter.provider,
            termination.reason(),
            serde_json::json!({ "provider": adapter.provider, "step": step }),
        )
        .await;
    }
}

fn unavailable(adapter: &AdapterRef) -> ProviderError {
    ProviderError::InvalidConfig {
        message: format!(
            "the plugin '{}' that serves provider '{}' is not installed, serving and enabled \
             for this session's topic",
            adapter.plugin, adapter.provider
        ),
    }
}

#[async_trait]
impl EndpointTranslator for PluginEndpointTranslator {
    fn label(&self) -> &str {
        &self.label
    }

    fn completion_path(&self) -> Option<String> {
        self.plugins
            .provider_declaration(&self.adapter)
            .map(|declaration| declaration.completion_path)
    }

    async fn prepare(
        &self,
        default_model: &str,
        request: &CompletionRequest,
    ) -> Result<Value, ProviderError> {
        match self
            .runtime()
            .await?
            .provider_request(&self.adapter.provider, default_model, request)
            .await
        {
            Ok(body) => Ok(body),
            Err(error) => Err(self.failed("prepare the request", error).await),
        }
    }

    async fn read_reply(&self, answer: &Value) -> Result<ProviderReply, ProviderError> {
        match self
            .runtime()
            .await?
            .provider_reply(&self.adapter.provider, answer)
            .await
        {
            Ok(reply) => Ok(reply),
            Err(error) => Err(self.failed("read the reply", error).await),
        }
    }
}

/// The models the endpoint lists, read through the plugin's adapter: GET
/// the declared listing route under `base_url`, with the provider's
/// credential where it has one, and hand the document to the isolate.
pub async fn discover_models(
    plugins: &PluginService,
    storage: &dyn Storage,
    adapter: &AdapterRef,
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<DiscoveredModel>, ProviderError> {
    let (runtime, declaration) = plugins
        .provider_adapter(adapter, None)
        .ok_or_else(|| unavailable(adapter))?;
    let url = format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        declaration.models_path
    );
    let mut get = reqwest::Client::new()
        .get(&url)
        .timeout(std::time::Duration::from_secs(30));
    if let Some(key) = api_key {
        get = get.bearer_auth(key);
    }
    let response = get
        .send()
        .await
        .map_err(|error| ProviderError::StreamError(error.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(ProviderError::HttpError {
            status: status.as_u16(),
            body: response.text().await.unwrap_or_default(),
        });
    }
    let listing: Value = response.json().await.map_err(|error| {
        ProviderError::InvalidResponse(format!("the model listing was not JSON: {error}"))
    })?;
    match runtime.provider_models(&adapter.provider, &listing).await {
        Ok(models) => Ok(models),
        Err(error) => {
            record_if_terminated(storage, adapter, "read the model listing", &error).await;
            Err(ProviderError::InvalidResponse(format!(
                "the adapter '{}' could not read the model listing: {error}",
                adapter.label()
            )))
        }
    }
}

#[cfg(test)]
mod tests;
