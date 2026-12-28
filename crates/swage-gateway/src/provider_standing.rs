//! What stops Swage using each provider, as its latest requests found.
//!
//! The Providers page shows a provider it has not opened by what the
//! gateway knows of it, so the gateway keeps what its latest requests met: a
//! read of the provider's model listing and every completion made through
//! its adapters. It is held in memory, for the address and key a request was
//! sent with. A listing is read again as the gateway starts, so a restart
//! asks afresh.
//!
//! What is asked is whether messages can be sent, and a listing answers for
//! that only in part. Some endpoints give one to anyone, so a listing that is
//! read leaves standing a key refused for a completion. Others keep it from a
//! key that may run models, so one withheld says nothing against the key, and
//! one refused counts for nothing once a completion has been answered in spite
//! of it. Each trouble is held apart from the others, so one that passes, such
//! as an outage, does not take another with it.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use swage_config::{ProviderEndpointConfig, model_listing::ListingEndpoint};
use swage_core::ProviderError;
use swage_protocol::client::settings::ProviderProblem;
use swage_protocol::client::websocket::ServerEvent;
use tokio::sync::broadcast;

use crate::provider_keys::BuiltKey;

#[derive(Default)]
pub(crate) struct ProviderStandings {
    held: Mutex<HashMap<String, Held>>,
    /// Told when what is shown of a provider changes. The first adapters are
    /// built before the gateway has it.
    broadcast: OnceLock<broadcast::Sender<ServerEvent>>,
}

#[derive(Default)]
struct Held {
    /// How many times the key has been replaced. A request sent with an
    /// earlier one says nothing of the key now stored.
    key: u64,
    /// The key as it was last found, for a provider nothing is built for.
    found: Option<BuiltKey>,
    /// The key could not be read on this machine.
    unread: bool,
    /// No connection could be made, or Swage may not make one.
    unreached: bool,
    /// The key the endpoint was last sent for its listing, which what the
    /// listing found is about.
    listing_key: Option<BuiltKey>,
    refused_by_listing: bool,
    refused_by_message: bool,
    /// The endpoint forbade a request (HTTP 403) without saying that the key
    /// is at fault. One such answer may be about the request alone.
    listing_forbidden: bool,
    message_forbidden: bool,
    /// A completion was forbidden and the reply gave no reason for it.
    message_forbidden_unexplained: bool,
    /// A completion was answered with this key.
    answered: bool,
    /// A completion was answered while the listing refused the key.
    listing_refuses_a_good_key: bool,
}

impl Held {
    fn problem(&self) -> Option<ProviderProblem> {
        // An endpoint that has forbidden everything asked with a key has
        // refused it, whatever it said; so has one that lists its models to
        // anyone and forbids a message without saying what is wrong with it.
        let forbidden = self.message_forbidden
            && !self.answered
            && (self.listing_forbidden || self.message_forbidden_unexplained);
        if self.unread {
            Some(ProviderProblem::KeyUnavailable)
        } else if self.unreached {
            Some(ProviderProblem::NotReached)
        } else if self.refused_by_listing || self.refused_by_message || forbidden {
            Some(ProviderProblem::KeyRefused)
        } else {
            None
        }
    }

    /// The endpoint was asked, so the key was read and it was reached.
    fn asked(&mut self) {
        self.unread = false;
        self.unreached = false;
    }

    /// The listing is asked for with `key`: what it found of another goes.
    fn listed_with(&mut self, key: &BuiltKey) {
        if self.listing_key.as_ref() != Some(key) {
            self.listing_key = Some(key.clone());
            self.refused_by_listing = false;
            self.listing_forbidden = false;
            self.listing_refuses_a_good_key = false;
        }
    }

    /// Start afresh. A request already sent says nothing of what follows.
    fn forget(&mut self) {
        *self = Self {
            key: self.key + 1,
            ..Self::default()
        };
    }

    fn forget_messages(&mut self) {
        self.refused_by_message = false;
        self.message_forbidden = false;
        self.message_forbidden_unexplained = false;
        self.answered = false;
    }
}

/// Whether the body of a 403 says no more than that the request is
/// forbidden. A page is not read: it may be a proxy's own and say why.
fn unexplained(body: &str) -> bool {
    let bare = |text: &str| {
        let words: String = text
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { ' ' })
            .collect::<String>()
            .to_lowercase();
        words.split_whitespace().all(|word| {
            matches!(
                word,
                "403" | "http" | "error" | "status" | "forbidden" | "access" | "denied"
            )
        })
    };
    let Ok(document) = serde_json::from_str::<serde_json::Value>(body.trim()) else {
        return bare(body);
    };
    fn texts<'a>(value: &'a serde_json::Value, found: &mut Vec<&'a str>) {
        match value {
            serde_json::Value::String(text) => found.push(text),
            serde_json::Value::Array(items) => items.iter().for_each(|item| texts(item, found)),
            serde_json::Value::Object(fields) => {
                fields.values().for_each(|value| texts(value, found));
            }
            _ => {}
        }
    }
    let mut found = Vec::new();
    texts(&document, &mut found);
    found.into_iter().all(bare)
}

/// How a read of a provider's model listing went, for what it says of
/// sending the provider a message.
pub(crate) enum ListingOutcome {
    Read,
    KeyRefused,
    /// Forbidden, without a word against the key.
    Forbidden,
    KeyUnread,
    /// Not connected to, or not to be sent a request as it is set up.
    NotReached,
    /// It failed in a way that says nothing of a message.
    Failed,
}

/// One provider's address and key, as a request about to be sent has them.
#[derive(Clone)]
pub(crate) struct ProviderStanding {
    standings: Arc<ProviderStandings>,
    endpoint: String,
    key: u64,
}

fn named(provider_id: &str, endpoint: &ProviderEndpointConfig) -> String {
    serde_json::to_string(&(provider_id, ListingEndpoint::of(endpoint)))
        .expect("a provider's endpoint serialises as JSON")
}

impl ProviderStandings {
    pub(crate) fn announce_on(&self, broadcast: broadcast::Sender<ServerEvent>) {
        let _ = self.broadcast.set(broadcast);
    }

    pub(crate) fn of(
        self: &Arc<Self>,
        provider_id: &str,
        endpoint: &ProviderEndpointConfig,
    ) -> ProviderStanding {
        let endpoint = named(provider_id, endpoint);
        let key = self.change(&endpoint, |held| held.key);
        ProviderStanding {
            standings: Arc::clone(self),
            endpoint,
            key,
        }
    }

    pub(crate) fn problem(
        &self,
        provider_id: &str,
        endpoint: &ProviderEndpointConfig,
    ) -> Option<ProviderProblem> {
        self.change(&named(provider_id, endpoint), |held| held.problem())
    }

    /// Whether anything was met at the provider's address with a key of its.
    pub(crate) fn has_met(&self, provider_id: &str, endpoint: &ProviderEndpointConfig) -> bool {
        self.change(&named(provider_id, endpoint), |held| {
            held.found.is_some() || held.listing_key.is_some() || held.problem().is_some()
        })
    }

    /// Forget what was met at an address no provider has now. The key may be
    /// replaced before a provider is given that address again.
    pub(crate) fn keep_only(&self, providers: &HashMap<String, ProviderEndpointConfig>) {
        let kept: HashSet<String> = providers
            .iter()
            .map(|(provider_id, endpoint)| named(provider_id, endpoint))
            .collect();
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        for (_, left) in held.iter_mut().filter(|(at, _)| !kept.contains(*at)) {
            left.forget();
        }
    }

    /// The provider's stored key was replaced, revoked or restored under the
    /// same name: nothing met with the one before says anything of it.
    pub(crate) fn key_changed(&self, provider_id: &str, endpoint: &ProviderEndpointConfig) {
        self.change(&named(provider_id, endpoint), Held::forget);
    }

    /// The provider's key was read again and is `now`; `replaced` where the
    /// running provider was built with another. What completions met goes with
    /// the key they were sent, and what the listing met with the key it was.
    pub(crate) fn key_found(
        &self,
        provider_id: &str,
        endpoint: &ProviderEndpointConfig,
        now: &BuiltKey,
        replaced: bool,
    ) {
        let changed = self.change(&named(provider_id, endpoint), |held| {
            let before = held.problem();
            held.unread = *now == BuiltKey::Unread;
            // A key that cannot be read for now may come back as it was.
            let another = !held.unread && held.found.as_ref().is_some_and(|found| found != now);
            if !held.unread {
                held.found = Some(now.clone());
            }
            if replaced || another {
                held.key += 1;
                held.forget_messages();
                held.listing_refuses_a_good_key = false;
            }
            if !held.unread && held.listing_key.is_some() {
                held.listed_with(now);
            }
            held.problem() != before
        });
        if changed {
            self.announce();
        }
    }

    fn announce(&self) {
        if let Some(broadcast) = self.broadcast.get() {
            let _ = broadcast.send(ServerEvent::SettingsChanged);
        }
    }

    fn change<T>(&self, endpoint: &str, change: impl FnOnce(&mut Held) -> T) -> T {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        change(held.entry(endpoint.to_owned()).or_default())
    }
}

impl ProviderStanding {
    /// A read of the listing, made with `key`, went as `outcome` says.
    pub(crate) fn listing(&self, outcome: ListingOutcome, key: &BuiltKey) {
        self.change(|held| {
            match outcome {
                ListingOutcome::KeyUnread => return held.unread = true,
                ListingOutcome::NotReached => {
                    held.unread = false;
                    return held.unreached = true;
                }
                _ => {
                    held.asked();
                    held.listed_with(key);
                }
            }
            match outcome {
                ListingOutcome::Read => {
                    held.refused_by_listing = false;
                    held.listing_forbidden = false;
                    held.listing_refuses_a_good_key = false;
                }
                ListingOutcome::KeyRefused => {
                    held.refused_by_listing = !held.listing_refuses_a_good_key;
                }
                ListingOutcome::Forbidden => held.listing_forbidden = true,
                _ => {}
            }
        });
    }

    /// Whether the listing refuses `key`, which completions are answered with.
    pub(crate) fn listing_refuses_a_good_key(&self, key: &BuiltKey) -> bool {
        self.standings.change(&self.endpoint, |held| {
            held.listing_refuses_a_good_key && held.listing_key.as_ref() == Some(key)
        })
    }

    pub(crate) fn answered(&self) {
        self.change(|held| {
            held.asked();
            held.listing_refuses_a_good_key |= held.refused_by_listing;
            held.refused_by_listing = false;
            held.forget_messages();
            held.answered = true;
        });
    }

    pub(crate) fn failed(&self, error: &ProviderError) {
        self.change(|held| match error {
            ProviderError::Auth { .. } => {
                held.asked();
                held.refused_by_message = true;
            }
            ProviderError::HttpError { status: 403, body } => {
                held.asked();
                held.message_forbidden = true;
                held.message_forbidden_unexplained |= unexplained(body);
            }
            ProviderError::KeyUnavailable { .. } => held.unread = true,
            ProviderError::NotConnected(_) => held.unreached = true,
            _ => {}
        });
    }

    fn change(&self, change: impl FnOnce(&mut Held)) {
        let changed = self.standings.change(&self.endpoint, |held| {
            if held.key != self.key {
                return false;
            }
            let before = held.problem();
            change(held);
            held.problem() != before
        });
        if changed {
            self.standings.announce();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU16, Ordering};

    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use serde_json::json;
    use swage_protocol::client::error::ErrorCode;
    use swage_protocol::client::settings::ProviderProblem;
    use swage_protocol::client::websocket::ServerEvent;
    use swage_storage::{SqliteStorage, Storage, TopicStore};

    use crate::state::AppState;
    use crate::test_support::ProcessEnvGuard;

    /// An OpenAI-compatible server answering its listing and its completions
    /// with the statuses last set.
    struct Server {
        base_url: String,
        listing: Arc<AtomicU16>,
        completion: Arc<AtomicU16>,
        /// What a completion that fails says.
        said: Arc<std::sync::Mutex<&'static str>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Server {
        async fn start() -> Self {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
            let listing = Arc::new(AtomicU16::new(200));
            let completion = Arc::new(AtomicU16::new(200));
            let said = Arc::new(std::sync::Mutex::new(""));
            let answers = |status: &Arc<AtomicU16>, body: serde_json::Value| {
                let (status, said) = (Arc::clone(status), Arc::clone(&said));
                move || {
                    let status = StatusCode::from_u16(status.load(Ordering::SeqCst)).unwrap();
                    let answer = if status.is_success() {
                        (status, axum::Json(body.clone())).into_response()
                    } else {
                        (status, *said.lock().unwrap()).into_response()
                    };
                    async move { answer }
                }
            };
            let app = axum::Router::new()
                .route(
                    "/v1/models",
                    axum::routing::get(answers(&listing, json!({"data": [{"id": "model"}]}))),
                )
                .route(
                    "/v1/chat/completions",
                    axum::routing::post(answers(
                        &completion,
                        json!({"model": "model", "choices": [{
                            "message": {"role": "assistant", "content": "Hello."},
                            "finish_reason": "stop",
                        }]}),
                    )),
                );
            let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                base_url,
                listing,
                completion,
                said,
                task,
            }
        }
    }

    struct Gateway {
        state: AppState,
        /// What stored keys are encrypted with.
        _key: ProcessEnvGuard,
    }

    impl Gateway {
        /// A gateway whose one provider is `provider`.
        async fn with(provider: serde_json::Value) -> Self {
            let key = crate::secret::tests::with_secret_env().await;
            let storage = Arc::new(SqliteStorage::in_memory().unwrap());
            let state = AppState::for_test(
                Arc::clone(&storage) as Arc<dyn Storage>,
                storage as Arc<dyn TopicStore>,
                Arc::new(crate::test_support::MockProvider::new(vec![])),
                swage_config::ResolvedConfig::default(),
                crate::tool::ToolDispatcher::allow_all(vec![]),
                None,
            );
            let gateway = Self { state, _key: key };
            gateway.save(provider).await;
            gateway
        }

        /// A gateway whose one provider is `server` with the key `file`
        /// holds, and that provider as a save gives it.
        async fn with_key_file(
            server: &Server,
            file: &std::path::Path,
        ) -> (Self, serde_json::Value) {
            let gateway =
                Self::with(json!({"protocol": "openai", "base_url": server.base_url})).await;
            let secret = gateway
                .state
                .secret_manager
                .create_secret(crate::secret::CreateSecretRequest {
                    name: "Key in a file".into(),
                    material_kind: "provider_key".into(),
                    owner_kind: "service".into(),
                    backend_kind: "file".into(),
                    scope_kind: "gateway".into(),
                    scope_id: None,
                    metadata: None,
                    details: Default::default(),
                    value: None,
                    external_reference: Some(file.to_string_lossy().into_owned()),
                })
                .await
                .unwrap();
            let provider = json!({
                "protocol": "openai", "api": "chat_completions", "base_url": server.base_url,
                "api_key_secret_ref": secret.reference,
            });
            gateway.save(provider.clone()).await;
            (gateway, provider)
        }

        async fn save(&self, provider: serde_json::Value) {
            let document = serde_json::from_value(json!({
                "default_provider": "local",
                "providers": {"local": provider},
                "default_model": "local:model",
                "models": {
                    "local:model": {"provider_id": "local", "model_id": "model", "aliases": []}
                },
                "generation_presets": {},
            }))
            .unwrap();
            crate::settings::save_settings(&self.state, document)
                .await
                .unwrap();
        }

        /// Save `provider` with no model of its own, beside `server` as
        /// another provider that serves the default.
        async fn save_without_models(&self, provider: serde_json::Value, server: &Server) {
            let document = serde_json::from_value(json!({
                "default_provider": "other",
                "providers": {
                    "local": provider,
                    "other": {
                        "protocol": "openai", "api": "chat_completions",
                        "base_url": server.base_url,
                    },
                },
                "default_model": "other:model",
                "models": {
                    "other:model": {"provider_id": "other", "model_id": "model", "aliases": []}
                },
                "generation_presets": {},
            }))
            .unwrap();
            crate::settings::save_settings(&self.state, document)
                .await
                .unwrap();
        }

        /// Read every listing, as the gateway does when it starts and hourly.
        async fn read_listings(&self) {
            crate::settings::listing_refresh::refresh_every_listing(
                &self.state,
                &crate::provider_keys::ProviderKeys::new(&self.state.secret_manager),
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;
        }

        async fn ask(&self) -> Result<(), swage_core::ProviderError> {
            ask(&*self.state.active_provider()).await
        }

        /// What the Providers page is told of the provider.
        async fn problem(&self) -> Option<ProviderProblem> {
            crate::settings::load_settings(&self.state)
                .await
                .unwrap()
                .provider_problems
                .get("local")
                .copied()
        }
    }

    async fn ask(
        provider: &dyn swage_provider::LlmProvider,
    ) -> Result<(), swage_core::ProviderError> {
        provider
            .complete(swage_core::CompletionRequest {
                effort: None,
                messages: vec![swage_core::ChatMessage::new(swage_core::Role::User, "hi")],
                model: Some("model".into()),
                max_tokens: None,
                temperature: None,
                stop_sequences: None,
                metadata: None,
                tool_definitions: vec![],
            })
            .await
            .map(|_| ())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_the_listing_refuses_is_told_until_the_listing_takes_it() {
        let server = Server::start().await;
        let gateway = Gateway::with(json!({
            "protocol": "openai", "base_url": server.base_url, "api_key": "revoked",
        }))
        .await;
        assert_eq!(gateway.problem().await, None);

        server.listing.store(401, Ordering::SeqCst);
        let mut events = gateway.state.broadcast.subscribe();
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        assert!(
            matches!(events.try_recv(), Ok(ServerEvent::SettingsChanged)),
            "an open page is told to read its settings again"
        );

        server.listing.store(200, Ordering::SeqCst);
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, None);
        server.task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_follows_the_work_across_adapters_but_not_a_replacement_key() {
        use swage_provider::live_work::LiveWork;
        let server = Server::start().await;
        let provider = |key: &str| json!({"protocol": "openai", "api": "chat_completions", "base_url": server.base_url, "api_key": key});
        let gateway = Gateway::with(provider("revoked")).await;
        let work = LiveWork::default();
        server.completion.store(401, Ordering::SeqCst);
        assert!(
            work.clone()
                .within(gateway.ask())
                .await
                .unwrap_err()
                .is_key_failure()
        );
        server.completion.store(200, Ordering::SeqCst);
        gateway.ask().await.unwrap();
        let other = crate::startup::conversation_completion_provider(
            &gateway.state,
            &gateway.state.active_config(),
        )
        .await;
        assert!(
            work.clone()
                .within(ask(&*other))
                .await
                .unwrap_err()
                .is_key_failure()
        );
        let mut replaced = provider("fresh");
        replaced["api_key_secret_ref"] =
            json!(gateway.state.active_config().providers.entries["local"].api_key_secret_ref);
        gateway.save(replaced).await;
        work.within(gateway.ask()).await.unwrap();
        server.task.abort();
    }

    /// Many servers list their models to anyone, so a listing that is read
    /// must not call the key good again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_refused_for_a_message_is_told_until_one_is_answered_or_it_is_replaced() {
        let server = Server::start().await;
        let provider = |key: &str| json!({"protocol": "openai", "api": "chat_completions", "base_url": server.base_url, "api_key": key});
        let gateway = Gateway::with(provider("revoked")).await;
        assert_eq!(gateway.problem().await, None);
        server.completion.store(401, Ordering::SeqCst);
        let refusal = gateway.ask().await.unwrap_err();
        assert!(refusal.is_key_failure(), "{refusal}");
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));

        server.completion.store(200, Ordering::SeqCst);
        gateway.ask().await.unwrap();
        assert_eq!(gateway.problem().await, None);

        server.completion.store(401, Ordering::SeqCst);
        gateway.ask().await.unwrap_err();
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        let refused_with_the_old_key = gateway.state.active_provider();
        let mut replaced = provider("fresh");
        replaced["api_key_secret_ref"] =
            json!(gateway.state.active_config().providers.entries["local"].api_key_secret_ref);
        gateway.save(replaced).await;
        assert_eq!(gateway.problem().await, None);

        // A request sent with the key before says nothing of this one.
        ask(&*refused_with_the_old_key).await.unwrap_err();
        assert_eq!(gateway.problem().await, None);
        // The new key is judged by what it meets.
        gateway.ask().await.unwrap_err();
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        server.task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_whose_environment_variable_is_missing_is_told() {
        let gateway = Gateway::with(json!({
            "protocol": "openai", "base_url": "http://127.0.0.1:9/v1",
            "api_key_env": "SWAGE_PROVIDER_STANDING_MISSING_KEY",
        }))
        .await;
        gateway.read_listings().await;
        assert_eq!(
            gateway.problem().await,
            Some(ProviderProblem::KeyUnavailable)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_is_not_there_or_may_not_be_sent_the_key_is_told() {
        let server = Server::start().await;
        let gateway = Gateway::with(json!({
            "protocol": "openai", "base_url": server.base_url,
        }))
        .await;
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, None);
        server.task.abort();
        let _ = server.task.await;
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::NotReached));

        // An address Swage will not send the key to in the clear.
        gateway
            .save(json!({
                "protocol": "openai", "base_url": "http://192.0.2.1/v1",
                "api_key": "a-key", "plaintext_credentials": "refuse",
            }))
            .await;
        assert_eq!(
            gateway.problem().await,
            None,
            "what the earlier address met says nothing of this one"
        );
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::NotReached));
    }

    /// A key may be let run models and not list them.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_kept_from_the_listing_is_not_called_refused_while_messages_may_be_answered() {
        let server = Server::start().await;
        let gateway = Gateway::with(json!({
            "protocol": "openai", "api": "chat_completions", "base_url": server.base_url,
            "api_key": "may-run-models",
        }))
        .await;
        server.listing.store(403, Ordering::SeqCst);
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, None, "before any message");
        gateway.ask().await.unwrap();
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, None, "after one is answered");
        let told = crate::settings::discover_models(&gateway.state, "local".into(), None, None)
            .await
            .unwrap_err();
        assert_eq!(told.code(), ErrorCode::ProviderError);
        assert!(told.to_string().contains("may still run them"), "{told}");

        // A plain refusal is believed until a message is answered in spite of it.
        server.listing.store(401, Ordering::SeqCst);
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        gateway.ask().await.unwrap();
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, None);
        let told = crate::settings::discover_models(&gateway.state, "local".into(), None, None)
            .await
            .unwrap_err();
        assert_eq!(told.code(), ErrorCode::ProviderError);
        // The listing is a guide again once it has been read.
        server.listing.store(200, Ordering::SeqCst);
        gateway.read_listings().await;
        server.listing.store(401, Ordering::SeqCst);
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        server.task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_forbidden_everything_is_refused() {
        let server = Server::start().await;
        let gateway = Gateway::with(json!({
            "protocol": "openai", "api": "chat_completions", "base_url": server.base_url,
            "api_key": "unknown",
        }))
        .await;
        server.listing.store(403, Ordering::SeqCst);
        server.completion.store(403, Ordering::SeqCst);
        gateway.read_listings().await;
        gateway.ask().await.unwrap_err();
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        server.task.abort();
    }

    /// Such a server lists its models to anyone, so only its messages tell
    /// of a key it does not know.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_whose_first_messages_are_forbidden_without_a_reason_is_refused() {
        for (said, problem) in [
            // One that says why is about what was asked.
            (
                r#"{"error":{"message":"This model is not available in your region."}}"#,
                None,
            ),
            ("", Some(ProviderProblem::KeyRefused)),
            ("Forbidden", Some(ProviderProblem::KeyRefused)),
            (
                r#"{"message":"Forbidden"}"#,
                Some(ProviderProblem::KeyRefused),
            ),
        ] {
            let server = Server::start().await;
            let gateway = Gateway::with(json!({
                "protocol": "openai", "api": "chat_completions", "base_url": server.base_url,
                "api_key": "unknown",
            }))
            .await;
            gateway.read_listings().await;
            server.completion.store(403, Ordering::SeqCst);
            *server.said.lock().unwrap() = said;
            gateway.ask().await.unwrap_err();
            assert_eq!(gateway.problem().await, problem, "{said}");

            server.completion.store(200, Ordering::SeqCst);
            gateway.ask().await.unwrap();
            assert_eq!(gateway.problem().await, None, "{said}");
            // A key that has been answered is known to the server.
            server.completion.store(403, Ordering::SeqCst);
            gateway.ask().await.unwrap_err();
            assert_eq!(gateway.problem().await, None, "{said}");
            server.task.abort();
        }
    }

    /// A server with no need of a key may still keep its listing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_provider_without_a_key_is_not_called_unusable_for_a_forbidden_listing() {
        let server = Server::start().await;
        let gateway =
            Gateway::with(json!({"protocol": "openai", "base_url": server.base_url})).await;
        server.listing.store(403, Ordering::SeqCst);
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, None);
        server.task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_key_is_still_refused_after_an_outage() {
        let server = Server::start().await;
        let gateway = Gateway::with(json!({
            "protocol": "openai", "api": "chat_completions", "base_url": server.base_url,
            "api_key": "revoked",
        }))
        .await;
        server.completion.store(401, Ordering::SeqCst);
        gateway.ask().await.unwrap_err();
        let address = server.base_url.clone();
        server.task.abort();
        let _ = server.task.await;
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::NotReached));

        let listener = tokio::net::TcpListener::bind(
            address
                .trim_start_matches("http://")
                .trim_end_matches("/v1"),
        )
        .await
        .unwrap();
        let app = axum::Router::new()
            .fallback(|| async { axum::Json(json!({"data": [{"id": "model"}]})) });
        let back = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        gateway.read_listings().await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        back.abort();
    }

    /// What the listing found of a key kept in a file goes with that key,
    /// and is not waited for until models are next listed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_after_a_key_file_is_put_right_clears_what_the_listing_found() {
        for (held, problem) in [
            (Some("revoked"), ProviderProblem::KeyRefused),
            (None, ProviderProblem::KeyUnavailable),
        ] {
            let server = Server::start().await;
            let folder = tempfile::tempdir().unwrap();
            let file = folder.path().join("key");
            std::fs::write(&file, held.unwrap_or("first")).unwrap();
            let (gateway, provider) = Gateway::with_key_file(&server, &file).await;
            if held.is_none() {
                std::fs::remove_file(&file).unwrap();
            }
            server.listing.store(401, Ordering::SeqCst);
            gateway.read_listings().await;
            assert_eq!(gateway.problem().await, Some(problem));
            gateway.save(provider.clone()).await;
            assert_eq!(
                gateway.problem().await,
                Some(problem),
                "nothing was put right"
            );

            std::fs::write(&file, "fresh").unwrap();
            gateway.save(provider.clone()).await;
            assert_eq!(gateway.problem().await, None);

            // The new key is judged by what the listing makes of it.
            gateway.read_listings().await;
            assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
            gateway.save(provider).await;
            assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
            server.task.abort();
        }
    }

    /// A provider whose first listing failed has no models to be built for.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_file_put_right_is_seen_for_a_provider_without_models() {
        for (held, problem) in [
            (Some("revoked"), ProviderProblem::KeyRefused),
            (None, ProviderProblem::KeyUnavailable),
        ] {
            let server = Server::start().await;
            let folder = tempfile::tempdir().unwrap();
            let file = folder.path().join("key");
            std::fs::write(&file, held.unwrap_or("first")).unwrap();
            let (gateway, provider) = Gateway::with_key_file(&server, &file).await;
            gateway.save_without_models(provider.clone(), &server).await;
            if held.is_none() {
                std::fs::remove_file(&file).unwrap();
            }
            server.listing.store(401, Ordering::SeqCst);
            crate::settings::discover_models(&gateway.state, "local".into(), None, None)
                .await
                .unwrap_err();
            gateway.save_without_models(provider.clone(), &server).await;
            assert_eq!(
                gateway.problem().await,
                Some(problem),
                "nothing was put right"
            );
            std::fs::write(&file, "fresh").unwrap();
            gateway.save_without_models(provider, &server).await;
            assert_eq!(gateway.problem().await, None, "{held:?}");
            server.task.abort();
        }
    }

    /// A refused message outlasts the models it was sent for, and the
    /// address it was sent to, only as long as the key it was sent with.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_put_right_while_nothing_sent_it_is_not_called_refused() {
        for moved in [false, true] {
            let server = Server::start().await;
            let elsewhere = Server::start().await;
            let folder = tempfile::tempdir().unwrap();
            let file = folder.path().join("key");
            std::fs::write(&file, "revoked").unwrap();
            let (gateway, provider) = Gateway::with_key_file(&server, &file).await;
            server.completion.store(401, Ordering::SeqCst);
            gateway.ask().await.unwrap_err();
            assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));

            if moved {
                let mut other = provider.clone();
                other["base_url"] = json!(elsewhere.base_url);
                gateway.save(other).await;
                assert_eq!(gateway.problem().await, None);
            } else {
                gateway.save_without_models(provider.clone(), &server).await;
                assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
            }
            std::fs::write(&file, "fresh").unwrap();
            if moved {
                gateway.save(provider).await;
            } else {
                gateway.save_without_models(provider, &server).await;
            }
            assert_eq!(gateway.problem().await, None, "moved: {moved}");
            server.task.abort();
            elsewhere.task.abort();
        }
    }

    /// A key read again as it was, after a moment when it could not be.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_once_a_key_file_is_back_clears_that_it_was_missing() {
        let server = Server::start().await;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("key");
        std::fs::write(&file, "good").unwrap();
        let (gateway, provider) = Gateway::with_key_file(&server, &file).await;
        std::fs::remove_file(&file).unwrap();
        crate::settings::discover_models(&gateway.state, "local".into(), None, None)
            .await
            .unwrap_err();
        assert_eq!(
            gateway.problem().await,
            Some(ProviderProblem::KeyUnavailable)
        );
        std::fs::write(&file, "good").unwrap();
        gateway.save(provider).await;
        assert_eq!(gateway.problem().await, None);
        server.task.abort();
    }

    /// The key file is edited where the gateway does not see it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refusal_ends_with_the_key_a_file_held() {
        for noticed_by_a_save in [false, true] {
            let server = Server::start().await;
            let folder = tempfile::tempdir().unwrap();
            let file = folder.path().join("key");
            std::fs::write(&file, "revoked").unwrap();
            let (gateway, provider) = Gateway::with_key_file(&server, &file).await;
            server.completion.store(401, Ordering::SeqCst);
            gateway.ask().await.unwrap_err();
            assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
            std::fs::write(&file, "fresh").unwrap();
            if noticed_by_a_save {
                gateway.save(provider).await;
            } else {
                gateway.read_listings().await;
            }
            assert_eq!(gateway.problem().await, None, "save: {noticed_by_a_save}");
            gateway.ask().await.unwrap_err();
            assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
            server.task.abort();
        }
    }
}
