//! The provider keys one operation reads.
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
//! The keys are dropped with the operation; the next one reads afresh, so a
//! rotated or externally changed credential is seen by the next start, save
//! or listing read. An operation that rebuilds the gateway's provider after
//! waiting on another — a listing read whose catalogue change waits behind a
//! save — calls [`ProviderKeys::forget_changed`] first, so a governed
//! credential rotated meanwhile is read again and never built in with its
//! old value.
//!
//! A governed secret rotated, revoked or restored through its own routes
//! reaches the running providers through [`rebuild_for_secret`]; a build
//! made while a key could not be read is built again by the next listing
//! sweep ([`rebuild_if_a_key_was_unread`]).

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;
use uuid::Uuid;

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
type KeyRead = Result<Option<String>, swage_core::ProviderError>;

/// A source's successful read, with when its governed secret had last
/// changed as the read began; `None` for a source with no governed secret.
struct Known {
    key: Option<String>,
    secret_changed_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Default)]
struct Reads {
    known: HashMap<KeySource, Known>,
    /// Whether any read made for the operation failed. Kept once set: a
    /// part built from the failed read went without its key, whatever a
    /// later read gives.
    failed: bool,
}

/// Reads each provider key at most once for the operation that holds it.
/// Clones share what has been read.
#[derive(Clone)]
pub(crate) struct ProviderKeys {
    secret_manager: SecretManager,
    read: Arc<Mutex<Reads>>,
}

impl ProviderKeys {
    /// Keys for a new operation, none read yet.
    pub(crate) fn new(secret_manager: &SecretManager) -> Self {
        Self {
            secret_manager: secret_manager.clone(),
            read: Arc::default(),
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
        if let Some(known) = read.known.get(&source) {
            return Ok(known.key.clone());
        }
        match crate::startup::read_provider_api_key(provider, &self.secret_manager).await {
            Ok(crate::startup::ProviderKeyRead {
                key,
                secret_changed_at,
            }) => {
                read.known.insert(
                    source,
                    Known {
                        key: key.clone(),
                        secret_changed_at,
                    },
                );
                Ok(key)
            }
            Err(error) => {
                read.failed = true;
                Err(error)
            }
        }
    }

    /// Whether any read made through these keys failed, so something built
    /// from them may have gone without its key, even where a later read of
    /// the same source succeeded.
    pub(crate) async fn any_failed(&self) -> bool {
        self.read.lock().await.failed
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

/// Build the running providers again from the active configuration,
/// reading every key afresh. The caller holds `state.config_updates`, so no
/// catalogue change installs between this build and its installing.
async fn rebuild_running_providers(state: &AppState) {
    let keys = &ProviderKeys::new(&state.secret_manager);
    let config = state.active_config();
    let provider = crate::startup::create_state_provider(state, &config, keys).await;
    let voice = crate::startup::create_voice_provider(
        &config,
        keys,
        state.storage.as_ref(),
        state.provider_call_wrapper(),
    )
    .await;
    state.replace_provider(provider);
    state.replace_voice_provider(voice);
    state.note_provider_keys_unread(keys.any_failed().await);
}

/// Change governed secret `id` through `change`, and where a configured
/// provider sends it, build the running providers again with it before
/// answering. Held under `state.config_updates`, so a catalogue change
/// already building waits out the change or is followed by this rebuild.
pub(crate) async fn rebuild_for_secret<T>(
    state: &AppState,
    id: Uuid,
    change: impl std::future::Future<Output = Result<T, swage_core::GatewayError>>,
) -> Result<T, swage_core::GatewayError> {
    let _config_update = state.config_updates.lock().await;
    let changed = change.await?;
    let sent_by_a_provider = state
        .active_config()
        .providers
        .entries
        .values()
        .any(|provider| KeySource::of(provider) == KeySource::Secret(id));
    if sent_by_a_provider {
        rebuild_running_providers(state).await;
    }
    Ok(changed)
}

/// Build the running providers again where they were built while a
/// provider's key could not be read, so a key that reads again is sent. A
/// key that still cannot be read leaves them waiting for the next call.
pub(crate) async fn rebuild_if_a_key_was_unread(state: &AppState) {
    if !state.provider_keys_unread() {
        return;
    }
    let _config_update = state.config_updates.lock().await;
    if state.provider_keys_unread() {
        rebuild_running_providers(state).await;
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
            adapter: None,
            display_name: None,
            worker_staleness_threshold_ms: None,
            protocol: swage_config::Protocol::OpenAi,
            api_key_secret_ref: Some(secret_ref.to_owned()),
            api_key_env: None,
            base_url: Some("https://provider.invalid".into()),
            command: None,
            state_dir: None,
            plaintext_credentials: Default::default(),
        }
    }

    /// A provider key held in the environment variable `env`, governed.
    async fn env_secret(
        secret_manager: &SecretManager,
        env: &str,
        value: Option<&str>,
    ) -> crate::secret::SecretResponse {
        unsafe {
            match value {
                Some(value) => std::env::set_var(env, value),
                None => std::env::remove_var(env),
            }
        }
        secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: format!("Provider key in {env}"),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "env".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some(env.into()),
            })
            .await
            .expect("secret should be created")
    }

    async fn rotate_to(secret_manager: &SecretManager, id: Uuid, env: &str) {
        secret_manager
            .rotate_secret(
                id,
                crate::secret::RotateSecretRequest {
                    value: None,
                    external_reference: Some(env.into()),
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
        let (storage, secret_manager) = secret_manager();
        let secret = env_secret(
            &secret_manager,
            "SWAGE_PROVIDER_KEYS_SHARED",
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
    /// the key reads, gives it; the keys still say a read failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_read_is_read_again_by_the_next_ask() {
        let (_storage, secret_manager) = secret_manager();
        let secret = env_secret(&secret_manager, "SWAGE_PROVIDER_KEYS_LATE", None).await;
        let late = provider(&secret.reference);

        let keys = ProviderKeys::new(&secret_manager);
        assert!(keys.key(&late).await.is_err());
        assert!(keys.any_failed().await);
        unsafe { std::env::set_var("SWAGE_PROVIDER_KEYS_LATE", "sk-late") };
        assert_eq!(keys.key(&late).await.unwrap().as_deref(), Some("sk-late"));
        // What was built from the failed read still went without the key.
        assert!(keys.any_failed().await);
    }

    /// A key whose secret rotated after it was read is read again, alone:
    /// the other keys are kept, by every holder of the set.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rotated_key_is_read_again_and_the_others_kept() {
        let (storage, secret_manager) = secret_manager();
        let rotated = env_secret(
            &secret_manager,
            "SWAGE_PROVIDER_KEYS_BEFORE",
            Some("sk-before"),
        )
        .await;
        let steady = env_secret(
            &secret_manager,
            "SWAGE_PROVIDER_KEYS_STEADY",
            Some("sk-steady"),
        )
        .await;
        unsafe { std::env::set_var("SWAGE_PROVIDER_KEYS_AFTER", "sk-after") };
        let (rotated_provider, steady_provider) =
            (provider(&rotated.reference), provider(&steady.reference));

        let sweep = ProviderKeys::new(&secret_manager);
        sweep.key(&rotated_provider).await.unwrap();
        sweep.key(&steady_provider).await.unwrap();
        rotate_to(&secret_manager, rotated.id, "SWAGE_PROVIDER_KEYS_AFTER").await;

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

    async fn save_provider_sending(state: &AppState, reference: &str) {
        let document = serde_json::from_value(json!({
            "default_provider": "local",
            "providers": {"local": {
                "protocol": "openai", "base_url": "http://127.0.0.1:9/v1",
                "api_key_secret_ref": reference,
            }},
            "default_model": "local:m0",
            "models": {"local:m0": {"provider_id": "local", "model_id": "m0", "aliases": []}},
            "generation_presets": {},
        }))
        .unwrap();
        crate::settings::save_settings(state, document)
            .await
            .unwrap();
    }

    /// Rotating, revoking or restoring a secret a provider sends builds the
    /// running providers again before the change answers; a secret no
    /// provider sends builds nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_secret_changed_by_its_own_routes_reaches_the_running_providers() {
        let (state, _home) = gateway();
        let sent = env_secret(
            &state.secret_manager,
            "SWAGE_PROVIDER_KEYS_SENT",
            Some("sk-sent"),
        )
        .await;
        let unsent = env_secret(
            &state.secret_manager,
            "SWAGE_PROVIDER_KEYS_UNSENT",
            Some("sk-unsent"),
        )
        .await;
        save_provider_sending(&state, &sent.reference).await;

        let running = state.active_provider();
        let before = key_reads(state.storage.as_ref()).await;
        rebuild_for_secret(
            &state,
            unsent.id,
            state.secret_manager.revoke_secret(unsent.id),
        )
        .await
        .unwrap();
        assert!(Arc::ptr_eq(&running, &state.active_provider()));
        assert_eq!(key_reads(state.storage.as_ref()).await, before);

        unsafe { std::env::set_var("SWAGE_PROVIDER_KEYS_SENT_NEXT", "sk-sent-next") };
        rebuild_for_secret(&state, sent.id, async {
            rotate_to(
                &state.secret_manager,
                sent.id,
                "SWAGE_PROVIDER_KEYS_SENT_NEXT",
            )
            .await;
            Ok(())
        })
        .await
        .unwrap();
        assert!(!Arc::ptr_eq(&running, &state.active_provider()));
        assert_eq!(key_reads(state.storage.as_ref()).await - before, 1);
        assert!(!state.provider_keys_unread());

        rebuild_for_secret(&state, sent.id, state.secret_manager.revoke_secret(sent.id))
            .await
            .unwrap();
        assert!(state.provider_keys_unread(), "a revoked key cannot be read");
        rebuild_for_secret(
            &state,
            sent.id,
            state.secret_manager.restore_secret(sent.id),
        )
        .await
        .unwrap();
        assert!(!state.provider_keys_unread());
    }

    /// A change whose keys failed to read a provider's key once and read it
    /// later leaves the providers marked for rebuilding: what was built from
    /// the failed read went without it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_that_reads_after_failing_still_marks_the_build() {
        let (state, _home) = gateway();
        let late = env_secret(&state.secret_manager, "SWAGE_PROVIDER_KEYS_FLICKER", None).await;
        save_provider_sending(&state, &late.reference).await;

        let keys = ProviderKeys::new(&state.secret_manager);
        let provider = state.active_config().providers.entries["local"].clone();
        assert!(keys.key(&provider).await.is_err());
        unsafe { std::env::set_var("SWAGE_PROVIDER_KEYS_FLICKER", "sk-flicker") };
        crate::settings::change_catalogue_with_keys(
            &state,
            &keys,
            crate::config_change::ConfigChangeCaller::MODEL_LISTING,
            crate::settings::SettingsEntity::ModelProvider("local"),
            |_, _| {
                Ok(crate::settings::SettingsEdit {
                    action: "test_rebuild",
                    summary: "rebuild".into(),
                })
            },
        )
        .await
        .unwrap();
        assert!(state.provider_keys_unread());

        rebuild_if_a_key_was_unread(&state).await;
        assert!(!state.provider_keys_unread());
    }

    /// A save that changes nothing about voice still builds the voice
    /// provider again where it was built without its key, so clearing the
    /// mark leaves nothing keyless behind.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_rebuilds_a_voice_provider_built_without_its_key() {
        let (state, _home) = gateway();
        let late = env_secret(&state.secret_manager, "SWAGE_PROVIDER_KEYS_VOICE", None).await;
        save_provider_sending(&state, &late.reference).await;
        assert!(state.provider_keys_unread());
        let keyless_voice = state.active_voice_provider();

        unsafe { std::env::set_var("SWAGE_PROVIDER_KEYS_VOICE", "sk-voice") };
        save_provider_sending(&state, &late.reference).await;
        assert!(!state.provider_keys_unread());
        assert!(!Arc::ptr_eq(&keyless_voice, &state.active_voice_provider()));

        // Built with its key, an unrelated save keeps it.
        let keyed_voice = state.active_voice_provider();
        save_provider_sending(&state, &late.reference).await;
        assert!(Arc::ptr_eq(&keyed_voice, &state.active_voice_provider()));
    }

    /// Providers built while a key could not be read are built again once
    /// it reads; built with every key, they are left as they are.
    #[tokio::test(flavor = "multi_thread")]
    async fn providers_built_without_a_key_are_built_again_once_it_reads() {
        let (state, _home) = gateway();
        let late = env_secret(&state.secret_manager, "SWAGE_PROVIDER_KEYS_UNREAD", None).await;
        save_provider_sending(&state, &late.reference).await;
        assert!(state.provider_keys_unread());

        let running = state.active_provider();
        rebuild_if_a_key_was_unread(&state).await;
        assert!(state.provider_keys_unread(), "the key still cannot be read");

        unsafe { std::env::set_var("SWAGE_PROVIDER_KEYS_UNREAD", "sk-now-readable") };
        let before = key_reads(state.storage.as_ref()).await;
        rebuild_if_a_key_was_unread(&state).await;
        assert!(!state.provider_keys_unread());
        assert!(!Arc::ptr_eq(&running, &state.active_provider()));
        assert_eq!(key_reads(state.storage.as_ref()).await - before, 1);

        let running = state.active_provider();
        rebuild_if_a_key_was_unread(&state).await;
        assert!(Arc::ptr_eq(&running, &state.active_provider()));
    }
}
