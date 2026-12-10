//! The provider keys one operation reads.
//!
//! Starting the gateway, saving settings and reading the providers' listings
//! each build several things that send a provider's key: every model's
//! adapter, the voice provider, the listing request. Each read of a governed
//! credential is an audited access, and a hosted provider's listing can name
//! hundreds of models, so an operation reads each credential once through a
//! [`ProviderKeys`] and every part of it shares what was read. The keys are
//! dropped with the operation; the next one reads afresh, so a rotated or
//! externally changed credential is seen by the next start, save or listing
//! read. An operation that rebuilds the gateway's provider after waiting on
//! another — a listing read whose catalogue change waits behind a save —
//! asks [`ProviderKeys::still_current`] first, so a governed credential
//! rotated meanwhile is never built in with its old value.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::Mutex;

use crate::secret::SecretManager;

/// Where a provider entry's key comes from. Two entries naming the same
/// source share one read.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct KeySource {
    secret_ref: Option<String>,
    env: Option<String>,
}

impl KeySource {
    fn of(provider: &swage_config::ProviderEndpointConfig) -> Self {
        Self {
            secret_ref: provider.api_key_secret_ref.clone(),
            env: provider.api_key_env.clone(),
        }
    }
}

/// What reading a source gave: its key, none, or why it could not be read.
type KeyRead = Result<Option<String>, swage_core::ProviderError>;

/// A source's read, with when its governed secret had last changed as the
/// read began; `None` for a source with no governed secret, or one whose
/// record could not be read.
struct Known {
    key: KeyRead,
    secret_changed_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Reads each provider key at most once for the operation that holds it.
/// Clones share what has been read.
#[derive(Clone)]
pub(crate) struct ProviderKeys {
    secret_manager: SecretManager,
    read: Arc<Mutex<HashMap<KeySource, Known>>>,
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
    /// [`crate::startup::provider_api_key`]), read on the first request for
    /// its source and given again from then on, a failure included.
    pub(crate) async fn key(&self, provider: &swage_config::ProviderEndpointConfig) -> KeyRead {
        let source = KeySource::of(provider);
        let mut read = self.read.lock().await;
        if let Some(known) = read.get(&source) {
            return known.key.clone();
        }
        // Noted before the value is read, so a rotation that lands between
        // the two reads shows as a change.
        let secret_changed_at = self.secret_changed_at(&source).await;
        let key = crate::startup::provider_api_key(provider, &self.secret_manager).await;
        read.insert(
            source,
            Known {
                key: key.clone(),
                secret_changed_at,
            },
        );
        key
    }

    /// Whether every governed secret read here is as it was when it was
    /// read: none rotated, revoked or restored since. Asked without
    /// accessing any value. A secret whose record cannot be read counts as
    /// changed.
    pub(crate) async fn still_current(&self) -> bool {
        let read = self.read.lock().await;
        for (source, known) in read.iter() {
            if source.secret_ref.is_none() {
                continue;
            }
            let now = self.secret_changed_at(source).await;
            if now.is_none() || now != known.secret_changed_at {
                return false;
            }
        }
        true
    }

    async fn secret_changed_at(&self, source: &KeySource) -> Option<chrono::DateTime<chrono::Utc>> {
        let reference = source.secret_ref.as_deref()?;
        self.secret_manager.last_changed(reference).await.ok()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use swage_storage::{SqliteStorage, Storage};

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

    #[tokio::test(flavor = "multi_thread")]
    async fn keys_read_before_a_rotation_are_no_longer_current() {
        let storage = Arc::new(SqliteStorage::in_memory().expect("in-memory storage"));
        let secret_manager = SecretManager::new(Arc::clone(&storage) as Arc<dyn Storage>);
        unsafe {
            std::env::set_var("SWAGE_PROVIDER_KEYS_BEFORE_ROTATION", "sk-before-rotation");
            std::env::set_var("SWAGE_PROVIDER_KEYS_AFTER_ROTATION", "sk-after-rotation");
        }
        let secret = secret_manager
            .create_secret(crate::secret::CreateSecretRequest {
                name: "Rotated provider key".into(),
                material_kind: "provider_key".into(),
                owner_kind: "service".into(),
                backend_kind: "env".into(),
                scope_kind: "gateway".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some("SWAGE_PROVIDER_KEYS_BEFORE_ROTATION".into()),
            })
            .await
            .expect("secret should be created");
        let provider = provider(&secret.reference);

        let keys = ProviderKeys::new(&secret_manager);
        assert_eq!(
            keys.key(&provider).await.unwrap().as_deref(),
            Some("sk-before-rotation")
        );
        assert!(keys.still_current().await);

        secret_manager
            .rotate_secret(
                secret.id,
                crate::secret::RotateSecretRequest {
                    value: None,
                    external_reference: Some("SWAGE_PROVIDER_KEYS_AFTER_ROTATION".into()),
                    metadata: None,
                },
            )
            .await
            .expect("secret should rotate");

        assert!(!keys.still_current().await);
        let fresh = ProviderKeys::new(&secret_manager);
        assert_eq!(
            fresh.key(&provider).await.unwrap().as_deref(),
            Some("sk-after-rotation")
        );
        assert!(fresh.still_current().await);
    }
}
