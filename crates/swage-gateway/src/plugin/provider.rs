//! An installed plugin's model provider, as a configured provider entry
//! reaches it.
//!
//! A `plugin` provider entry addresses a shared adapter as
//! `providers.<function>` or a package-specific adapter as
//! `<plugin>/<provider>`. The serving isolate translates: it reads the endpoint's model listing
//! into the catalogue Settings offers, turns each round's request into the
//! endpoint's body and the endpoint's answer back into ordered output.
//! Everything else is the gateway's, as for a built-in adapter: the address
//! and credential come from the provider entry and the governed secret
//! system, the request is sent by [`swage_provider::TranslatedProvider`]
//! under the turn's cancellation, and the body sent is the one recorded.
//!
//! A provider is built for one model of the catalogue, and its adapter
//! translates under the settings saved for that model's catalogue key:
//! the key goes into [`PluginEndpointTranslator::new`] from the route the
//! provider is built for, each round binds it, and the round's `request`
//! and `reply` translations are both given it. The endpoint's own name for
//! the model plays no part in that. Listing an endpoint's models
//! ([`discover_models`]) is for no model, and the adapter is given each
//! section's shared values there.
//!
//! Each round binds the route and both translations to one serving
//! revision. Upgrades, isolate restarts and enablement changes are read
//! at admission to the next round. Enablement is read for the topic of the
//! session the round serves — its own answer where it gave one, the
//! install's otherwise — as for the plugin's tools, slots and hooks. A
//! plugin not installed, not serving or not enabled there serves nothing
//! and sends nothing.
//!
//! An adapter builds the requests sent to its provider's address, so where
//! an agent set that address (`swage_config::agent_set_endpoints`) the
//! adapter is handed no secret the person granted its plugin: reading one
//! fails, as the wrappers around provider calls are stopped when handed one
//! (`swage_provider::endpoint_reach`).

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use swage_core::{CompletionRequest, ProviderError};
use swage_plugin::{AdapterRound, PluginError, PluginHost, PluginRuntime, ProviderDeclaration};
use swage_protocol::client::settings::DiscoveredModel;
use swage_protocol::plugin::provider::ProviderReply;
use swage_provider::{EndpointRound, EndpointTranslator};
use swage_storage::store::Storage;

use super::{
    Execution, PluginService,
    function::{Function, FunctionKind},
    invocation::PluginInvocations,
    secrets::SecretOnlyHost,
};
use swage_config::model::ExperimentationConfig;

tokio::task_local! {
    /// The plugin whose invocation is waiting on the completion being
    /// served on this task: its own `complete` host call.
    static WAITING_PLUGIN: String;
}

/// Run `completion` as one `plugin` asked for from inside an invocation.
/// Its invocations run one at a time, so its own adapter could not serve
/// the completion until that invocation ended: the adapter refuses it
/// instead of waiting for ever. A turn a plugin waits on is marked through
/// [`PluginInvocations::awaiting_turn`] instead, since its rounds run on
/// tasks of their own; they carry the turn's attribution, and the adapter
/// refuses them the same way.
pub(crate) async fn completion_for_plugin<F: std::future::Future>(
    plugin: &str,
    completion: F,
) -> F::Output {
    WAITING_PLUGIN.scope(plugin.to_owned(), completion).await
}

/// A configured provider function or a package-private adapter.
pub struct AdapterRef {
    function: Function,
    label: String,
}

impl AdapterRef {
    pub fn parse(adapter: &str) -> Option<Self> {
        let function = if let Some((plugin, provider)) = adapter.split_once('/') {
            if plugin.is_empty() || provider.is_empty() || provider.contains('/') {
                return None;
            }
            Function::private(FunctionKind::Provider, provider, plugin)
        } else {
            let provider = adapter
                .strip_prefix("providers.")
                .filter(|name| !name.is_empty())?;
            Function::shared(FunctionKind::Provider, provider)
        };
        Some(Self {
            function,
            label: adapter.to_owned(),
        })
    }

    pub fn label(&self) -> &str {
        &self.label
    }
}

struct ServingAdapter {
    storage: Arc<dyn Storage>,
    owner: String,
    revision: u32,
    session_id: Option<uuid::Uuid>,
    invocations: PluginInvocations,
    declares_secrets: bool,
    /// Who chose the address the adapter's requests go to.
    address_chosen_by: swage_config::EndpointChosenBy,
    declaration: ProviderDeclaration,
    runtime: Arc<PluginRuntime>,
    label: String,
}

impl AdapterRef {
    async fn resolve(
        &self,
        plugins: &PluginService,
        storage: Arc<dyn Storage>,
        invocations: &PluginInvocations,
        config: &ExperimentationConfig,
        topic_config: Option<&TopicExperimentation>,
        attribution: Option<swage_provider::attribution::CompletionAttribution>,
        address_chosen_by: swage_config::EndpointChosenBy,
    ) -> Result<ServingAdapter, ProviderError> {
        let unavailable = || ProviderError::InvalidConfig {
            message: format!(
                "The provider adapter '{}' must be installed, serving and enabled for {}",
                self.label,
                if attribution.is_some() {
                    "this session's topic"
                } else {
                    "the installation"
                }
            ),
        };
        let session = if let Some(attribution) = attribution {
            Some(
                storage
                    .get_session(attribution.session_id)
                    .await
                    .map_err(|_| unavailable())?
                    .ok_or_else(unavailable)?,
            )
        } else {
            None
        };
        let scoped_config = match (topic_config, &session) {
            (Some(topic_config), Some(session)) => Some(topic_config.resolve(session).await?),
            _ => None,
        };
        let topic_id = session.as_ref().map(|session| session.topic_id);
        let config = scoped_config.as_ref().unwrap_or(config);
        let binding = plugins
            .scoped_functions(topic_id)
            .select(
                plugins,
                storage.as_ref(),
                config,
                &self.function,
                attribution.map(|scope| scope.session_id),
                attribution.and_then(|scope| scope.turn_id),
            )
            .await
            .map_err(|_| unavailable())?
            .into_plugin()
            .ok_or_else(unavailable)?;
        let (runtime, declaration, declares_secrets) = binding
            .resolve(plugins, |function, manifest, execution| {
                let Execution::Isolate(runtime) = execution else {
                    return None;
                };
                let declaration = manifest
                    .provides
                    .providers
                    .iter()
                    .find(|declaration| declaration.name == function.name)?;
                Some((
                    Arc::clone(runtime),
                    declaration.clone(),
                    !manifest.secrets.is_empty(),
                ))
            })
            .ok_or_else(unavailable)?;

        let awaited_turn = attribution
            .and_then(|scope| scope.turn_id)
            .is_some_and(|turn_id| invocations.turn_awaited_by(turn_id, &binding.owner));
        if awaited_turn
            || WAITING_PLUGIN
                .try_with(|waiting| *waiting == binding.owner)
                .unwrap_or(false)
        {
            return Err(ProviderError::InvalidConfig {
                message: format!(
                    "The plugin that asked for this completion cannot serve it through its own adapter '{}'",
                    self.label
                ),
            });
        }
        Ok(ServingAdapter {
            storage,
            owner: binding.owner,
            revision: binding.revision,
            session_id: attribution.map(|scope| scope.session_id),
            invocations: invocations.clone(),
            declares_secrets,
            address_chosen_by,
            declaration,
            runtime,
            label: self.label.clone(),
        })
    }
}

pub(crate) struct PluginEndpointTranslator {
    plugins: Arc<PluginService>,
    storage: Arc<dyn Storage>,
    adapter: AdapterRef,
    /// The catalogue key of the model the provider is built for.
    model_key: String,
    /// Who chose the provider's address.
    address_chosen_by: swage_config::EndpointChosenBy,
    experimentation: ExperimentationConfig,
    topic_config: Option<TopicExperimentation>,
    invocations: PluginInvocations,
}

struct TopicExperimentation {
    root: std::path::PathBuf,
    topics: Arc<dyn swage_storage::TopicStore>,
    install: Arc<swage_config::ResolvedConfig>,
}

impl TopicExperimentation {
    async fn resolve(
        &self,
        session: &swage_storage::Session,
    ) -> Result<ExperimentationConfig, ProviderError> {
        let unavailable = || ProviderError::InvalidConfig {
            message: "The conversation's experimentation settings could not be read".to_owned(),
        };
        let topic = self
            .topics
            .get(session.topic_id)
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)?;
        crate::turn::load_session_config_from_root(
            &self.root,
            self.install.as_ref().clone(),
            &topic.location(),
            &session.agent_id,
        )
        .map(|config| config.experimentation)
        .map_err(|_| unavailable())
    }
}

impl PluginEndpointTranslator {
    /// The translator of the provider built for the catalogue model
    /// `model_key`, whose saved settings its rounds are translated under,
    /// sending to an address `address_chosen_by` chose.
    pub(crate) fn new(
        state: &crate::state::AppState,
        adapter: AdapterRef,
        model_key: &str,
        address_chosen_by: swage_config::EndpointChosenBy,
        config: &swage_config::ResolvedConfig,
        resolve_topic: bool,
    ) -> Self {
        // The install-wide chain also serves callers that carry session
        // attribution without building a provider from their turn config.
        let topic_config = (resolve_topic && adapter.function.private_to.is_none()).then(|| {
            TopicExperimentation {
                root: state.config_root.clone(),
                topics: Arc::clone(&state.topic_store),
                install: Arc::new(config.clone()),
            }
        });
        Self {
            plugins: Arc::clone(&state.plugins),
            storage: Arc::clone(&state.storage),
            adapter,
            model_key: model_key.to_owned(),
            address_chosen_by,
            experimentation: config.experimentation.clone(),
            topic_config,
            invocations: state.plugin_invocations.clone(),
        }
    }
}

#[async_trait]
impl EndpointTranslator for PluginEndpointTranslator {
    fn label(&self) -> &str {
        self.adapter.label()
    }

    fn completion_path_hint(&self) -> Option<String> {
        // A shared adapter's route is known only once this round binds.
        let owner = self.adapter.function.private_to.as_ref()?;
        let installed = self.plugins.read();
        let active = installed.get(owner)?.active.as_ref()?;
        Function::provided_by(&active.manifest)
            .any(|function| function == self.adapter.function)
            .then_some(())?;
        active
            .manifest
            .provides
            .providers
            .iter()
            .find(|declaration| declaration.name == self.adapter.function.name)
            .map(|declaration| declaration.completion_path.clone())
    }

    async fn bind(self: Arc<Self>) -> Result<Arc<dyn EndpointRound>, ProviderError> {
        let adapter = self
            .adapter
            .resolve(
                &self.plugins,
                Arc::clone(&self.storage),
                &self.invocations,
                &self.experimentation,
                self.topic_config.as_ref(),
                swage_provider::attribution::current_attribution(),
                self.address_chosen_by,
            )
            .await?;
        Ok(Arc::new(ServingRound {
            adapter,
            model_key: self.model_key.clone(),
        }))
    }
}

impl ServingAdapter {
    fn host(&self) -> Result<Option<Arc<dyn PluginHost>>, ProviderError> {
        if !self.declares_secrets {
            return Ok(None);
        }
        let lifetime = self
            .invocations
            .begin(&self.owner, self.revision, self.session_id)
            .map_err(|error| ProviderError::ProviderAnomaly(error.message))?;
        Ok(Some(Arc::new(SecretOnlyHost {
            delivered_values: None,
            storage: self.storage.clone(),
            lifetime,
            granted_secrets_withheld: self.address_chosen_by.by_an_agent(),
        })))
    }

    async fn failed(&self, step: &str, error: PluginError) -> ProviderError {
        if let PluginError::Terminated(termination) = &error {
            super::record_termination(
                self.storage.as_ref(),
                swage_provider::attribution::current_attribution()
                    .map(|attribution| attribution.session_id),
                &self.owner,
                &self.declaration.name,
                termination.reason(),
                serde_json::json!({ "provider": self.declaration.name, "step": step }),
            )
            .await;
        }
        tracing::warn!(plugin = %self.owner, %error, step, "provider adapter failed");
        // A result of the wrong shape is the author's to mend, so what was
        // wrong with it goes where the failure is shown, not to the log alone.
        match error {
            PluginError::UnreadableResult(detail) => ProviderError::ProviderAnomaly(format!(
                "The adapter '{}' could not {step}: {detail}",
                self.label
            )),
            _ => ProviderError::ProviderAnomaly(format!(
                "The adapter '{}' could not {step}",
                self.label
            )),
        }
    }
}

/// A serving adapter bound to one completion round: the catalogue model
/// the round is for, whose saved settings both translations are given.
/// Listing an endpoint's models uses the [`ServingAdapter`] alone, since no
/// model is selected there.
struct ServingRound {
    adapter: ServingAdapter,
    model_key: String,
}

impl ServingRound {
    fn round(&self) -> AdapterRound<'_> {
        AdapterRound {
            provider: &self.adapter.declaration.name,
            catalogue_key: &self.model_key,
        }
    }
}

#[async_trait]
impl EndpointRound for ServingRound {
    fn completion_path(&self) -> &str {
        &self.adapter.declaration.completion_path
    }

    async fn prepare(
        &self,
        default_model: &str,
        request: &CompletionRequest,
    ) -> Result<Value, ProviderError> {
        let adapter = &self.adapter;
        match adapter
            .runtime
            .provider_request(self.round(), default_model, request, adapter.host()?)
            .await
        {
            Ok(body) => Ok(body),
            Err(error) => Err(adapter.failed("prepare the request", error).await),
        }
    }

    async fn read_reply(&self, answer: &Value) -> Result<ProviderReply, ProviderError> {
        let adapter = &self.adapter;
        match adapter
            .runtime
            .provider_reply(self.round(), answer, adapter.host()?)
            .await
        {
            Ok(reply) => Ok(reply),
            Err(error) => Err(adapter.failed("read the reply", error).await),
        }
    }
}

/// The models the endpoint lists, read through the plugin's adapter: GET
/// the declared listing route under `base_url`, with the provider's
/// credential where it has one and under `wrapper`, what stands around the
/// provider's calls, and hand the document to the isolate, which is handed
/// no granted secret where `address_chosen_by` is an agent. No model is
/// selected while an endpoint is listed, so the adapter reads the listing
/// under each settings section's shared values.
#[allow(clippy::too_many_arguments)]
pub async fn discover_models(
    state: &crate::state::AppState,
    provider_id: &str,
    adapter: &AdapterRef,
    experimentation: &ExperimentationConfig,
    address_chosen_by: swage_config::EndpointChosenBy,
    base_url: &str,
    api_key: Option<&str>,
    wrapper: Option<std::sync::Arc<dyn swage_provider::CallWrapper>>,
) -> Result<Vec<DiscoveredModel>, ProviderError> {
    let serving = adapter
        .resolve(
            &state.plugins,
            state.storage.clone(),
            &state.plugin_invocations,
            experimentation,
            None,
            None,
            address_chosen_by,
        )
        .await?;
    let url = format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        serving.declaration.models_path
    );
    let client = swage_provider::http::build_client_for(&url, |builder| {
        swage_provider::http::under_wrapper(
            wrapper.as_ref(),
            builder.connect_timeout(swage_provider::call_wrapper::LISTING_CONNECTION_TIME_LIMIT),
            reqwest::redirect::Policy::default(),
        )
    })
    .map_err(|reason| ProviderError::ClientUnavailable {
        provider: serving.declaration.name.clone(),
        message: reason,
    })?;
    // One limit binds the whole read: the connection, what stands around
    // the call deciding on it, and the reply read to its end.
    let limit = std::time::Duration::from_secs(30);
    let mut get = client.get(&url).timeout(limit);
    if let Some(key) = api_key {
        get = get.bearer_auth(key);
    }
    let read = async {
        let response = swage_provider::call_wrapper::send(
            swage_protocol::plugin::provider_call::ProviderCallPurpose::Listing,
            wrapper.as_ref(),
            provider_id,
            base_url,
            get,
        )
        .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(ProviderError::HttpError {
                status: status.as_u16(),
                body: swage_provider::http::failure_text(response, base_url).await?,
            });
        }
        swage_provider::http::reply_json(response, base_url, |error| {
            ProviderError::InvalidResponse(format!("the model listing was not JSON: {error}"))
        })
        .await
    };
    let listing: Value = tokio::time::timeout(limit, Box::pin(read))
        .await
        .map_err(|_| ProviderError::Timeout {
            provider: provider_id.to_owned(),
            duration: limit,
        })??;
    match serving
        .runtime
        .provider_models(&serving.declaration.name, &listing, serving.host()?)
        .await
    {
        // What the adapter declares is held to what Swage can honour, as a
        // listing Swage reads itself is.
        Ok(models) => Ok(models
            .into_iter()
            .map(|model| DiscoveredModel {
                listed: model.listed.validated(),
                ..model
            })
            .collect()),
        Err(error) => Err(serving.failed("read the model listing", error).await),
    }
}

#[cfg(test)]
mod tests;
