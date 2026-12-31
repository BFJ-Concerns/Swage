//! The provider keys one operation reads, and the running providers
//! following a key's change.
//!
//! Starting the gateway, saving settings and reading the providers' listings
//! each build several things that send a provider's key: every model's
//! adapter, the voice provider, the listing request. Each read of a governed
//! credential is an audited access, and a hosted provider's listing can name
//! hundreds of models, so an operation reads each credential once through a
//! [`ProviderKeys`] and every part of it shares what was read. Two provider
//! entries naming one governed secret share its read however they spell the
//! reference. A read that failed is not kept: the next part of the
//! operation that asks reads it again.
//!
//! The keys are dropped with the operation; the next one reads afresh. An
//! operation that rebuilds the gateway's provider after waiting on another —
//! a listing read whose catalogue change waits behind a save, or the next
//! provider of a sweep — calls [`ProviderKeys::forget_changed`] first, so a
//! governed credential rotated meanwhile is read again and never sent with
//! its old value.
//!
//! What each running provider was built with is recorded with the gateway
//! ([`KeysBuilt`]): the mark of the key it was given, or that its key
//! could not be read. A governed secret rotated, revoked or restored through
//! its own routes reaches the running providers through
//! [`rebuild_for_secret`], which finishes however its request ends. Each
//! listing sweep ends in [`follow_key_changes`], which builds again every
//! provider whose key now reads otherwise than it was built with: one that
//! could not be read and now can, or one changed where the gateway did not
//! see it, such as a file-backed key edited in place. A turn under way
//! follows a key's change from its next model call ([`KeyFollowingProvider`]).

use std::collections::{BTreeSet, HashMap};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::{Stream, StreamExt};
use swage_config::{KeyMark, ModelConnection};
use swage_core::{
    CompletionRequest, CompletionResponse, EffortCapability, ProviderAttemptDestination,
    ProviderError, StreamChunk, ToolCompletionRequest, ToolCompletionResponse,
};
use swage_provider::{CallReport, LlmProvider};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::model_connection::key_mark;
use crate::secret::SecretManager;
use crate::state::AppState;

/// Where a provider entry's key comes from, as
/// [`crate::startup::read_provider_api_key`] reads it: a governed secret, named
/// by its id however its reference is spelled, else the environment
/// variable, else nothing. Two entries with the same source share one read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum KeySource {
    Secret(Uuid),
    /// A reference that names no secret; its read fails, and says why.
    Unparsed(String),
    Env(String),
    None,
}

impl KeySource {
    fn of(provider: &swage_config::ProviderEndpointConfig) -> Self {
        match (&provider.api_key_secret_ref, &provider.api_key_env) {
            (Some(reference), _) => crate::secret::parse_secret_reference(reference)
                .map_or_else(|_| Self::Unparsed(reference.clone()), Self::Secret),
            (None, Some(env)) => Self::Env(env.clone()),
            (None, None) => Self::None,
        }
    }
}

/// What reading a source gave: its key, none, or why it could not be read.
type KeyRead = Result<Option<String>, ProviderError>;

/// What a provider was built with for its key: the mark of the key it sends
/// (`None` for an endpoint configured with no key), or that its key could not
/// be read, so it sends nothing. The key itself is never kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BuiltKey {
    Sent(Option<KeyMark>),
    Unread,
}

impl BuiltKey {
    pub(crate) fn of(read: &KeyRead) -> Self {
        match read {
            Ok(key) => Self::Sent(key.as_deref().map(key_mark)),
            Err(_) => Self::Unread,
        }
    }
}

/// What the providers a build made were given for their keys: each chat
/// provider's by its provider id, and the voice provider's with the id of
/// the provider whose key it sends.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct KeysBuilt {
    pub(crate) chat: HashMap<String, BuiltKey>,
    pub(crate) voice: Option<(String, BuiltKey)>,
}

impl KeysBuilt {
    /// Whether the voice provider was built with `provider_id`'s key.
    fn voice_sends_for(&self, provider_id: &str) -> bool {
        self.voice.as_ref().is_some_and(|(id, _)| id == provider_id)
    }
}

/// A source's successful read, with when its governed secret had last
/// changed as the read began; `None` for a source with no governed secret.
struct Known {
    key: Option<String>,
    secret_changed_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Default)]
struct Reads {
    known: HashMap<KeySource, Known>,
    /// What the builds made through these keys were given, as they asked.
    built: KeysBuilt,
}

/// Reads each provider key at most once for the operation that holds it.
/// Clones share what has been read.
#[derive(Clone)]
pub(crate) struct ProviderKeys {
    secret_manager: SecretManager,
    read: Arc<Mutex<Reads>>,
    /// For turns and model checks which can outlive their endpoint.
    running: Option<AppState>,
}

/// A saved destination must still exist. A topic or agent can use the
/// same credential as the installation at a different saved address.
pub(crate) fn check_key_destination(
    state: &AppState,
    provider: &swage_config::ProviderEndpointConfig,
) -> Result<(), ProviderError> {
    let matches = |entry: &swage_config::ProviderEndpointConfig| {
        crate::settings::same_endpoint(entry, provider)
    };
    let running = {
        let running = state
            .runtime_config
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let entries = &running.providers.entries;
        if entries.values().any(matches) {
            return Ok(());
        }
        running.clone()
    };
    if crate::settings::scope_files::scope_layers(&state.config_root)
        .into_iter()
        .any(|layer| {
            swage_config::overlay_scope_configuration(
                running.clone(),
                &state.config_root,
                &layer.scope,
                layer.agent.as_deref(),
            )
            .is_ok_and(|scope| scope.providers.entries.values().any(matches))
        })
    {
        return Ok(());
    }
    Err(ProviderError::InvalidConfig {
        message: "The provider address or key has changed. Save the provider and try again.".into(),
    })
}

impl ProviderKeys {
    /// Keys for a new operation, none read yet.
    pub(crate) fn new(secret_manager: &SecretManager) -> Self {
        Self {
            secret_manager: secret_manager.clone(),
            read: Arc::default(),
            running: None,
        }
    }

    pub(crate) fn for_call(state: &AppState) -> Self {
        Self {
            running: Some(state.clone()),
            ..Self::new(&state.secret_manager)
        }
    }

    /// The secret manager the keys are read through, which also masks what
    /// the operation records.
    pub(crate) fn secret_manager(&self) -> &SecretManager {
        &self.secret_manager
    }

    /// The key sent to `provider`'s endpoint (see
    /// [`crate::startup::read_provider_api_key`]), read on the first request for
    /// its source and given again from then on. A failed read is given to
    /// this request alone; the next one reads again.
    pub(crate) async fn key(&self, provider: &swage_config::ProviderEndpointConfig) -> KeyRead {
        let source = KeySource::of(provider);
        let mut read = self.read.lock().await;
        self.read_locked(&mut read, source, provider).await
    }

    /// Loading the catalogue can compare addresses and key references only.
    /// Once keys are available, keep answers only for the accounts that will
    /// send requests. Refresh the served rows too, including API discovery.
    ///
    /// A key that cannot be read says nothing of whose it is. Its answers
    /// stay until it reads again, since nothing is sent without it and a
    /// save meanwhile would lose them.
    pub(crate) async fn retain_current_findings(
        &self,
        config: &mut swage_config::ResolvedConfig,
    ) -> bool {
        let mut elsewhere = BTreeSet::new();
        let mut replaced = BTreeSet::new();
        for (id, saved) in &config.models.listings.checks {
            let Some(provider) =
                config.providers.entries.get(id).filter(|provider| {
                    saved.endpoint == swage_config::ListingEndpoint::of(provider)
                })
            else {
                elsewhere.insert(id.clone());
                continue;
            };
            if let Ok(key) = self.key(provider).await
                && key.as_deref().map(key_mark) != saved.key
            {
                replaced.insert(id.clone());
            }
        }
        if elsewhere.is_empty() && replaced.is_empty() {
            return false;
        }
        // Answers from another address or key reference never reached the
        // rows. What a row holds was found on the connection it names.
        config
            .models
            .listings
            .checks
            .retain(|id, _| !elsewhere.contains(id));
        Self::forget_findings(config, &replaced);
        true
    }

    /// A turn checks just the selected account. Reading every other
    /// provider's key would audit a secret access for each at every turn.
    pub(crate) async fn without_stale_findings(
        &self,
        config: &swage_config::ResolvedConfig,
        key: &str,
    ) -> Option<Box<swage_config::ResolvedConfig>> {
        let route =
            swage_config::resolve_provider_route(&config.models, &config.providers, Some(key))?;
        let saved = config.models.listings.checks.get(route.provider_id)?;
        if saved.endpoint != swage_config::ListingEndpoint::of(route.endpoint) {
            return None;
        }
        let read = self.key(route.endpoint).await.ok()?;
        if read.as_deref().map(key_mark) == saved.key {
            return None;
        }
        let mut current = Box::new(config.clone());
        Self::forget_findings(
            &mut current,
            &BTreeSet::from([route.provider_id.to_string()]),
        );
        Some(current)
    }

    fn forget_findings(config: &mut swage_config::ResolvedConfig, stale: &BTreeSet<String>) {
        config
            .models
            .listings
            .checks
            .retain(|id, _| !stale.contains(id));
        // A scoped turn may already have discovered another model's API.
        // Reproject only the affected rows, preserving that choice.
        for row in config
            .models
            .entries
            .values_mut()
            .chain(config.models.withheld.values_mut())
        {
            if stale.contains(&row.provider_id) {
                row.checked = Default::default();
                row.served_api = config
                    .providers
                    .entries
                    .get(&row.provider_id)
                    .and_then(|provider| provider.settled_api(None));
            }
        }
    }

    /// The connection to `model` on `provider`'s endpoint, for work that
    /// makes its requests with these keys: the key marked is the one
    /// [`key`](Self::key) goes on giving that work. To learn which connection
    /// the next request would use, ask keys made anew.
    pub(crate) async fn connection(
        &self,
        provider: &swage_config::ProviderEndpointConfig,
        model: &swage_config::ModelEndpointConfig,
    ) -> Result<ModelConnection, ProviderError> {
        let key = self.key(provider).await?;
        Ok(ModelConnection::of(
            provider,
            model,
            key.as_deref().map(key_mark),
        ))
    }

    async fn read_locked(
        &self,
        read: &mut Reads,
        source: KeySource,
        provider: &swage_config::ProviderEndpointConfig,
    ) -> KeyRead {
        let key = if let Some(known) = read.known.get(&source) {
            known.key.clone()
        } else {
            let crate::startup::ProviderKeyRead {
                key,
                secret_changed_at,
            } = crate::startup::read_provider_api_key(provider, &self.secret_manager).await?;
            read.known.insert(
                source.clone(),
                Known {
                    key: key.clone(),
                    secret_changed_at,
                },
            );
            key
        };

        // The address may have moved in an earlier save, with the key
        // rotated separately. Check after the read, so a rotation while
        // reading cannot pair the new key with the earlier endpoint.
        if let Some(state) = &self.running
            && key.is_some()
        {
            check_key_destination(state, provider)?;
        }
        Ok(key)
    }

    /// [`key`](Self::key) for building `provider_id`'s chat adapters, which
    /// records what the build was given.
    pub(crate) async fn chat_key(
        &self,
        provider_id: &str,
        provider: &swage_config::ProviderEndpointConfig,
    ) -> KeyRead {
        let mut read = self.read.lock().await;
        let key = self
            .read_locked(&mut read, KeySource::of(provider), provider)
            .await;
        read.built
            .chat
            .insert(provider_id.to_owned(), BuiltKey::of(&key));
        key
    }

    /// [`key`](Self::key) for building the voice provider on
    /// `provider_id`'s endpoint, which records what the build was given.
    pub(crate) async fn voice_key(
        &self,
        provider_id: &str,
        provider: &swage_config::ProviderEndpointConfig,
    ) -> KeyRead {
        let mut read = self.read.lock().await;
        let key = self
            .read_locked(&mut read, KeySource::of(provider), provider)
            .await;
        read.built.voice = Some((provider_id.to_owned(), BuiltKey::of(&key)));
        key
    }

    /// What the builds made through these keys were given for their keys.
    pub(crate) async fn built(&self) -> KeysBuilt {
        self.read.lock().await.built.clone()
    }

    /// Drop every governed secret's key that has been rotated, revoked or
    /// restored since it was read, so the next request reads it again; the
    /// others are kept. Asked without accessing any value. A secret whose
    /// record cannot be read counts as changed.
    pub(crate) async fn forget_changed(&self) {
        let mut read = self.read.lock().await;
        let mut changed = Vec::new();
        for (source, known) in &read.known {
            let KeySource::Secret(id) = source else {
                continue;
            };
            let now = self.secret_manager.last_changed(*id).await.ok();
            if now.is_none() || now != known.secret_changed_at {
                changed.push(source.clone());
            }
        }
        for source in changed {
            read.known.remove(&source);
        }
    }
}

/// Which running providers to build again for a key's change.
#[derive(Default)]
struct Stale {
    chat: bool,
    voice: bool,
}

/// Build the running providers named by `stale` again from the active
/// configuration through `keys`, recording what they were given. The caller holds
/// `state.config_updates`, so no catalogue change installs between this
/// build and its installing. The voice provider is left as it is, with its
/// observed speech state, unless `stale` names it.
async fn rebuild_running_providers(state: &AppState, keys: &ProviderKeys, stale: Stale) {
    let mut config = state.active_config();
    let changed = keys.retain_current_findings(&mut config).await;
    if stale.chat || changed {
        let provider = crate::startup::create_state_provider(state, &config, keys).await;
        let built = keys.built().await;
        state.replace_provider(provider);
        state.note_chat_keys_built(built.chat);
    }
    if changed {
        config.revision += 1;
        *state
            .runtime_config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = config.clone();
        let _ = state
            .broadcast
            .send(swage_protocol::client::websocket::ServerEvent::SettingsChanged);
    }
    if stale.voice {
        let voice = crate::startup::create_voice_provider(
            &config,
            keys,
            state.storage.as_ref(),
            state.provider_call_wrapper(),
        )
        .await;
        let built = keys.built().await;
        state.replace_voice_provider(voice);
        state.note_voice_key_built(built.voice);
    }
}

/// Change governed secret `id` through `change`, given the gateway's secret
/// manager, and where a configured provider sends it, build the running
/// providers that send it again before answering. The change and the
/// rebuild run on a task of their own, so a request dropped while they run
/// does not leave a committed change unfollowed; and the rebuild follows a
/// change that committed whatever `change` then returned, such as a failed
/// audit write after the secret was written. A change of a provider key holds
/// `state.config_updates`, so a catalogue change already building waits out
/// the change or is followed by this rebuild.
pub(crate) async fn rebuild_for_secret<T, F>(
    state: &AppState,
    id: Uuid,
    change: impl FnOnce(SecretManager) -> F + Send + 'static,
) -> Result<T, swage_core::GatewayError>
where
    T: Send + 'static,
    F: std::future::Future<Output = Result<T, swage_core::GatewayError>> + Send + 'static,
{
    let state = state.clone();
    let task = async move {
        // Only a provider key is in a catalogue build. Waiting for somebody to
        // unlock a login, or to clear a notice about one, must not delay an
        // unrelated key expiry.
        let manager = state
            .secret_manager
            .as_ref()
            .clone()
            .storing_in(&state.active_config().runtime.logins);
        let secret = state.storage.get_secret(id).await?;
        if secret.is_none_or(|secret| secret.material_kind != "provider_key") {
            return change(manager).await;
        }
        let _config_update = Arc::clone(&state.config_updates).lock_owned().await;
        let before = state.secret_manager.last_changed(id).await.ok();
        let changed = change(manager).await;
        let after = state.secret_manager.last_changed(id).await.ok();
        if before.is_none() || after.is_none() || before != after {
            follow_secret_change(&state, id).await;
        }
        changed
    };
    // The task logs under the caller's span and subscriber, as the change
    // would inline.
    tokio::spawn(
        tracing::instrument::WithSubscriber::with_current_subscriber(
            tracing::Instrument::in_current_span(task),
        ),
    )
    .await
    .unwrap_or_else(|error| {
        Err(swage_core::GatewayError::RuntimeError(format!(
            "changing the secret stopped before it finished: {error}"
        )))
    })
}

/// Build again the running providers that send secret `id`, and let every
/// turn under way read it afresh.
async fn follow_secret_change(state: &AppState, id: Uuid) {
    let config = state.active_config();
    let sends: BTreeSet<&String> = config
        .providers
        .entries
        .iter()
        .filter(|(_, provider)| KeySource::of(provider) == KeySource::Secret(id))
        .map(|(provider_id, _)| provider_id)
        .collect();
    let built = state.keys_built();
    let stale = Stale {
        chat: sends.iter().any(|id| built.chat.contains_key(*id)),
        voice: sends.iter().any(|id| built.voice_sends_for(id)),
    };
    // Before the rebuild, whose providers answer for the key as it now is.
    for provider_id in &sends {
        state
            .provider_standings
            .key_changed(provider_id, &config.providers.entries[*provider_id]);
    }
    if !sends.is_empty() {
        rebuild_running_providers(state, &ProviderKeys::new(&state.secret_manager), stale).await;
    }
    // A turn on a provider built from its own configuration may send the
    // secret though no running provider does.
    state.note_provider_keys_changed();
}

/// Build again every running provider whose key now reads otherwise than it
/// was built with, through the sweep's `keys`, so a key read for a listing
/// is not read a second time: one that could not be read and now can, one
/// that now cannot, and one changed where the gateway did not see it. A
/// key read the same leaves its providers, and the voice provider's
/// observed speech state, as they are. Nothing is built once `shutdown` has
/// been asked for.
pub(crate) async fn follow_key_changes(
    state: &AppState,
    keys: &ProviderKeys,
    shutdown: &CancellationToken,
) {
    if shutdown.is_cancelled() {
        return;
    }
    let _config_update = state.config_updates.lock().await;
    if shutdown.is_cancelled() {
        return;
    }
    keys.forget_changed().await;
    let config = state.active_config();
    let built = state.keys_built();
    let changed = note_keys_found(state, keys, &config).await;
    if changed.is_empty() {
        return;
    }
    let stale = Stale {
        chat: changed.iter().any(|id| built.chat.contains_key(id)),
        voice: changed.iter().any(|id| built.voice_sends_for(id)),
    };
    rebuild_running_providers(state, keys, stale).await;
    state.note_provider_keys_changed();
}

/// Note what the key of each of `config`'s providers now reads as, so that
/// what was met with another key, or while it could not be read, is no longer
/// said of the provider. One with no model is built for nothing and may still
/// have been asked for its listing. Gives the providers whose key reads
/// otherwise than a running one was built with.
pub(crate) async fn note_keys_found(
    state: &AppState,
    keys: &ProviderKeys,
    config: &swage_config::ResolvedConfig,
) -> BTreeSet<String> {
    let built = state.keys_built();
    let standings = &state.provider_standings;
    standings.keep_only(&config.providers.entries);
    let mut changed = BTreeSet::new();
    for (provider_id, provider) in &config.providers.entries {
        let mut sent: Vec<&BuiltKey> = built.chat.get(provider_id).into_iter().collect();
        if let Some((voice, key)) = &built.voice
            && voice == provider_id
        {
            sent.push(key);
        }
        if sent.is_empty() && !standings.has_met(provider_id, provider) {
            continue;
        }
        let now = BuiltKey::of(&keys.key(provider).await);
        let replaced = sent.into_iter().any(|was| *was != now);
        standings.key_found(provider_id, provider, &now);
        if replaced {
            changed.insert(provider_id.clone());
        }
    }
    changed
}

/// Whether the running voice provider was built with the key `config`'s
/// voice provider reads as now through `keys`, on that same provider.
pub(crate) async fn voice_key_unchanged(
    state: &AppState,
    keys: &ProviderKeys,
    config: &swage_config::ResolvedConfig,
) -> bool {
    let voice_provider = crate::startup::voice_provider(config).ok();
    match (state.keys_built().voice, voice_provider) {
        (Some((built_for, was)), Some((provider_id, endpoint))) => {
            built_for == provider_id && BuiltKey::of(&keys.key(endpoint).await) == was
        }
        (None, None) => true,
        _ => false,
    }
}

/// A provider handle that follows a key's change: each call made after the
/// running providers were built again for a key is served by a provider
/// resolved afresh through `resolve`, so a turn under way sends a key
/// revoked or rotated since it began from its next model call on, not until
/// it ends. Without such a change it is the provider it was given.
pub(crate) struct KeyFollowingProvider {
    provider_id: Option<String>,
    model_id: String,
    inner: Arc<FollowedProvider>,
}

type ResolveProvider = Arc<
    dyn Fn() -> Pin<Box<dyn std::future::Future<Output = Arc<dyn LlmProvider>> + Send>>
        + Send
        + Sync,
>;

struct FollowedProvider {
    changes: Arc<AtomicU64>,
    current: std::sync::RwLock<(u64, Arc<dyn LlmProvider>)>,
    resolve: ResolveProvider,
    /// Held while one call resolves the provider, so calls racing it share
    /// one build.
    resolving: Mutex<()>,
}

impl FollowedProvider {
    fn now(&self) -> Arc<dyn LlmProvider> {
        Arc::clone(
            &self
                .current
                .read()
                .unwrap_or_else(|error| error.into_inner())
                .1,
        )
    }

    /// The provider for a call starting now: the one held, or one resolved
    /// afresh where a key has changed since it was.
    async fn for_call(&self) -> Arc<dyn LlmProvider> {
        let generation = self.changes.load(Ordering::Acquire);
        if self
            .current
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .0
            == generation
        {
            return self.now();
        }
        let _resolving = self.resolving.lock().await;
        let generation = self.changes.load(Ordering::Acquire);
        let held = self
            .current
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .0;
        if held != generation {
            let provider = (self.resolve)().await;
            *self
                .current
                .write()
                .unwrap_or_else(|error| error.into_inner()) = (generation, provider);
        }
        self.now()
    }
}

impl KeyFollowingProvider {
    /// `provider`, resolved again through `resolve` for the first call after
    /// each of `state`'s key changes since `resolved_at`: the count of key
    /// changes ([`AppState::provider_key_changes`]) read before `provider`
    /// was resolved, so a change landing while it was built is followed.
    pub(crate) fn new(
        state: &AppState,
        resolved_at: u64,
        provider_id: Option<&str>,
        provider: Arc<dyn LlmProvider>,
        resolve: ResolveProvider,
    ) -> Self {
        Self {
            provider_id: provider_id.map(str::to_owned),
            model_id: provider.model_id().to_owned(),
            inner: Arc::new(FollowedProvider {
                current: std::sync::RwLock::new((resolved_at, provider)),
                changes: state.provider_key_change_counter(),
                resolve,
                resolving: Mutex::new(()),
            }),
        }
    }
}

#[async_trait::async_trait]
impl LlmProvider for KeyFollowingProvider {
    fn configured_provider_id(&self) -> Option<&str> {
        self.provider_id.as_deref()
    }

    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn effort_capability(&self, model: &str) -> Option<EffortCapability> {
        self.inner.now().effort_capability(model)
    }

    fn output_limit(&self, model: &str) -> Option<u32> {
        self.inner.now().output_limit(model)
    }

    fn provider_request_snapshot(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> serde_json::Value {
        self.inner.now().provider_request_snapshot(request, stream)
    }

    fn provider_request_destination(
        &self,
        request: &CompletionRequest,
        stream: bool,
    ) -> Option<ProviderAttemptDestination> {
        self.inner
            .now()
            .provider_request_destination(request, stream)
    }

    fn sends_requests(&self, request: &CompletionRequest) -> bool {
        self.inner.now().sends_requests(request)
    }

    async fn count_tokens(
        &self,
        request: &CompletionRequest,
    ) -> Result<Option<u64>, ProviderError> {
        self.inner.for_call().await.count_tokens(request).await
    }

    async fn complete(
        &self,
        request: CompletionRequest,
    ) -> Result<CompletionResponse, ProviderError> {
        self.inner.for_call().await.complete(request).await
    }

    async fn complete_with_tools(
        &self,
        request: ToolCompletionRequest,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.inner
            .for_call()
            .await
            .complete_with_tools(request)
            .await
    }

    async fn complete_reporting(
        &self,
        request: CompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<CompletionResponse, ProviderError> {
        self.inner
            .for_call()
            .await
            .complete_reporting(request, report)
            .await
    }

    async fn complete_with_tools_reporting(
        &self,
        request: ToolCompletionRequest,
        report: &CallReport<'_>,
    ) -> Result<ToolCompletionResponse, ProviderError> {
        self.inner
            .for_call()
            .await
            .complete_with_tools_reporting(request, report)
            .await
    }

    fn stream(
        &self,
        request: CompletionRequest,
    ) -> Pin<Box<dyn Stream<Item = StreamChunk> + Send>> {
        let inner = Arc::clone(&self.inner);
        Box::pin(
            futures::stream::once(async move { inner.for_call().await.stream(request) }).flatten(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use swage_storage::{SqliteStorage, Storage, TopicStore};

    use super::*;

    fn provider(secret_ref: &str) -> swage_config::ProviderEndpointConfig {
        swage_config::ProviderEndpointConfig {
            api: None,
            adapter: None,
            display_name: None,
            worker_staleness_threshold_ms: None,
            protocol: swage_config::Protocol::OpenAi,
            api_key_secret_ref: Some(secret_ref.to_owned()),
            api_key_env: None,
            base_url: Some("https://provider.invalid".into()),
            command: None,
            state_dir: None,
            program_setup: false,
            plaintext_credentials: Default::default(),
        }
    }

    /// A provider key held in the file `path`, governed, written with
    /// `value` or left absent so it cannot be read.
    async fn file_secret(
        secret_manager: &SecretManager,
        path: &std::path::Path,
        value: Option<&str>,
    ) -> crate::secret::SecretResponse {
        write_key(path, value);
        secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: format!("Provider key in {}", path.display()),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: crate::secret::FILE_BACKEND.into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some(path.display().to_string()),
                details: Default::default(),
            })
            .await
            .expect("secret should be created")
    }

    /// Write `value` to the key file at `path`, or remove it.
    fn write_key(path: &std::path::Path, value: Option<&str>) {
        match value {
            Some(value) => std::fs::write(path, value).unwrap(),
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }

    async fn rotate_to(secret_manager: &SecretManager, id: Uuid, path: &std::path::Path) {
        secret_manager
            .rotate_secret(
                id,
                crate::secret::RotateSecretRequest {
                    value: None,
                    external_reference: Some(path.display().to_string()),
                    metadata: None,
                },
            )
            .await
            .expect("secret should rotate");
    }

    /// How many times a governed secret's value has been read.
    async fn key_reads(storage: &dyn Storage) -> usize {
        storage
            .list_audit_events()
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_kind == "accessed")
            .count()
    }

    fn secret_manager() -> (Arc<SqliteStorage>, SecretManager) {
        let storage = Arc::new(SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = SecretManager::new(Arc::clone(&storage) as Arc<dyn Storage>);
        (storage, secret_manager)
    }

    /// Two providers naming one secret share its read, though one spells
    /// the reference another way and also names an environment variable,
    /// which the read passes over for the secret.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_secret_is_read_once_however_its_providers_name_it() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, secret_manager) = secret_manager();
        let secret = file_secret(
            &secret_manager,
            &dir.path().join("shared"),
            Some("sk-shared"),
        )
        .await;
        let plain = provider(&secret.reference);
        let respelled = swage_config::ProviderEndpointConfig {
            api_key_secret_ref: Some(format!("secret://elsewhere/{}", secret.id)),
            api_key_env: Some("SWAGE_PROVIDER_KEYS_UNSET_LEGACY".into()),
            ..provider(&secret.reference)
        };

        let keys = ProviderKeys::new(&secret_manager);
        assert_eq!(
            keys.key(&plain).await.unwrap().as_deref(),
            Some("sk-shared")
        );
        assert_eq!(
            keys.key(&respelled).await.unwrap().as_deref(),
            Some("sk-shared")
        );
        assert_eq!(key_reads(storage.as_ref()).await, 1);
    }

    /// A read that failed is not kept: the next ask reads again and, once
    /// the key reads, gives it; a build records what it was given.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_read_is_read_again_by_the_next_ask() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late");
        let (_storage, secret_manager) = secret_manager();
        let secret = file_secret(&secret_manager, &path, None).await;
        let late = provider(&secret.reference);

        let keys = ProviderKeys::new(&secret_manager);
        assert!(keys.chat_key("late", &late).await.is_err());
        assert_eq!(keys.built().await.chat["late"], BuiltKey::Unread);
        write_key(&path, Some("sk-late"));
        assert_eq!(keys.key(&late).await.unwrap().as_deref(), Some("sk-late"));
        // What was built from the failed read still went without the key.
        assert_eq!(keys.built().await.chat["late"], BuiltKey::Unread);
    }

    /// A key whose secret rotated after it was read is read again, alone:
    /// the other keys are kept, by every holder of the set.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rotated_key_is_read_again_and_the_others_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, secret_manager) = secret_manager();
        let rotated = file_secret(
            &secret_manager,
            &dir.path().join("before"),
            Some("sk-before"),
        )
        .await;
        let steady = file_secret(
            &secret_manager,
            &dir.path().join("steady"),
            Some("sk-steady"),
        )
        .await;
        let after = dir.path().join("after");
        write_key(&after, Some("sk-after"));
        let (rotated_provider, steady_provider) =
            (provider(&rotated.reference), provider(&steady.reference));

        let sweep = ProviderKeys::new(&secret_manager);
        sweep.key(&rotated_provider).await.unwrap();
        sweep.key(&steady_provider).await.unwrap();
        rotate_to(&secret_manager, rotated.id, &after).await;

        let before = key_reads(storage.as_ref()).await;
        let rebuild = sweep.clone();
        rebuild.forget_changed().await;
        assert_eq!(
            rebuild.key(&rotated_provider).await.unwrap().as_deref(),
            Some("sk-after")
        );
        assert_eq!(
            rebuild.key(&steady_provider).await.unwrap().as_deref(),
            Some("sk-steady")
        );
        assert_eq!(key_reads(storage.as_ref()).await - before, 1);
        // The sweep that lent its keys holds the fresh read too.
        assert_eq!(
            sweep.key(&rotated_provider).await.unwrap().as_deref(),
            Some("sk-after")
        );
        assert_eq!(key_reads(storage.as_ref()).await - before, 1);
    }

    /// A gateway with no provider yet.
    fn gateway() -> (AppState, crate::test_support::SwageHomeGuard) {
        let home = crate::test_support::SwageHomeGuard::new();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = AppState::new_with_config_root(
            Arc::clone(&storage) as Arc<dyn Storage>,
            storage as Arc<dyn TopicStore>,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        (state, home)
    }

    /// Save `local`, the default provider at `base_url`, sending the secret
    /// `reference`, and `other` beside it sending `other_reference` where
    /// one is given.
    async fn save_providers(
        state: &AppState,
        base_url: &str,
        reference: &str,
        other_reference: Option<&str>,
    ) {
        let mut providers = json!({"local": {
            "protocol": "openai", "base_url": base_url,
            "api_key_secret_ref": reference,
        }});
        let mut models =
            json!({"local:m0": {"provider_id": "local", "model_id": "m0", "aliases": []}});
        if let Some(other_reference) = other_reference {
            providers["other"] = json!({
                "protocol": "openai", "base_url": "http://127.0.0.1:9/v1",
                "api_key_secret_ref": other_reference,
            });
            models["other:m1"] = json!({"provider_id": "other", "model_id": "m1", "aliases": []});
        }
        let document = serde_json::from_value(json!({
            "default_provider": "local",
            "providers": providers,
            "default_model": "local:m0",
            "models": models,
            "generation_presets": {},
        }))
        .unwrap();
        crate::settings::save_settings(state, document)
            .await
            .unwrap();
    }

    async fn save_provider_sending(state: &AppState, reference: &str) {
        save_providers(state, "http://127.0.0.1:9/v1", reference, None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scoped_key_follows_the_saved_topic_or_agent_endpoint() {
        let (state, home) = gateway();
        let secret = file_secret(
            &state.secret_manager,
            &home.path().join("key"),
            Some("scoped-key"),
        )
        .await;
        let endpoint = provider(&secret.reference);
        save_provider_sending(&state, &secret.reference).await;
        let keys = ProviderKeys::for_call(&state);
        for directory in ["topics/orchard", "topics/orchard/agents/coder"] {
            let path = home.path().join(directory).join("config.toml");
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, format!(
                "[providers.entries.local]\nprotocol = 'openai'\nbase_url = 'https://provider.invalid'\napi_key_secret_ref = '{}'\n", secret.reference
            )).unwrap();
            assert_eq!(
                keys.key(&endpoint).await.unwrap().as_deref(),
                Some("scoped-key")
            );
            std::fs::remove_file(path).unwrap();
            assert!(keys.key(&endpoint).await.is_err());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scoped_provider_can_share_an_environment_variable() {
        let (state, home) = gateway();
        let mut endpoint = provider("unused");
        endpoint.api_key_secret_ref = None;
        endpoint.api_key_env = Some("SHARED_KEY".into());
        let mut installation = endpoint.clone();
        installation.base_url = Some("https://installation.invalid".into());
        state
            .runtime_config
            .write()
            .unwrap()
            .providers
            .entries
            .insert("other".into(), installation);
        let directory = home.path().join("topics/orchard/agents/coder");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("config.toml"),
            "[providers.entries.local]\nprotocol = 'openai'\nbase_url = 'https://provider.invalid'\napi_key_env = 'SHARED_KEY'\n").unwrap();
        check_key_destination(&state, &endpoint).unwrap();
        endpoint.base_url = Some("https://unsaved.invalid".into());
        assert!(check_key_destination(&state, &endpoint).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_and_check_keep_a_replacement_key_off_the_previous_address() {
        change_address_and_key(false, None, None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_and_check_keep_a_later_rotation_off_the_previous_address() {
        change_address_and_key(true, None, None).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rotated_key_stays_off_the_old_route_when_its_reference_leaves() {
        for remove in [false, true] {
            change_address_and_key(true, Some(remove), None).await;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pasted_key_leaves_the_scoped_provider_on_its_own_key() {
        for directory in [
            "topics/orchard",
            "topics/orchard/agents/coder",
            "general/agents/coder",
        ] {
            for remove in [true, false] {
                change_address_and_key(true, Some(remove), Some(directory)).await;
            }
        }
    }

    async fn change_address_and_key(
        separate_saves: bool,
        remove: Option<bool>,
        scoped: Option<&str>,
    ) {
        let (state, _home) = gateway();
        let _key = crate::secret::tests::with_secret_env().await;
        let (base_url, seen, server) = capturing_endpoint().await;
        let save = |url: &str, key: &str, reference: Option<String>| {
            serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {"local": { "protocol": "openai", "base_url": url, "api_key": key, "api_key_secret_ref": reference }},
            "default_model": "local:m0",
            "models": {"local:m0": {"provider_id": "local", "model_id": "m0", "aliases": []}},
            "generation_presets": {},
        })).unwrap()
        };
        let first = crate::settings::save_settings(&state, save(&base_url, "fixture-one", None))
            .await
            .unwrap();
        let config = state.active_config();
        let turn = crate::startup::selected_model_provider(&state, &config).await;
        turn.complete(request()).await.unwrap();
        let reference = first.providers["local"].api_key_secret_ref.clone();
        if let Some(directory) = scoped {
            let name = if directory.starts_with("general") {
                "other"
            } else {
                "local"
            };
            let directory = state.config_root.join(directory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("config.toml"), format!(
                "[providers.entries.{name}]\nprotocol = 'openai'\nbase_url = '{base_url}'\napi_key_secret_ref = '{}'\n", reference.as_deref().unwrap()
            )).unwrap();
        }
        if separate_saves {
            save_provider_sending(&state, reference.as_deref().unwrap()).await;
        }
        let rotated = crate::settings::save_settings(
            &state,
            save("http://127.0.0.1:9/v1", "fixture-two", reference.clone()),
        )
        .await
        .unwrap();
        if scoped.is_some() {
            assert_ne!(rotated.providers["local"].api_key_secret_ref, reference);
        }
        if let Some(remove) = remove {
            let mut document = save("http://127.0.0.1:9/v1", "fixture-three", None);
            if remove {
                document.providers.clear();
                document.models.clear();
                document.default_model.clear();
                document.default_provider.clear();
            }
            crate::settings::save_settings(&state, document)
                .await
                .unwrap();
        }
        let _ = turn.complete(request()).await;
        if separate_saves && scoped.is_none() {
            let listing = crate::settings::list_models(
                &state,
                &ProviderKeys::new(&state.secret_manager),
                "local",
                &config.providers.entries["local"],
                None,
                None,
            )
            .await
            .unwrap_err();
            assert!(listing.to_string().contains("address or key"), "{listing}");
        }
        let model = &config.models.entries["local:m0"];
        let route = swage_config::ProviderRoute {
            model_key: "local:m0",
            provider_id: "local",
            endpoint: &config.providers.entries["local"],
            model,
        };
        if let Ok(check) = crate::startup::unretried_provider(&state, &config, route, |p| p).await {
            let _ = check.complete(request()).await;
        }
        server.abort();
        if scoped.is_some() {
            assert_eq!(
                ProviderKeys::for_call(&state)
                    .key(&config.providers.entries["local"])
                    .await
                    .unwrap()
                    .as_deref(),
                Some("fixture-one")
            );
        }
        let received = seen.lock().unwrap();
        assert!(!received.is_empty());
        assert!(
            received
                .iter()
                .all(|key| key.as_deref() == Some("Bearer fixture-one")),
            "unexpected authorisation in {received:?}"
        );
    }

    fn running_built(state: &AppState, provider_id: &str) -> BuiltKey {
        state.keys_built().chat[provider_id].clone()
    }

    /// Rotating, revoking or restoring a secret a provider sends builds the
    /// running providers again before the change answers; a secret no
    /// provider sends builds nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_secret_changed_by_its_own_routes_reaches_the_running_providers() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _home) = gateway();
        let sent = file_secret(
            &state.secret_manager,
            &dir.path().join("sent"),
            Some("sk-sent"),
        )
        .await;
        let unsent = file_secret(
            &state.secret_manager,
            &dir.path().join("unsent"),
            Some("sk-unsent"),
        )
        .await;
        save_provider_sending(&state, &sent.reference).await;

        let running = state.active_provider();
        let before = key_reads(state.storage.as_ref()).await;
        rebuild_for_secret(&state, unsent.id, move |secrets| async move {
            secrets.revoke_secret(unsent.id).await
        })
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&running, &state.active_provider()));
        assert_eq!(key_reads(state.storage.as_ref()).await, before);

        let next = dir.path().join("sent-next");
        write_key(&next, Some("sk-sent-next"));
        rebuild_for_secret(&state, sent.id, move |secrets| async move {
            rotate_to(&secrets, sent.id, &next).await;
            Ok(())
        })
        .await
        .unwrap();
        assert!(!Arc::ptr_eq(&running, &state.active_provider()));
        assert_eq!(key_reads(state.storage.as_ref()).await - before, 1);
        assert!(matches!(
            running_built(&state, "local"),
            BuiltKey::Sent(Some(_))
        ));

        rebuild_for_secret(&state, sent.id, move |secrets| async move {
            secrets.revoke_secret(sent.id).await
        })
        .await
        .unwrap();
        assert_eq!(
            running_built(&state, "local"),
            BuiltKey::Unread,
            "a revoked key cannot be read"
        );
        rebuild_for_secret(&state, sent.id, move |secrets| async move {
            secrets.restore_secret(sent.id).await
        })
        .await
        .unwrap();
        assert!(matches!(
            running_built(&state, "local"),
            BuiltKey::Sent(Some(_))
        ));
    }

    /// Clearing a notice waits for the login it is about, whose store the
    /// person may be asked to unlock, and changes no provider's key.
    #[tokio::test(flavor = "multi_thread")]
    async fn clearing_a_password_store_notice_leaves_the_providers_alone() {
        use swage_protocol::hosting::{SecretProblem, SecretProblemKind};

        let (state, _home) = gateway();
        let notice = Uuid::new_v4();
        state
            .storage
            .record_password_store_notice(
                Uuid::new_v4(),
                SecretProblem {
                    secret_id: notice,
                    name: "mail (unused entry)".into(),
                    kind: SecretProblemKind::LeftInOwnStore,
                    detail: "It may still be there.".into(),
                },
            )
            .await
            .unwrap();
        let changes = state.provider_key_changes();
        // A change of the providers is under way meanwhile.
        let _held = state.config_updates.lock().await;
        tokio::time::timeout(
            crate::test_support::HANG_BOUND,
            rebuild_for_secret(&state, notice, move |secrets| async move {
                secrets.remove_secret(notice).await
            }),
        )
        .await
        .expect("the notice waits for no provider")
        .unwrap();
        assert_eq!(state.provider_key_changes(), changes);
    }

    /// A key that has reached its end is no more used by the provider that was
    /// built with it than by one built since.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_that_reaches_its_end_leaves_the_running_providers() {
        let (state, _home) = gateway();
        let _key = crate::secret::tests::with_secret_env().await;
        let until = |hours| swage_storage::LoginDetails {
            kept_until: Some(swage_storage::KeptUntil::Date {
                at: chrono::Utc::now() + chrono::Duration::hours(hours),
            }),
            ..Default::default()
        };
        let sent = state
            .secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "operator".into(),
                backend_kind: "managed".into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: Some("sk-until-noon".into()),
                external_reference: None,
                details: until(1),
            })
            .await
            .unwrap();
        save_provider_sending(&state, &sent.reference).await;
        assert!(matches!(
            running_built(&state, "local"),
            BuiltKey::Sent(Some(_))
        ));
        state
            .storage
            .set_secret_details(
                sent.id,
                "key".into(),
                until(-1),
                crate::config_change::ConfigChangeCaller::OPERATOR_HTTP.secret_change_maker(),
            )
            .await
            .unwrap();
        let root = tempfile::tempdir().unwrap();
        let at = root.path().display();
        let store = swage_protocol::client::runtime_settings::LoginsConfig {
            save_command: format!("cat > '{at}/'$SWAGE_LOGIN_ID"),
            read_command: format!("cat '{at}/'$SWAGE_LOGIN_ID"),
            remove_command: format!(
                "echo attempt >> '{at}/attempts'; sleep 60; rm '{at}/'$SWAGE_LOGIN_ID"
            ),
        };
        state.runtime_config.write().unwrap().runtime.logins = store.clone();
        let manager = state.secret_manager.as_ref().clone().storing_in(&store);
        for name in ["mail", "bank"] {
            let login = manager
                .create_secret(crate::secret::CreateSecretRequest {
                    name: name.into(),
                    material_kind: "password".into(),
                    owner_kind: "operator".into(),
                    backend_kind: "managed".into(),
                    scope_kind: "global".into(),
                    scope_id: None,
                    metadata: None,
                    value: Some("another-value".into()),
                    external_reference: None,
                    details: until(1),
                })
                .await
                .unwrap();
            state
                .storage
                .set_secret_details(
                    login.id,
                    name.into(),
                    until(-1),
                    crate::config_change::ConfigChangeCaller::OPERATOR_HTTP.secret_change_maker(),
                )
                .await
                .unwrap();
        }
        let stopping = CancellationToken::new();
        let sweep = crate::login::remove_ended(state.clone(), stopping.clone());
        tokio::pin!(sweep);
        let attempts = root.path().join("attempts");
        tokio::select! {
            result = &mut sweep => panic!("expected a pending unlock: {result:?}"),
            () = async {
                while std::fs::read_to_string(&attempts).unwrap_or_default().is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            } => {}
            () = tokio::time::sleep(std::time::Duration::from_secs(10)) => panic!("no unlock"),
        }
        assert_eq!(running_built(&state, "local"), BuiltKey::Unread);
        stopping.cancel();
        sweep.await.unwrap();
        assert_eq!(std::fs::read_to_string(attempts).unwrap(), "attempt\n");
        assert_eq!(manager.list_secrets().await.unwrap().problems.len(), 1);
    }

    /// A turn runs on its own copy of the providers it began with, which may
    /// send a key that no provider in use now does.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_end_of_a_key_no_provider_uses_now_reaches_the_turns_running_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _home) = gateway();
        let key = file_secret(&state.secret_manager, &dir.path().join("key"), Some("sk-k")).await;
        let before = state.provider_key_changes();
        crate::login::remove_ended(state.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(state.provider_key_changes(), before);
        state
            .storage
            .set_secret_details(
                key.id,
                key.name.clone(),
                swage_protocol::hosting::LoginDetails {
                    kept_until: Some(swage_storage::KeptUntil::Date {
                        at: chrono::Utc::now() - chrono::Duration::hours(1),
                    }),
                    ..Default::default()
                },
                crate::config_change::ConfigChangeCaller::OPERATOR_HTTP.secret_change_maker(),
            )
            .await
            .unwrap();
        crate::login::remove_ended(state.clone(), CancellationToken::new())
            .await
            .unwrap();
        assert!(state.provider_key_changes() > before);
    }

    /// A change that commits and then fails, as one whose audit write fails
    /// after the secret is written, still reaches the running providers.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_that_commits_and_then_fails_is_still_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _home) = gateway();
        let sent = file_secret(
            &state.secret_manager,
            &dir.path().join("sent"),
            Some("sk-sent"),
        )
        .await;
        save_provider_sending(&state, &sent.reference).await;
        let running = state.active_provider();

        let failed = rebuild_for_secret(&state, sent.id, move |secrets| async move {
            secrets.revoke_secret(sent.id).await?;
            Err::<(), _>(swage_core::GatewayError::RuntimeError(
                "the audit record could not be written".into(),
            ))
        })
        .await;
        assert!(failed.is_err());
        assert!(!Arc::ptr_eq(&running, &state.active_provider()));
        assert_eq!(running_built(&state, "local"), BuiltKey::Unread);
    }

    /// A request dropped once its change has committed leaves the change
    /// to finish and the running providers to follow it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_change_whose_request_is_dropped_is_still_followed() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _home) = gateway();
        let sent = file_secret(
            &state.secret_manager,
            &dir.path().join("sent"),
            Some("sk-sent"),
        )
        .await;
        save_provider_sending(&state, &sent.reference).await;
        let running = state.active_provider();

        let (committed_tx, committed) = tokio::sync::oneshot::channel();
        let request = rebuild_for_secret(&state, sent.id, move |secrets| async move {
            let revoked = secrets.revoke_secret(sent.id).await;
            let _ = committed_tx.send(());
            // The request is dropped while the change still runs.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            revoked
        });
        tokio::select! {
            _ = request => panic!("the request should be dropped before it answers"),
            _ = committed => {}
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while Arc::ptr_eq(&running, &state.active_provider()) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the running providers should follow the change");
        assert_eq!(running_built(&state, "local"), BuiltKey::Unread);
    }

    /// A provider whose key could not be read is built again by the sweep
    /// once it reads, through the sweep's own read of it; built with every
    /// key, the providers are left as they are.
    #[tokio::test(flavor = "multi_thread")]
    async fn providers_built_without_a_key_are_built_again_once_it_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unread");
        let (state, _home) = gateway();
        let late = file_secret(&state.secret_manager, &path, None).await;
        save_provider_sending(&state, &late.reference).await;
        assert_eq!(running_built(&state, "local"), BuiltKey::Unread);
        let local = state.active_config().providers.entries["local"].clone();
        let shutdown = CancellationToken::new();

        let running = state.active_provider();
        follow_key_changes(&state, &ProviderKeys::new(&state.secret_manager), &shutdown).await;
        assert!(Arc::ptr_eq(&running, &state.active_provider()));
        assert_eq!(running_built(&state, "local"), BuiltKey::Unread);

        write_key(&path, Some("sk-now-readable"));
        let before = key_reads(state.storage.as_ref()).await;
        // The sweep reads the key for the listing; the rebuild reads it no
        // second time.
        let sweep = ProviderKeys::new(&state.secret_manager);
        sweep.key(&local).await.unwrap();
        follow_key_changes(&state, &sweep, &shutdown).await;
        assert!(!Arc::ptr_eq(&running, &state.active_provider()));
        assert!(matches!(
            running_built(&state, "local"),
            BuiltKey::Sent(Some(_))
        ));
        assert_eq!(key_reads(state.storage.as_ref()).await - before, 1);

        let running = state.active_provider();
        follow_key_changes(&state, &ProviderKeys::new(&state.secret_manager), &shutdown).await;
        assert!(Arc::ptr_eq(&running, &state.active_provider()));
    }

    /// A file-backed key edited in place, where the gateway sees no change
    /// of the secret, reaches the running providers on the next sweep.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_edited_outside_the_gateway_is_followed_by_the_next_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edited");
        let (state, _home) = gateway();
        let edited = file_secret(&state.secret_manager, &path, Some("sk-first")).await;
        save_provider_sending(&state, &edited.reference).await;
        let first = running_built(&state, "local");
        let running = state.active_provider();

        write_key(&path, Some("sk-second"));
        follow_key_changes(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        assert!(!Arc::ptr_eq(&running, &state.active_provider()));
        assert_ne!(running_built(&state, "local"), first);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_checks_for_the_account_still_in_use_survive_a_key_change() {
        use swage_config::{Checked, CheckedCapabilities, OpenAiApi};

        let dir = tempfile::tempdir().unwrap();
        let (state, _home) = gateway();
        let path = dir.path().join("edited");
        let edited = file_secret(&state.secret_manager, &path, Some("sk-first")).await;
        let kept = file_secret(
            &state.secret_manager,
            &dir.path().join("stable"),
            Some("sk-stable"),
        )
        .await;
        save_providers(
            &state,
            "http://127.0.0.1:9/v1",
            &edited.reference,
            Some(&kept.reference),
        )
        .await;
        let mut config = state.active_config();
        for (id, model) in [("local", "m0"), ("other", "m1")] {
            let BuiltKey::Sent(mark) = running_built(&state, id) else {
                panic!("key unreadable")
            };
            let found = CheckedCapabilities {
                api: Some(Checked {
                    answer: Some(OpenAiApi::Responses),
                    failed: false,
                    checked_at: chrono::Utc::now(),
                }),
                ..Default::default()
            };
            config.models.listings.record_check(
                id,
                &config.providers.entries[id],
                model,
                None,
                found,
                mark,
            );
        }
        config.models.serve(&config.providers);
        let initial = config.clone();
        assert!(
            !ProviderKeys::new(&state.secret_manager)
                .retain_current_findings(&mut config)
                .await
        );
        assert_eq!(
            config.models.entries["local:m0"].served_api.unwrap().value,
            OpenAiApi::Responses
        );
        *state.runtime_config.write().unwrap() = config;

        // A key that cannot be read for a while loses nothing found with it,
        // on the running gateway or in what another model's check saves.
        let sweep = async || {
            let keys = ProviderKeys::new(&state.secret_manager);
            follow_key_changes(&state, &keys, &CancellationToken::new()).await;
        };
        let served = || state.active_config().models.entries["local:m0"].served_api;
        write_key(&path, None);
        sweep().await;
        assert_eq!(running_built(&state, "local"), BuiltKey::Unread);
        let config = state.active_config();
        let other = ProviderKeys::new(&state.secret_manager)
            .connection(
                &config.providers.entries["other"],
                &config.models.entries["other:m1"],
            )
            .await
            .unwrap();
        let saved = crate::settings::model_check::keep_check_findings(
            &state,
            crate::settings::model_check::CheckFindings {
                provider_id: "other",
                connection: &other,
                upstream: None,
                found: CheckedCapabilities {
                    supports_tools: Some(Checked {
                        answer: Some(true),
                        failed: false,
                        checked_at: chrono::Utc::now(),
                    }),
                    asked_over: Some(OpenAiApi::Responses),
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap();
        assert!(saved);
        let on_disk = swage_config::ModelListings::load(&state.config_root).unwrap();
        assert!(on_disk.checks.contains_key("local"));
        write_key(&path, Some("sk-first"));
        sweep().await;
        assert_eq!(served().unwrap().value, OpenAiApi::Responses);

        let before = state.active_config().revision;
        write_key(&path, Some("sk-second"));
        follow_key_changes(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        let current = state.active_config();
        assert_eq!(current.revision, before + 1);
        assert!(current.models.entries["local:m0"].served_api.is_none());
        assert_eq!(
            current.models.entries["other:m1"].served_api.unwrap().value,
            OpenAiApi::Responses
        );
        assert!(!current.models.listings.checks.contains_key("local"));

        // On restart the file still names the earlier account.
        let mut loaded = initial;
        assert!(
            ProviderKeys::new(&state.secret_manager)
                .retain_current_findings(&mut loaded)
                .await
        );
        assert!(!loaded.models.listings.checks.contains_key("local"));
        assert!(loaded.models.listings.checks.contains_key("other"));
    }

    /// Once shutdown has been asked for, the sweep builds nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_sweep_builds_nothing_once_shutdown_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("late");
        let (state, _home) = gateway();
        let late = file_secret(&state.secret_manager, &path, None).await;
        save_provider_sending(&state, &late.reference).await;
        write_key(&path, Some("sk-late"));

        let running = state.active_provider();
        let shutdown = CancellationToken::new();
        shutdown.cancel();
        follow_key_changes(&state, &ProviderKeys::new(&state.secret_manager), &shutdown).await;
        assert!(Arc::ptr_eq(&running, &state.active_provider()));
        assert_eq!(running_built(&state, "local"), BuiltKey::Unread);
    }

    /// Another provider's unread key marks that provider alone: the
    /// default's voice provider, built with its own key, is left as it is
    /// by the sweep that builds the other again and by an unrelated save.
    #[tokio::test(flavor = "multi_thread")]
    async fn one_providers_unread_key_leaves_anothers_voice_provider_alone() {
        let dir = tempfile::tempdir().unwrap();
        let other_path = dir.path().join("other");
        let (state, _home) = gateway();
        let local = file_secret(
            &state.secret_manager,
            &dir.path().join("local"),
            Some("sk-local"),
        )
        .await;
        let other = file_secret(&state.secret_manager, &other_path, None).await;
        save_providers(
            &state,
            "http://127.0.0.1:9/v1",
            &local.reference,
            Some(&other.reference),
        )
        .await;
        assert_eq!(running_built(&state, "other"), BuiltKey::Unread);
        assert!(matches!(
            running_built(&state, "local"),
            BuiltKey::Sent(Some(_))
        ));
        let voice = state.active_voice_provider();

        save_providers(
            &state,
            "http://127.0.0.1:9/v1",
            &local.reference,
            Some(&other.reference),
        )
        .await;
        assert!(Arc::ptr_eq(&voice, &state.active_voice_provider()));

        write_key(&other_path, Some("sk-other"));
        let running = state.active_provider();
        follow_key_changes(
            &state,
            &ProviderKeys::new(&state.secret_manager),
            &CancellationToken::new(),
        )
        .await;
        assert!(!Arc::ptr_eq(&running, &state.active_provider()));
        assert!(matches!(
            running_built(&state, "other"),
            BuiltKey::Sent(Some(_))
        ));
        assert!(Arc::ptr_eq(&voice, &state.active_voice_provider()));
    }

    /// A save that changes nothing about voice still builds the voice
    /// provider again where its key now reads otherwise than it was built
    /// with, so nothing keyless is left behind.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_rebuilds_a_voice_provider_built_without_its_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("voice");
        let (state, _home) = gateway();
        let late = file_secret(&state.secret_manager, &path, None).await;
        save_provider_sending(&state, &late.reference).await;
        assert_eq!(
            state.keys_built().voice,
            Some(("local".into(), BuiltKey::Unread))
        );
        let keyless_voice = state.active_voice_provider();

        write_key(&path, Some("sk-voice"));
        save_provider_sending(&state, &late.reference).await;
        assert!(matches!(
            state.keys_built().voice,
            Some((_, BuiltKey::Sent(Some(_))))
        ));
        assert!(!Arc::ptr_eq(&keyless_voice, &state.active_voice_provider()));

        // Built with its key, an unrelated save keeps it.
        let keyed_voice = state.active_voice_provider();
        save_provider_sending(&state, &late.reference).await;
        assert!(Arc::ptr_eq(&keyed_voice, &state.active_voice_provider()));
    }

    /// An OpenAI-compatible endpoint that answers every completion and
    /// keeps the `Authorization` each one carried.
    async fn capturing_endpoint() -> (
        String,
        Arc<std::sync::Mutex<Vec<Option<String>>>>,
        tokio::task::JoinHandle<()>,
    ) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = Arc::clone(&seen);
        let router = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                let kept = Arc::clone(&kept);
                async move {
                    kept.lock().unwrap().push(
                        headers
                            .get(axum::http::header::AUTHORIZATION)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned),
                    );
                    axum::Json(json!({
                        "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                        "usage": {"prompt_tokens": 1, "completion_tokens": 1},
                    }))
                }
            }),
        );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
        (base_url, seen, server)
    }

    fn request() -> CompletionRequest {
        CompletionRequest {
            messages: vec![],
            model: None,
            effort: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }

    /// A turn's provider, taken before a key is rotated and then revoked,
    /// sends the rotated key on its next call and nothing once it is
    /// revoked.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_under_way_stops_sending_a_key_changed_since_it_began() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, seen, server) = capturing_endpoint().await;
        let (state, _home) = gateway();
        let sent = file_secret(
            &state.secret_manager,
            &dir.path().join("old"),
            Some("sk-old"),
        )
        .await;
        save_providers(&state, &base_url, &sent.reference, None).await;
        let turn = crate::startup::selected_model_provider(&state, &state.active_config()).await;

        turn.complete(request()).await.unwrap();
        let next = dir.path().join("new");
        write_key(&next, Some("sk-new"));
        rebuild_for_secret(&state, sent.id, move |secrets| async move {
            rotate_to(&secrets, sent.id, &next).await;
            Ok(())
        })
        .await
        .unwrap();
        turn.complete(request()).await.unwrap();
        rebuild_for_secret(&state, sent.id, move |secrets| async move {
            secrets.revoke_secret(sent.id).await
        })
        .await
        .unwrap();
        let refused = turn.complete(request()).await.unwrap_err();
        server.abort();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![Some("Bearer sk-old".into()), Some("Bearer sk-new".into())]
        );
        assert!(refused.to_string().contains("cannot be read"), "{refused}");
    }

    /// The turn's provider opens the stream beneath it only once it is read,
    /// and what the caller takes for an answer holds there too.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_with_nothing_in_it_is_asked_for_once_where_silence_is_an_answer() {
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&requests);
        let router = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                async {
                    (
                        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                        concat!(
                            r#"data: {"choices":[{"delta":{"content":""},"finish_reason":"stop"}]}"#,
                            "\n\ndata: [DONE]\n\n",
                        ),
                    )
                }
            }),
        );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", socket.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
        let dir = tempfile::tempdir().unwrap();
        let (state, _home) = gateway();
        let key = file_secret(
            &state.secret_manager,
            &dir.path().join("key"),
            Some("sk-one"),
        )
        .await;
        save_providers(&state, &base_url, &key.reference, None).await;
        let turn = crate::startup::selected_model_provider(&state, &state.active_config()).await;

        let chunks: Vec<_> = swage_provider::silence::taken_where(true, || turn.stream(request()))
            .collect()
            .await;
        server.abort();

        assert!(
            matches!(chunks.last(), Some(StreamChunk::Done { .. })),
            "{chunks:?}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    /// A key change that lands while a turn's provider is being built is
    /// followed by the turn's first call, not taken as already in it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_change_during_a_turns_build_is_followed_by_its_first_call() {
        let (state, _home) = gateway();
        let resolved_at = state.provider_key_changes();
        // The key changes while the provider below is still being built.
        state.note_provider_keys_changed();
        let resolved = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&resolved);
        let turn = KeyFollowingProvider::new(
            &state,
            resolved_at,
            None,
            Arc::new(swage_provider::UnsupportedLlmProvider::for_model(
                "built with the old key",
                "m0",
            )),
            Arc::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Arc::new(swage_provider::UnsupportedLlmProvider::for_model(
                        "rebuilt", "m0",
                    )) as Arc<dyn LlmProvider>
                })
            }),
        );

        let error = turn.complete(request()).await.unwrap_err();
        assert!(error.to_string().contains("rebuilt"), "{error}");
        turn.complete(request()).await.unwrap_err();
        assert_eq!(resolved.load(Ordering::SeqCst), 1);
    }

    /// A key edited outside the gateway and taken up by an unrelated save
    /// is followed by a turn under way from its next call, as a sweep's
    /// rebuild is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_turn_follows_an_edited_key_a_save_takes_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("edited");
        let (base_url, seen, server) = capturing_endpoint().await;
        let (state, _home) = gateway();
        let edited = file_secret(&state.secret_manager, &path, Some("sk-first")).await;
        save_providers(&state, &base_url, &edited.reference, None).await;
        let turn = crate::startup::selected_model_provider(&state, &state.active_config()).await;

        turn.complete(request()).await.unwrap();
        write_key(&path, Some("sk-second"));
        save_providers(&state, &base_url, &edited.reference, None).await;
        turn.complete(request()).await.unwrap();
        server.abort();

        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                Some("Bearer sk-first".into()),
                Some("Bearer sk-second".into())
            ]
        );
    }

    /// A provider configured with a key that cannot be read refuses with
    /// that reason and sends nothing, where one configured with no key is
    /// the keyless endpoint it names.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_provider_whose_key_cannot_be_read_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (base_url, seen, server) = capturing_endpoint().await;
        let (state, _home) = gateway();
        let unread = file_secret(&state.secret_manager, &dir.path().join("absent"), None).await;
        save_providers(&state, &base_url, &unread.reference, None).await;

        let provider = state.active_provider();
        assert!(!provider.sends_requests(&request()));
        let refused = provider.complete(request()).await.unwrap_err();
        server.abort();
        assert!(
            matches!(refused, ProviderError::KeyUnavailable { .. }),
            "{refused}"
        );
        assert!(!refused.to_string().contains("refused"));
        assert!(refused.to_string().contains("cannot be read"), "{refused}");
        assert!(seen.lock().unwrap().is_empty());
    }
}
