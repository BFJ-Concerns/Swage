//! What stops Swage using each provider, as its latest requests found.
//!
//! Settings follows the key last read for a saved provider. A reply
//! belongs to the account the request actually used, even when a save
//! has since changed that selection. Only the key's mark is retained.
//! LiveWork separately holds which work must stop sending that key.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Instant;

use swage_config::{ProviderAccount, ProviderEndpointConfig, model_listing::ListingEndpoint};
use swage_core::ProviderError;
use swage_protocol::client::settings::ProviderProblem;
use swage_protocol::client::websocket::ServerEvent;
use tokio::sync::broadcast;

use crate::provider_keys::BuiltKey;

#[derive(Default)]
pub(crate) struct ProviderStandings {
    held: Mutex<Records>,
    broadcast: OnceLock<broadcast::Sender<ServerEvent>>,
}

#[derive(Default)]
struct Records {
    providers: HashMap<String, Current>,
    replies: HashMap<ProviderAccount, Replies>,
}

/// Local problems belong to this configuration. A missing file may
/// return with the same key and all the same evidence.
#[derive(Default)]
struct Current {
    account: Option<ProviderAccount>,
    unread: bool,
    unreached: bool,
    revision: u64,
}

impl Current {
    fn select(&mut self, account: Option<ProviderAccount>) {
        if self.account != account {
            self.unreached = false;
            self.account = account;
        }
        self.unread = false;
        self.revision += 1;
    }
}

/// A listing can be public or restricted to certain keys. Reading it
/// cannot clear a message refusal, and a message answered despite a
/// listing refusal shows that the restriction was on the listing alone.
#[derive(Default)]
struct Replies {
    refused_by_listing: bool,
    refused_by_message: Option<Instant>,
    listing_forbidden: bool,
    message_forbidden: bool,
    /// Start of the newest message the server has answered.
    answered: Option<Instant>,
    listing_refuses_a_good_key: bool,
}

impl Replies {
    fn refused(&self) -> bool {
        self.refused_by_listing
            || self.refused_by_message.is_some()
            || (self.message_forbidden && self.listing_forbidden && self.answered.is_none())
    }
}

impl Records {
    fn problem(&self, endpoint: &str) -> Option<ProviderProblem> {
        let current = self.providers.get(endpoint)?;
        if current.unread {
            Some(ProviderProblem::KeyUnavailable)
        } else if current.unreached {
            Some(ProviderProblem::NotReached)
        } else {
            self.replies
                .get(current.account.as_ref()?)?
                .refused()
                .then_some(ProviderProblem::KeyRefused)
        }
    }
}

/// What a listing tells us about sending a message.
pub(crate) enum ListingOutcome {
    Read,
    KeyRefused,
    Forbidden,
    KeyUnread,
    NotReached,
    Failed,
}

/// A request's own account. The revision only governs updates to the
/// local configuration, including a listing still reading its key.
#[derive(Clone)]
pub(crate) struct ProviderStanding {
    standings: Arc<ProviderStandings>,
    endpoint: String,
    provider_id: String,
    revision: u64,
    account: Option<ProviderAccount>,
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
        let revision = self
            .records()
            .providers
            .entry(endpoint.clone())
            .or_default()
            .revision;
        ProviderStanding {
            standings: Arc::clone(self),
            endpoint,
            provider_id: provider_id.to_owned(),
            revision,
            account: None,
        }
    }

    pub(crate) fn problem(
        &self,
        provider_id: &str,
        endpoint: &ProviderEndpointConfig,
    ) -> Option<ProviderProblem> {
        self.records().problem(&named(provider_id, endpoint))
    }

    /// Include a provider whose first listing is still in flight.
    pub(crate) fn has_met(&self, provider_id: &str, endpoint: &ProviderEndpointConfig) -> bool {
        self.records()
            .providers
            .contains_key(&named(provider_id, endpoint))
    }

    pub(crate) fn keep_only(&self, providers: &HashMap<String, ProviderEndpointConfig>) {
        let kept: HashSet<String> = providers
            .iter()
            .map(|(id, endpoint)| named(id, endpoint))
            .collect();
        for (_, left) in self
            .records()
            .providers
            .iter_mut()
            .filter(|(at, _)| !kept.contains(*at))
        {
            left.select(None);
        }
    }

    pub(crate) fn key_changed(&self, provider_id: &str, endpoint: &ProviderEndpointConfig) {
        let mut held = self.records();
        let current = held
            .providers
            .entry(named(provider_id, endpoint))
            .or_default();
        current.select(None);
    }

    pub(crate) fn key_found(
        &self,
        provider_id: &str,
        endpoint: &ProviderEndpointConfig,
        now: &BuiltKey,
    ) {
        self.change(&named(provider_id, endpoint), |current, _| match now {
            BuiltKey::Sent(key) => current.select(Some(ProviderAccount::of(endpoint, key.clone()))),
            BuiltKey::Unread => {
                current.unread = true;
                current.revision += 1;
            }
        });
    }

    /// Only a message begun after the refusal can demonstrate recovery.
    /// A listing can be public and an earlier message can finish late.
    pub(crate) fn recovered(&self, account: &ProviderAccount, refused: Instant) -> bool {
        self.records().replies.get(account).is_some_and(|seen| {
            !seen.refused() && seen.answered.is_some_and(|started| started > refused)
        })
    }

    pub(crate) fn listing_refuses_a_good_key(&self, account: &ProviderAccount) -> bool {
        self.records()
            .replies
            .get(account)
            .is_some_and(|seen| seen.listing_refuses_a_good_key)
    }

    fn records(&self) -> std::sync::MutexGuard<'_, Records> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change<T>(
        &self,
        endpoint: &str,
        change: impl FnOnce(&mut Current, &mut HashMap<ProviderAccount, Replies>) -> T,
    ) -> T {
        let mut held = self.records();
        let before = held.problem(endpoint);
        let Records { providers, replies } = &mut *held;
        let result = change(providers.entry(endpoint.to_owned()).or_default(), replies);
        if before != held.problem(endpoint)
            && let Some(broadcast) = self.broadcast.get()
        {
            let _ = broadcast.send(ServerEvent::SettingsChanged);
        }
        result
    }
}

impl ProviderStanding {
    /// A built adapter may outlive the configuration that gave it its key.
    /// Only initialise a provider whose current account is still unknown.
    pub(crate) fn for_account(mut self, account: ProviderAccount) -> Self {
        self.revision = self.standings.change(&self.endpoint, |current, _| {
            if current.account.is_none() && !current.unread && self.revision == current.revision {
                current.select(Some(account.clone()));
            }
            current.revision
        });
        self.account = Some(account);
        self
    }

    /// A saved listing reads the key afresh. A save that overtook
    /// that read has already selected the account Settings should show.
    pub(crate) fn listing_with(mut self, account: ProviderAccount) -> Self {
        self.standings.change(&self.endpoint, |current, _| {
            if current.revision == self.revision {
                current.select(Some(account.clone()));
                self.revision = current.revision;
            }
        });
        self.account = Some(account);
        self
    }

    /// Whether the listing was withheld from a key known to work.
    pub(crate) fn listing(&self, outcome: ListingOutcome) -> bool {
        self.standings.change(&self.endpoint, |current, replies| {
            if current.revision == self.revision {
                match outcome {
                    ListingOutcome::KeyUnread => current.unread = true,
                    ListingOutcome::NotReached => current.unreached = true,
                    ListingOutcome::Failed => {}
                    _ => current.unreached = false,
                }
            }
            let Some(account) = &self.account else {
                return false;
            };
            let evidence = replies.entry(account.clone()).or_default();
            match outcome {
                ListingOutcome::Read => {
                    evidence.refused_by_listing = false;
                    evidence.listing_forbidden = false;
                    evidence.listing_refuses_a_good_key = false;
                }
                ListingOutcome::KeyRefused => {
                    evidence.refused_by_listing = !evidence.listing_refuses_a_good_key;
                    return evidence.listing_refuses_a_good_key;
                }
                ListingOutcome::Forbidden => evidence.listing_forbidden = true,
                _ => {}
            }
            false
        })
    }

    pub(crate) fn answered(&self, started: Instant) {
        self.reply(|evidence| {
            if evidence.refused_by_message.is_some_and(|at| started <= at) {
                return;
            }
            evidence.listing_refuses_a_good_key |= evidence.refused_by_listing;
            evidence.refused_by_listing = false;
            evidence.refused_by_message = None;
            evidence.message_forbidden = false;
            evidence.answered = evidence.answered.max(Some(started));
        });
    }

    pub(crate) fn failed(&self, error: &mut ProviderError, message: bool) {
        match error {
            ProviderError::Auth { .. } => {
                self.reply(|evidence| evidence.refused_by_message = Some(Instant::now()))
            }
            ProviderError::HttpError { status: 403, body } if message => {
                let bare = swage_provider::http::unexplained_forbidden(body);
                self.reply(|evidence| {
                    evidence.message_forbidden = true;
                    if evidence.answered.is_none() && bare {
                        evidence.refused_by_message = Some(Instant::now());
                        *error = ProviderError::Auth {
                            provider: self.provider_id.clone(),
                            model: None,
                        };
                    }
                });
            }
            ProviderError::KeyUnavailable { .. } | ProviderError::NotConnected(_) => {
                self.standings.change(&self.endpoint, |current, _| {
                    let still_current = match &self.account {
                        Some(account) => current.account.as_ref() == Some(account),
                        None => current.revision == self.revision,
                    };
                    if still_current {
                        if matches!(error, ProviderError::KeyUnavailable { .. }) {
                            current.unread = true;
                        } else {
                            current.unreached = true;
                        }
                    }
                });
            }
            _ => {}
        }
    }

    fn reply(&self, record: impl FnOnce(&mut Replies)) {
        if let Some(account) = &self.account {
            self.standings.change(&self.endpoint, |current, replies| {
                if current.account.as_ref() == Some(account) {
                    current.unreached = false;
                }
                record(replies.entry(account.clone()).or_default());
            });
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

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unexplained_first_denial_stops_only_this_work() {
        use swage_provider::live_work::LiveWork;
        let server = Server::start().await;
        let gateway = Gateway::with(json!({
                "protocol":"openai","api":"chat_completions","base_url":server.base_url,"api_key":"unknown",
            })).await;
        server.completion.store(403, Ordering::SeqCst);
        *server.said.lock().unwrap() = "Forbidden";
        let work = LiveWork::default();
        let failure = work.clone().within(gateway.ask()).await.unwrap_err();
        assert!(failure.is_key_failure(), "{failure}");
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
        server.completion.store(200, Ordering::SeqCst);
        assert!(
            work.within(gateway.ask())
                .await
                .unwrap_err()
                .is_key_failure()
        );
        gateway.ask().await.unwrap();
        server.completion.store(403, Ordering::SeqCst);
        LiveWork::default()
            .within(async {
                assert!(!gateway.ask().await.unwrap_err().is_key_failure());
                server.completion.store(200, Ordering::SeqCst);
                gateway.ask().await.unwrap();
            })
            .await;
        server.task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_listing_held_back_after_a_refusal_cannot_overrule_a_later_answer() {
        let server = Server::start().await;
        let gateway = Gateway::with(json!({
            "protocol":"openai","api":"chat_completions","base_url":server.base_url,
        }))
        .await;
        let work = swage_provider::live_work::LiveWork::default();
        server.completion.store(401, Ordering::SeqCst);
        work.clone().within(gateway.ask()).await.unwrap_err();
        server.completion.store(200, Ordering::SeqCst);
        gateway.ask().await.unwrap();
        let error = work
            .within(crate::settings::discover_models(
                &gateway.state,
                "local".into(),
                None,
                None,
            ))
            .await
            .unwrap_err();
        assert_eq!(error.code(), ErrorCode::ProviderRefusedKey);
        assert_eq!(gateway.problem().await, None);
        server.task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_first_listing_cannot_refuse_a_key_saved_while_it_waited() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let asked = Arc::new(tokio::sync::Notify::new());
        let answer = Arc::new(tokio::sync::Notify::new());
        let app = axum::Router::new().fallback({
            let asked = asked.clone();
            let answer = answer.clone();
            move || async move {
                asked.notify_one();
                answer.notified().await;
                StatusCode::UNAUTHORIZED
            }
        });
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let server = Server::start().await;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("key");
        std::fs::write(&file, "revoked").unwrap();
        let (gateway, mut provider) = Gateway::with_key_file(&server, &file).await;
        // Remove the last running model before adding the untried endpoint.
        gateway.save_without_models(provider.clone(), &server).await;
        provider["base_url"] = json!(url);
        gateway.save_without_models(provider.clone(), &server).await;
        let save = async {
            asked.notified().await;
            std::fs::write(&file, "fresh").unwrap();
            gateway.save_without_models(provider, &server).await;
            answer.notify_one();
        };
        let (listing, ()) = tokio::join!(
            crate::settings::discover_models(&gateway.state, "local".into(), None, None),
            save
        );
        assert_eq!(listing.unwrap_err().code(), ErrorCode::ProviderRefusedKey);
        assert_eq!(gateway.problem().await, None);
        task.abort();
        server.task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_check_uses_only_what_was_answered_with_its_own_key() {
        let server = Server::start().await;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("key");
        std::fs::write(&file, "good").unwrap();
        let (gateway, _) = Gateway::with_key_file(&server, &file).await;
        gateway.ask().await.unwrap();
        std::fs::write(&file, "other").unwrap();
        server.completion.store(403, Ordering::SeqCst);
        let checked =
            crate::settings::model_check::check_model(&gateway.state, "local", "model", Vec::new())
                .await
                .unwrap();
        assert_eq!(checked.requests, 1);
        assert_eq!(
            gateway.problem().await,
            Some(ProviderProblem::KeyRefused),
            "{checked:?}"
        );
        server.task.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_file_does_not_erase_a_refusal_when_the_same_key_returns() {
        let server = Server::start().await;
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("key");
        std::fs::write(&file, "revoked").unwrap();
        let (gateway, provider) = Gateway::with_key_file(&server, &file).await;
        server.completion.store(401, Ordering::SeqCst);
        gateway.ask().await.unwrap_err();
        std::fs::remove_file(&file).unwrap();
        gateway.save(provider.clone()).await;
        assert_eq!(
            gateway.problem().await,
            Some(ProviderProblem::KeyUnavailable)
        );
        std::fs::write(&file, "revoked").unwrap();
        gateway.save(provider).await;
        assert_eq!(gateway.problem().await, Some(ProviderProblem::KeyRefused));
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
                r#"{"error":{"code":403,"status":"PERMISSION_DENIED"}}"#,
                Some(ProviderProblem::KeyRefused),
            ),
            (
                r#"{"error":{"code":403,"status":"PERMISSION_DENIED","message":"This model is restricted"}}"#,
                None,
            ),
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
