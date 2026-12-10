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
//! read.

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

/// Reads each provider key at most once for the operation that holds it.
/// Clones share what has been read.
#[derive(Clone)]
pub(crate) struct ProviderKeys {
    secret_manager: SecretManager,
    read: Arc<Mutex<HashMap<KeySource, KeyRead>>>,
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
            return known.clone();
        }
        let key = crate::startup::provider_api_key(provider, &self.secret_manager).await;
        read.insert(source, key.clone());
        key
    }
}
