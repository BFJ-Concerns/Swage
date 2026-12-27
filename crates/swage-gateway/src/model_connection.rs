//! Naming the connection a request goes over, and holding what is learnt of
//! it while the gateway runs.
//!
//! [`swage_config::model_connection`] says what a connection is and how long
//! what is kept against one lasts. The gateway alone reads provider keys, so
//! it makes the names here: from the key an adapter was handed
//! ([`key_mark`]), or for work that reads the key itself, through that work's
//! own reads ([`ProviderKeys::connection`](crate::provider_keys::ProviderKeys::connection)).
//!
//! Whatever is learnt of a connection and shared by more than one adapter, or
//! outlives one, is a [`HeldByConnection`]. What refusals have taught of the
//! requests a server takes ([`HeldCorrections`]) is the pattern: every adapter
//! is built through one place, which names its connection and hands it that
//! connection's handle, and the adapter knows of neither.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, KeyInit as _, Mac as _};
use sha2::Sha384;
use swage_config::{KeyMark, ModelConnection, ProviderAccount};

/// What tells `key` from any other in place of the key: its HMAC-SHA-384
/// under a secret derived from the one the installation encrypts its stored
/// secrets with. The same key has the same mark after a restart, and a mark
/// alone lets nobody test a guess at the key.
pub(crate) fn key_mark(key: &str) -> KeyMark {
    KeyMark::from_keyed_digest(&hmac_sha384(marking_secret(), key.as_bytes()))
}

/// A gateway sets the installation's secret before it reads any provider's
/// key. Without one, as in a test, marks are made under a secret of this run:
/// they tell keys apart while it lasts, and match nothing saved by another.
fn marking_secret() -> &'static [u8] {
    static SECRET: OnceLock<Vec<u8>> = OnceLock::new();
    SECRET.get_or_init(|| {
        let installation = std::env::var(swage_storage::MANAGED_SECRET_KEY_ENV)
            .ok()
            .and_then(|encoded| BASE64.decode(encoded.trim()).ok())
            .filter(|secret| !secret.is_empty())
            .unwrap_or_else(|| {
                let mut secret = [0_u8; 48];
                rand::fill(&mut secret);
                secret.to_vec()
            });
        // Of its own, since the installation's secret encrypts.
        hmac_sha384(&installation, b"swage provider key marks")
    })
}

fn hmac_sha384(secret: &[u8], message: &[u8]) -> Vec<u8> {
    Hmac::<Sha384>::new_from_slice(secret)
        .expect("HMAC takes a secret of any length")
        .chain_update(message)
        .finalize()
        .into_bytes()
        .to_vec()
}

/// What is held of each connection while the gateway runs. `T` is a handle
/// whose clones share what they hold, so what one holder learns the next is
/// given.
///
/// Nothing is ever cleared because something else changed: a replaced key or
/// a moved address is another connection, and what was held for the first is
/// found by nobody but the work still under way on it. An entry is small, and
/// there is one for each connection the gateway has used since it started.
pub(crate) struct HeldByConnection<T>(Mutex<HashMap<ModelConnection, T>>);

/// What refusals have taught of the requests each connection takes.
pub(crate) type HeldCorrections = HeldByConnection<swage_provider::Corrections>;

impl<T> Default for HeldByConnection<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

impl<T: Clone + Default> HeldByConnection<T> {
    /// What is held of `connection`, which starts out empty.
    pub(crate) fn of(&self, connection: ModelConnection) -> T {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(connection)
            .or_default()
            .clone()
    }

    /// What is held of every connection on `account`, whichever model and
    /// API: all that a refusal of its key concerns.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the checks a refused key ends")
    )]
    pub(crate) fn on_account(&self, account: &ProviderAccount) -> Vec<T> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(connection, _)| connection.account == *account)
            .map(|(_, held)| held.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider_keys::ProviderKeys;
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use swage_config::{CheckApi, ModelEndpointConfig, ProviderEndpointConfig};
    use swage_core::{ChatMessage, CompletionRequest, Role};
    use tokio_util::sync::CancellationToken;

    fn connection(model: &str, key: &str) -> ModelConnection {
        let endpoint = ProviderEndpointConfig {
            base_url: Some("http://local/v1".into()),
            api_key_secret_ref: Some("secret://one".into()),
            ..ProviderEndpointConfig::default()
        };
        let model = ModelEndpointConfig {
            model_id: model.into(),
            ..ModelEndpointConfig::default()
        };
        ModelConnection::of(&endpoint, &model, Some(key_mark(key)))
    }

    #[test]
    fn a_mark_tells_keys_apart_and_says_nothing_of_them() {
        use sha2::Digest as _;

        assert_eq!(key_mark("one"), key_mark("one"));
        assert_ne!(key_mark("one"), key_mark("two"));
        let plain = KeyMark::from_keyed_digest(&Sha384::digest("one"));
        assert_ne!(key_mark("one"), plain, "a guess at the key could be tested");
    }

    /// Work waiting on a connection is held as a handle too: a refused key
    /// ends all of it on that account, and none that a replacement key under
    /// the same reference has begun.
    #[test]
    fn a_refused_key_reaches_what_waits_on_its_own_account_alone() {
        let waiting = HeldByConnection::<CancellationToken>::default();
        let unasked = waiting.of(connection("chat", "old"));
        let asked = waiting.of(connection("other", "old").over(CheckApi::Responses));
        let replaced = waiting.of(connection("chat", "new"));

        for work in waiting.on_account(&connection("any", "old").account) {
            work.cancel();
        }

        assert!(unasked.is_cancelled());
        assert!(asked.is_cancelled());
        assert!(!replaced.is_cancelled());
        assert!(waiting.of(connection("chat", "old")).is_cancelled());
    }

    /// The pattern end to end, through the one place adapters are built. A
    /// server that takes one system message refuses the first request of the
    /// first adapter, which is sent again corrected; the next adapter, built
    /// afresh as each turn of a topic with its own settings builds one, sends
    /// it corrected at once. A replaced key under the same name is another
    /// account, which is asked in the usual way.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fresh_adapter_starts_with_what_its_own_connection_has_taught() {
        const KEY: &str = "SWAGE_TEST_CONNECTION_KEY";
        let home = crate::test_support::SwageHomeGuard::new();
        let mut env = crate::test_support::ProcessEnvGuard::lock().await;
        env.set_var(KEY, "first");

        let sent = Arc::new(AtomicUsize::new(0));
        let base_url = takes_one_system_message(Arc::clone(&sent)).await;
        let mut config = swage_config::ResolvedConfig::default();
        config.providers.entries.insert(
            "local".into(),
            ProviderEndpointConfig {
                base_url: Some(base_url),
                api_key_env: Some(KEY.into()),
                ..ProviderEndpointConfig::default()
            },
        );
        config.models.entries.insert(
            "local:chat".into(),
            ModelEndpointConfig {
                provider_id: "local".into(),
                model_id: "chat".into(),
                ..ModelEndpointConfig::default()
            },
        );
        let storage = Arc::new(swage_storage::SqliteStorage::in_memory().unwrap());
        let state = crate::state::AppState::new_with_config_root(
            storage.clone(),
            storage,
            Arc::new(crate::test_support::MockProvider::new(vec![])),
            config.clone(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
            home.path().to_path_buf(),
        );
        let requests_of_a_fresh_adapter = async || {
            let before = sent.load(Ordering::SeqCst);
            let route = swage_config::ProviderRoute {
                model_key: "local:chat",
                provider_id: "local",
                endpoint: &config.providers.entries["local"],
                model: &config.models.entries["local:chat"],
            };
            crate::startup::unretried_provider(&state, &config, route, |adapter| adapter)
                .await
                .unwrap()
                .complete(with_a_late_instruction())
                .await
                .unwrap();
            sent.load(Ordering::SeqCst) - before
        };

        assert_eq!(requests_of_a_fresh_adapter().await, 2);
        assert_eq!(requests_of_a_fresh_adapter().await, 1);

        // Work that takes a while names its connection from its own keys, and
        // goes on being work on that one after the key is replaced. What it
        // finds no longer describes what the next request would use.
        let endpoint = &config.providers.entries["local"];
        let model = &config.models.entries["local:chat"];
        let keys = ProviderKeys::for_call(&state);
        let asked = keys.connection(endpoint, model).await.unwrap();
        env.set_var(KEY, "second");
        assert!(asked == keys.connection(endpoint, model).await.unwrap());
        let next = ProviderKeys::for_call(&state)
            .connection(endpoint, model)
            .await
            .unwrap();
        assert!(!next.is_described_by(&asked));

        assert_eq!(requests_of_a_fresh_adapter().await, 2);
    }

    /// A chat server that refuses a system message anywhere but the start,
    /// and counts what it is sent.
    async fn takes_one_system_message(sent: Arc<AtomicUsize>) -> String {
        let router = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |axum::Json(body): axum::Json<Value>| {
                sent.fetch_add(1, Ordering::SeqCst);
                let late = body["messages"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .skip(1)
                    .any(|message| message["role"] == "system");
                async move {
                    if late {
                        let refusal = json!({"error": {
                            "message": "System message must be at the beginning."
                        }});
                        return (StatusCode::BAD_REQUEST, axum::Json(refusal));
                    }
                    let reply = json!({"choices": [{
                        "message": {"role": "assistant", "content": "ok"},
                        "finish_reason": "stop",
                    }]});
                    (StatusCode::OK, axum::Json(reply))
                }
            }),
        );
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", socket.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(socket, router).await.unwrap() });
        base_url
    }

    fn with_a_late_instruction() -> CompletionRequest {
        CompletionRequest {
            messages: vec![
                ChatMessage::new(Role::System, "Answer briefly."),
                ChatMessage::new(Role::User, "Hello."),
                ChatMessage::new(Role::Assistant, "Hello."),
                ChatMessage::new(Role::System, "The person has gone away."),
                ChatMessage::new(Role::User, "Goodbye."),
            ],
            model: None,
            effort: None,
            max_tokens: None,
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: vec![],
        }
    }
}
