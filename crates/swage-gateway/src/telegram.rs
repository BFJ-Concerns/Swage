use std::{
    fmt,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use swage_core::GatewayError;
use swage_outbound_tls::ConnectFailure;
use swage_storage::{NewAuditEvent, NewChannelInboundMessage};

use crate::{
    channel_gateway::{DeliveryTarget, ExternalChannelIntegration},
    onboarding::CreateChannelLinkRequest,
    state::AppState,
};

const TELEGRAM_MESSAGE_LIMIT_UTF16: usize = 4096;

pub struct TelegramClient {
    http: reqwest::Client,
    base_url: String,
    token: String,
    bot_id: OnceCell<String>,
    problem: Mutex<Option<String>>,
}

#[derive(Clone)]
pub struct TelegramClientConfig {
    pub base_url: String,
    pub token: String,
    pub request_timeout: Duration,
}

impl fmt::Debug for TelegramClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramClientConfig")
            .field("base_url", &self.base_url)
            .field("token", &"<redacted>")
            .field("request_timeout", &self.request_timeout)
            .finish()
    }
}

impl TelegramClient {
    pub fn new(config: TelegramClientConfig) -> Result<Self, GatewayError> {
        let http = swage_provider::http::build_client_for(&config.base_url, |builder| {
            builder
                .timeout(config.request_timeout)
                .redirect(crate::channel_gateway::delivery_redirects())
        })
        .map_err(|reason| {
            GatewayError::ValidationError(format!("failed to build telegram HTTP client: {reason}"))
        })?;
        Ok(Self {
            http,
            base_url: config.base_url.trim_end_matches('/').to_string(),
            token: config.token,
            bot_id: OnceCell::new(),
            problem: Mutex::default(),
        })
    }

    pub async fn connect(config: TelegramClientConfig) -> Result<Self, GatewayError> {
        let client = Self::new(config)?;
        client.ensure_bot_id().await?;
        Ok(client)
    }

    pub fn bot_id(&self) -> Option<&str> {
        self.bot_id.get().map(String::as_str)
    }

    async fn ensure_bot_id(&self) -> Result<&str, TelegramError> {
        self.bot_id
            .get_or_try_init(|| async { self.get_me_bot_id().await })
            .await
            .map(String::as_str)
    }

    fn method_url(&self, method: &str) -> String {
        format!("{}/bot{}/{}", self.base_url, self.token, method)
    }

    pub async fn send_message(&self, chat_id: &str, content: &str) -> Result<(), TelegramError> {
        for (confirmed_parts, chunk) in split_telegram_message(content).into_iter().enumerate() {
            let request = SendMessageRequest {
                chat_id,
                text: chunk,
            };
            if let Err(mut error) = self.answered("sendMessage", Some(&request)).await {
                error.confirmed_parts = confirmed_parts;
                if confirmed_parts > 0 {
                    error.words = format!(
                        "Telegram confirmed the reply up to part {confirmed_parts}. {}",
                        error.words
                    );
                }
                return Err(error);
            }
        }
        Ok(())
    }

    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout_secs: u64,
    ) -> Result<Vec<TelegramUpdate>, TelegramError> {
        let request = GetUpdatesRequest {
            offset,
            timeout: timeout_secs,
            allowed_updates: &["message"],
        };
        Ok(self
            .call("getUpdates", Some(&request))
            .await?
            .unwrap_or_default())
    }

    async fn get_me_bot_id(&self) -> Result<String, TelegramError> {
        let user: TelegramUser = self
            .call("getMe", None::<&()>)
            .await?
            .ok_or_else(|| self.failed("answered getMe and named no bot"))?;
        Ok(user.id.to_string())
    }

    /// What `method` answers, or why it gave nothing.
    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        request: Option<&impl Serialize>,
    ) -> Result<Option<T>, TelegramError> {
        let response = self.answered(method, request).await?;
        let body: TelegramResponse<T> = response.json().await.map_err(|error| {
            self.failed(format_args!(
                "gave an answer to {method} that could not be read: {}",
                error.without_url()
            ))
        })?;
        if !body.ok {
            return Err(self.failed(format_args!(
                "refused {method}: {}",
                body.description
                    .unwrap_or_else(|| "it gave no reason".into())
            )));
        }
        Ok(body.result)
    }

    /// The answer to `method`, where its status says that it succeeded.
    async fn answered(
        &self,
        method: &str,
        request: Option<&impl Serialize>,
    ) -> Result<reqwest::Response, TelegramError> {
        let mut call = self.http.post(self.method_url(method));
        if let Some(request) = request {
            call = call.json(request);
        }
        // An error of the request's own names its address, which holds the
        // token.
        let response = crate::channel_gateway::delivery_response(call)
            .await
            .map_err(|error| {
                let crate::channel_gateway::DeliveryRequestError::Request(error) = error else {
                    return TelegramError {
                        unanswered: true,
                        ..self.failed(format_args!("redirected {method} but gave no confirmation"))
                    };
                };
                match ConnectFailure::beneath(&error) {
                    Some(why) => self.failed(format_args!("could not be reached: {why}")),
                    None => TelegramError {
                        unanswered: true,
                        ..self.failed(format_args!(
                            "gave no answer to {method}: {}",
                            error.without_url()
                        ))
                    },
                }
            })?;
        let status = response.status();
        match status.as_u16() {
            200..300 => Ok(response),
            401 => Err(self.failed(format_args!(
                "refused the bot token (HTTP {status}). Give Swage the token that BotFather shows \
                 for the bot, then restart it"
            ))),
            // What it answers for a token that is not written as one is.
            404 => Err(self.failed(format_args!(
                "does not know the bot token, or is not Telegram's address (HTTP {status})"
            ))),
            409 => Err(self.failed(format_args!(
                "refused {method} (HTTP {status}): another program or a webhook may be using this \
                 bot token"
            ))),
            400 if method == "sendMessage" => Err(self.failed(format_args!(
                "does not know that chat or would not take the text (HTTP {status})"
            ))),
            403 if method == "sendMessage" => Err(self.failed(format_args!(
                "refused the message because the bot is blocked or was removed from that chat (HTTP {status})"
            ))),
            429 if method == "sendMessage" => Err(self.failed(format_args!(
                "refused the message because the bot has sent too much for now (HTTP {status})"
            ))),
            _ if crate::channel_gateway::missing_upstream_answer(status) => Err(TelegramError {
                unanswered: true,
                ..self.failed(format_args!("gave no answer to {method} (HTTP {status})"))
            }),
            _ => Err(self.failed(format_args!("refused {method} (HTTP {status})"))),
        }
    }

    fn failed(&self, what: impl fmt::Display) -> TelegramError {
        let at = reqwest::Url::parse(&self.base_url).map_or_else(
            |_| "the address configured for it".to_owned(),
            |url| crate::settings::endpoint_origin(&url),
        );
        TelegramError {
            words: format!("Telegram at {at} {what}"),
            unanswered: false,
            confirmed_parts: 0,
        }
    }

    /// What has kept the messages sent to the bot from being read, from the
    /// first call that failed until one succeeds.
    pub fn problem(&self) -> Option<String> {
        self.problem
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_problem(&self, problem: Option<&TelegramError>) {
        *self.problem.lock().unwrap_or_else(PoisonError::into_inner) =
            problem.map(ToString::to_string);
    }
}

/// Why Telegram did not do as it was asked, in words for a person. They hold
/// nothing of the bot's token.
#[derive(Debug, thiserror::Error)]
#[error("{words}")]
pub struct TelegramError {
    words: String,
    /// Whether Telegram may have done it all the same: the request went out
    /// and nothing said what became of it.
    pub(crate) unanswered: bool,
    /// Successful sendMessage calls before the one that failed.
    pub(crate) confirmed_parts: usize,
}

impl From<TelegramError> for GatewayError {
    fn from(error: TelegramError) -> Self {
        Self::DeliveryFailed(error.words)
    }
}

#[derive(Serialize)]
struct GetUpdatesRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    offset: Option<i64>,
    timeout: u64,
    allowed_updates: &'a [&'a str],
}

#[derive(Serialize)]
struct SendMessageRequest<'a> {
    chat_id: &'a str,
    text: &'a str,
}

#[derive(Debug, Deserialize)]
struct TelegramResponse<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TelegramUser {
    id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TelegramUpdate {
    update_id: i64,
    message: Option<TelegramMessage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TelegramMessage {
    chat: TelegramChat,
    from: Option<TelegramUser>,
    text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TelegramChat {
    id: i64,
    #[serde(rename = "type")]
    kind: String,
}

pub fn spawn_poll_loop_until_cancelled(
    state: AppState,
    shutdown: CancellationToken,
) -> Option<JoinHandle<()>> {
    let client = state.telegram.as_ref()?.clone();
    Some(tokio::spawn(async move {
        Box::pin(run_poll_loop(state, client, shutdown)).await;
    }))
}

async fn run_poll_loop(state: AppState, client: Arc<TelegramClient>, shutdown: CancellationToken) {
    info!("telegram polling loop started");
    let mut failing = false;
    let mut backoff = Duration::from_secs(1);

    loop {
        if shutdown.is_cancelled() {
            break;
        }

        let bot_id = match tokio::select! {
            () = shutdown.cancelled() => break,
            result = client.ensure_bot_id() => result,
        } {
            Ok(bot_id) => bot_id.to_string(),
            Err(error) => {
                warn!("{error}");
                client.set_problem(Some(&error));
                if !failing {
                    let _ = record_telegram_audit(
                        &state,
                        "polling_failed",
                        "telegram polling failed",
                        serde_json::json!({ "error": error.to_string() }),
                    )
                    .await;
                    failing = true;
                }
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(backoff) => {}
                }
                backoff = next_poll_backoff(backoff);
                continue;
            }
        };

        let cursor = match state.storage.get_channel_cursor("telegram", &bot_id).await {
            Ok(cursor) => cursor.and_then(|value| value.parse::<i64>().ok()),
            Err(error) => {
                warn!("failed to read telegram cursor: {error}");
                None
            }
        };
        let offset = cursor.map(|value| value + 1);
        let timeout_secs = state
            .active_config()
            .channels
            .telegram
            .as_ref()
            .map(|config| config.poll_timeout_secs)
            .unwrap_or(25);

        let updates = tokio::select! {
            () = shutdown.cancelled() => break,
            result = client.get_updates(offset, timeout_secs) => result,
        };

        match updates {
            Ok(updates) => {
                client.set_problem(None);
                if failing {
                    let _ = record_telegram_audit(
                        &state,
                        "polling_recovered",
                        "telegram polling recovered",
                        serde_json::json!({ "bot_id": bot_id }),
                    )
                    .await;
                    failing = false;
                }
                backoff = Duration::from_secs(1);
                if let Err(error) =
                    Box::pin(ingest_updates(&state, &client, &bot_id, updates)).await
                {
                    warn!("failed to ingest telegram updates: {error}");
                }
            }
            Err(error) => {
                warn!("{error}");
                client.set_problem(Some(&error));
                if !failing {
                    let _ = record_telegram_audit(
                        &state,
                        "polling_failed",
                        "telegram polling failed",
                        serde_json::json!({
                            "bot_id": bot_id,
                            "error": error.to_string(),
                        }),
                    )
                    .await;
                    failing = true;
                }
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(backoff) => {}
                }
                backoff = next_poll_backoff(backoff);
            }
        }
    }
}

fn next_poll_backoff(current: Duration) -> Duration {
    (current * 2).min(Duration::from_secs(60))
}

async fn ingest_updates(
    state: &AppState,
    client: &TelegramClient,
    bot_id: &str,
    updates: Vec<TelegramUpdate>,
) -> Result<(), GatewayError> {
    if updates.is_empty() {
        return Ok(());
    }

    let mut messages = Vec::new();
    let mut controls = Vec::new();
    let mut unsupported = Vec::new();
    let mut max_update_id = i64::MIN;
    for update in updates {
        max_update_id = max_update_id.max(update.update_id);
        let Some(message) = update.message else {
            unsupported.push((update.update_id, "missing_message"));
            continue;
        };
        if message.chat.kind != "private" {
            unsupported.push((update.update_id, "non_private_chat"));
            continue;
        }
        let Some(text) = message.text else {
            unsupported.push((update.update_id, "non_text_message"));
            continue;
        };
        if let Some(code) = link_code_from_text(&text) {
            controls.push(LinkControl {
                update_id: update.update_id.to_string(),
                chat_id: message.chat.id.to_string(),
                code,
            });
            continue;
        }
        messages.push(NewChannelInboundMessage {
            integration: "telegram".into(),
            account: bot_id.to_string(),
            conversation: message.chat.id.to_string(),
            external_id: update.update_id.to_string(),
            sender: message
                .from
                .map(|from| from.id.to_string())
                .unwrap_or_else(|| message.chat.id.to_string()),
            content: text,
        });
    }

    let inserted = state
        .storage
        .ingest_channel_inbound(messages, "telegram", bot_id, &max_update_id.to_string())
        .await?;
    for (update_id, reason) in unsupported {
        if let Err(error) = record_unsupported_update(state, bot_id, update_id, reason).await {
            warn!("failed to audit unsupported telegram update: {error}");
        }
    }
    for control in controls {
        if let Err(error) = redeem_link_control(state, client, bot_id, control).await {
            warn!("failed to redeem telegram link control: {error}");
        }
    }
    if inserted > 0 {
        crate::channel_gateway::drain_channel_queue_checked(state).await?;
    }
    Ok(())
}

#[derive(Debug)]
struct LinkControl {
    update_id: String,
    chat_id: String,
    code: String,
}

fn link_code_from_text(text: &str) -> Option<String> {
    let trimmed = text.trim();
    for prefix in ["/link ", "/start "] {
        if let Some(code) = trimmed.strip_prefix(prefix) {
            let code = code.trim();
            if !code.is_empty() {
                return Some(code.to_string());
            }
        }
    }
    None
}

async fn redeem_link_control(
    state: &AppState,
    client: &TelegramClient,
    bot_id: &str,
    control: LinkControl,
) -> Result<(), GatewayError> {
    let record = state
        .storage
        .list_channel_link_codes()
        .await?
        .into_iter()
        .find(|record| record.code == control.code);

    let Some(record) = record else {
        client
            .send_message(
                &control.chat_id,
                "That link code is invalid or has expired.",
            )
            .await?;
        return Ok(());
    };

    if record.expires_at < chrono::Utc::now() || record.integration != "telegram" {
        client
            .send_message(
                &control.chat_id,
                "That link code is invalid or has expired.",
            )
            .await?;
        return Ok(());
    }

    let response = crate::onboarding::create_channel_link_with_code(
        state,
        CreateChannelLinkRequest {
            integration: "telegram".into(),
            account: bot_id.to_string(),
            conversation: control.chat_id.clone(),
            topic_id: record.topic_id,
            agent_id: record.agent_id,
            home_target: record
                .home_target
                .map(serde_json::from_value)
                .transpose()
                .map_err(|error| GatewayError::ValidationError(error.to_string()))?
                .or(Some(DeliveryTarget::Channel {
                    integration: ExternalChannelIntegration::Telegram,
                    account: bot_id.to_string(),
                    conversation: control.chat_id.clone(),
                })),
        },
        Some(&control.code),
    )
    .await?;
    record_telegram_audit(
        state,
        "link_redeemed",
        "telegram link code redeemed",
        serde_json::json!({
            "bot_id": bot_id,
            "chat_id": control.chat_id,
            "update_id": control.update_id,
            "session_id": response.session_id,
        }),
    )
    .await?;
    client
        .send_message(&response.conversation, "Telegram is linked to Swage.")
        .await?;
    Ok(())
}

async fn record_unsupported_update(
    state: &AppState,
    bot_id: &str,
    update_id: i64,
    reason: &str,
) -> Result<(), GatewayError> {
    record_telegram_audit(
        state,
        "unsupported_update",
        "telegram update ignored",
        serde_json::json!({
            "bot_id": bot_id,
            "update_id": update_id,
            "reason": reason,
        }),
    )
    .await
}

async fn record_telegram_audit(
    state: &AppState,
    event_kind: &str,
    summary: &str,
    metadata: serde_json::Value,
) -> Result<(), GatewayError> {
    state
        .storage
        .create_audit_event(NewAuditEvent {
            id: Uuid::new_v4().to_string(),
            session_id: None,
            entity_kind: "telegram_channel".into(),
            entity_id: "telegram".into(),
            event_kind: event_kind.into(),
            summary: summary.into(),
            metadata,
        })
        .await?;
    Ok(())
}

pub fn split_telegram_message(content: &str) -> Vec<&str> {
    let mut chunks = vec![first_part(content)];
    let mut rest = &content[chunks[0].len()..];
    while !rest.is_empty() {
        let chunk = first_part(rest);
        chunks.push(chunk);
        rest = &rest[chunk.len()..];
    }
    chunks
}

/// As much of the start of `content` as Telegram takes in one message.
pub(crate) fn first_part(content: &str) -> &str {
    let mut units = 0;
    let end = content.char_indices().find_map(|(at, character)| {
        units += character.len_utf16();
        (units > TELEGRAM_MESSAGE_LIMIT_UTF16).then_some(at)
    });
    &content[..end.unwrap_or(content.len())]
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::Path;
    use std::pin::Pin;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };

    use async_trait::async_trait;
    use axum::{
        Json, Router, extract::State, http::StatusCode, response::IntoResponse, routing::post,
    };
    use futures::StreamExt as _;
    use serde::Deserialize;
    use serde_json::json;
    use tokio::net::TcpListener;
    use tokio::sync::{Notify, oneshot};
    use tokio_util::sync::CancellationToken;

    use super::*;
    use swage_core::{
        CompletionRequest, CompletionResponse, ProviderError, StreamChunk, ToolCompletionRequest,
        ToolCompletionResponse,
    };
    use swage_protocol::client::channel::CreateChannelLinkCodeRequest;
    use swage_provider::LlmProvider;
    use swage_storage::{
        AuditStore, ChannelLinkStore, ChannelQueueStore, DeliveryStore, SessionStore,
        SqliteStorage, ThreadStore, TurnStore, model::TurnState,
    };

    #[test]
    fn split_message_respects_utf16_limit() {
        let content = "a".repeat(4097);
        let chunks = split_telegram_message(&content);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].encode_utf16().count(), 4096);
        assert_eq!(chunks[1].encode_utf16().count(), 1);
    }

    #[test]
    fn split_message_does_not_split_surrogate_pair() {
        let content = format!("{}🙂", "a".repeat(4095));
        let chunks = split_telegram_message(&content);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].encode_utf16().count(), 4095);
        assert_eq!(chunks[1], "🙂");
    }

    #[test]
    fn telegram_client_config_debug_redacts_token() {
        let config = TelegramClientConfig {
            base_url: "https://api.telegram.org".into(),
            token: "123456:secret-token".into(),
            request_timeout: Duration::from_secs(30),
        };

        let rendered = format!("{config:?}");

        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("123456:secret-token"));
    }

    #[test]
    fn telegram_client_new_does_not_call_get_me() {
        let client = TelegramClient::new(TelegramClientConfig {
            base_url: "http://127.0.0.1:9".into(),
            token: "test-token".into(),
            request_timeout: Duration::from_millis(1),
        })
        .expect("client construction should not depend on Telegram availability");

        assert!(client.bot_id().is_none());
    }

    #[test]
    fn poll_backoff_progresses_and_caps() {
        let mut backoff = Duration::from_secs(1);
        let mut observed = Vec::new();

        for _ in 0..8 {
            backoff = next_poll_backoff(backoff);
            observed.push(backoff);
        }

        assert_eq!(
            observed,
            vec![
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(16),
                Duration::from_secs(32),
                Duration::from_secs(60),
                Duration::from_secs(60),
                Duration::from_secs(60),
            ]
        );
    }

    struct MockProvider {
        rounds: Mutex<VecDeque<Vec<StreamChunk>>>,
    }

    impl MockProvider {
        fn new(rounds: Vec<Vec<StreamChunk>>) -> Self {
            Self {
                rounds: Mutex::new(rounds.into()),
            }
        }

        fn text_round(content: &str) -> Vec<StreamChunk> {
            vec![
                StreamChunk::Delta {
                    content: content.into(),
                },
                StreamChunk::Done {
                    finish_reason: None,
                },
            ]
        }
    }

    #[async_trait]
    impl LlmProvider for MockProvider {
        fn model_id(&self) -> &str {
            "telegram-test"
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("telegram tests use streaming only")
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("telegram tests use streaming only")
        }

        fn stream(
            &self,
            _request: CompletionRequest,
        ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
            let chunks = self.rounds.lock().unwrap().pop_front().unwrap_or_else(|| {
                vec![StreamChunk::Done {
                    finish_reason: None,
                }]
            });
            Box::pin(futures::stream::iter(chunks))
        }
    }

    struct GatedProvider {
        rounds: Mutex<VecDeque<GatedRound>>,
        requests: Arc<Mutex<Vec<CompletionRequest>>>,
    }

    struct GatedRound {
        started: Option<oneshot::Sender<()>>,
        release: oneshot::Receiver<()>,
        content: String,
    }

    impl GatedProvider {
        fn new(rounds: Vec<(oneshot::Sender<()>, oneshot::Receiver<()>, &str)>) -> Self {
            Self {
                rounds: Mutex::new(
                    rounds
                        .into_iter()
                        .map(|(started, release, content)| GatedRound {
                            started: Some(started),
                            release,
                            content: content.into(),
                        })
                        .collect(),
                ),
                requests: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn requests(&self) -> Arc<Mutex<Vec<CompletionRequest>>> {
            self.requests.clone()
        }
    }

    #[async_trait]
    impl LlmProvider for GatedProvider {
        fn model_id(&self) -> &str {
            "telegram-gated-test"
        }

        async fn complete(
            &self,
            _request: CompletionRequest,
        ) -> Result<CompletionResponse, ProviderError> {
            unreachable!("telegram tests use streaming only")
        }

        async fn complete_with_tools(
            &self,
            _request: ToolCompletionRequest,
        ) -> Result<ToolCompletionResponse, ProviderError> {
            unreachable!("telegram tests use streaming only")
        }

        fn stream(
            &self,
            request: CompletionRequest,
        ) -> Pin<Box<dyn futures::Stream<Item = StreamChunk> + Send>> {
            self.requests.lock().unwrap().push(request);
            let mut round = self
                .rounds
                .lock()
                .unwrap()
                .pop_front()
                .expect("no more gated rounds configured");
            let content = round.content.clone();
            if let Some(started) = round.started.take() {
                let _ = started.send(());
            }
            Box::pin(
                futures::stream::once(async move {
                    let _ = round.release.await;
                    StreamChunk::Delta { content }
                })
                .chain(futures::stream::once(async {
                    StreamChunk::Done {
                        finish_reason: None,
                    }
                })),
            )
        }
    }

    #[derive(Clone, Default)]
    struct MockTelegramState {
        updates: Arc<Mutex<Vec<TelegramUpdate>>>,
        sent: Arc<Mutex<Vec<SentTelegramMessage>>>,
        sent_changed: Arc<Notify>,
        offsets: Arc<Mutex<Vec<Option<i64>>>>,
        fail_send: Arc<AtomicBool>,
        lose_answer: Arc<AtomicBool>,
    }

    impl MockTelegramState {
        async fn wait_for_reply(&self, chat_id: &str, text: &str) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let changed = self.sent_changed.notified();
                    if self
                        .sent
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|message| message.chat_id == chat_id && message.text == text)
                    {
                        return;
                    }
                    changed.await;
                }
            })
            .await
            .expect("mock Telegram should receive the completed turn's reply");
        }

        fn push_update(&self, update_id: i64, chat_id: i64, text: &str) {
            self.updates.lock().unwrap().push(TelegramUpdate {
                update_id,
                message: Some(TelegramMessage {
                    chat: TelegramChat {
                        id: chat_id,
                        kind: "private".into(),
                    },
                    from: Some(TelegramUser { id: chat_id }),
                    text: Some(text.into()),
                }),
            });
        }

        fn push_non_private_update(&self, update_id: i64, chat_id: i64, text: &str) {
            self.updates.lock().unwrap().push(TelegramUpdate {
                update_id,
                message: Some(TelegramMessage {
                    chat: TelegramChat {
                        id: chat_id,
                        kind: "group".into(),
                    },
                    from: Some(TelegramUser { id: chat_id }),
                    text: Some(text.into()),
                }),
            });
        }

        fn push_non_text_update(&self, update_id: i64, chat_id: i64) {
            self.updates.lock().unwrap().push(TelegramUpdate {
                update_id,
                message: Some(TelegramMessage {
                    chat: TelegramChat {
                        id: chat_id,
                        kind: "private".into(),
                    },
                    from: Some(TelegramUser { id: chat_id }),
                    text: None,
                }),
            });
        }
    }

    #[derive(Debug, Clone, Deserialize)]
    struct SentTelegramMessage {
        chat_id: String,
        text: String,
    }

    #[derive(Debug, Deserialize)]
    struct GetUpdatesBody {
        offset: Option<i64>,
    }

    async fn start_mock_telegram() -> (String, MockTelegramState) {
        async fn get_me() -> Json<serde_json::Value> {
            Json(json!({
                "ok": true,
                "result": { "id": 12345 }
            }))
        }

        async fn send_message(
            State(state): State<MockTelegramState>,
            Json(body): Json<SentTelegramMessage>,
        ) -> axum::response::Response {
            if state.fail_send.load(Ordering::SeqCst) {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({
                        "ok": false,
                        "description": "forced failure"
                    })),
                )
                    .into_response();
            }
            state.sent.lock().unwrap().push(body);
            state.sent_changed.notify_one();
            if state.lose_answer.load(Ordering::SeqCst) {
                return StatusCode::GATEWAY_TIMEOUT.into_response();
            }
            Json(json!({
                "ok": true,
                "result": { "message_id": 1 }
            }))
            .into_response()
        }

        async fn get_updates(
            State(state): State<MockTelegramState>,
            Json(body): Json<GetUpdatesBody>,
        ) -> Json<serde_json::Value> {
            state.offsets.lock().unwrap().push(body.offset);
            let updates = state
                .updates
                .lock()
                .unwrap()
                .iter()
                .filter(|update| {
                    body.offset
                        .map(|offset| update.update_id >= offset)
                        .unwrap_or(true)
                })
                .cloned()
                .collect::<Vec<_>>();
            Json(json!({
                "ok": true,
                "result": updates,
            }))
        }

        let state = MockTelegramState::default();
        let app = Router::new()
            .route("/bot{token}/getMe", post(get_me))
            .route("/bot{token}/getUpdates", post(get_updates))
            .route("/bot{token}/sendMessage", post(send_message))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state)
    }

    async fn connect_mock_client(base_url: String) -> Arc<TelegramClient> {
        Arc::new(
            TelegramClient::connect(TelegramClientConfig {
                base_url,
                token: "test-token".into(),
                request_timeout: Duration::from_secs(5),
            })
            .await
            .unwrap(),
        )
    }

    fn test_state(
        storage: Arc<SqliteStorage>,
        provider: impl LlmProvider + 'static,
        client: Arc<TelegramClient>,
    ) -> AppState {
        let mut state = AppState::for_test(
            Arc::clone(&storage) as Arc<dyn swage_storage::store::Storage>,
            Arc::clone(&storage) as Arc<dyn swage_storage::store::TopicStore>,
            Arc::new(provider),
            swage_config::ResolvedConfig::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state.telegram = Some(client);
        state
    }

    fn file_state(
        db_path: &Path,
        provider: impl LlmProvider + 'static,
        client: Arc<TelegramClient>,
    ) -> (AppState, Arc<SqliteStorage>) {
        let storage = Arc::new(SqliteStorage::open(db_path).unwrap());
        let state = test_state(storage.clone(), provider, client);
        (state, storage)
    }

    async fn issue_link_code(state: &AppState) -> String {
        crate::onboarding::create_channel_link_code(
            state,
            CreateChannelLinkCodeRequest {
                integration: ExternalChannelIntegration::Telegram,
                topic_id: None,
                agent_id: None,
                home_target: None,
            },
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap()
        .link_code
    }

    async fn poll_once(state: &AppState, client: &TelegramClient) -> Result<(), GatewayError> {
        let bot_id = client.ensure_bot_id().await?.to_string();
        let cursor = state
            .storage
            .get_channel_cursor("telegram", &bot_id)
            .await?
            .and_then(|value| value.parse::<i64>().ok());
        let updates = client.get_updates(cursor.map(|value| value + 1), 0).await?;
        Box::pin(ingest_updates(state, client, &bot_id, updates)).await
    }

    async fn link_chat(
        state: &AppState,
        client: &TelegramClient,
        telegram: &MockTelegramState,
        update_id: i64,
        chat_id: i64,
    ) {
        let code = issue_link_code(state).await;
        telegram.push_update(update_id, chat_id, &format!("/link {code}"));
        Box::pin(poll_once(state, client)).await.unwrap();
    }

    async fn assert_queued_telegram_messages(storage: &SqliteStorage, session_id: uuid::Uuid) {
        // Inbox readers exclude inputs already owned by the turn queue.
        // Read that queue and its inbox attribution in one snapshot.
        let pending = storage
            .with_conn(move |conn| {
                let mut statement = conn.prepare(
                    "SELECT q.content, m.state, m.turn_id
                     FROM turn_queue q
                     JOIN turn_queue_channel_messages a ON a.queued_id = q.id
                     JOIN channel_inbound_messages m ON m.id = a.message_id
                     WHERE q.session_id = ?1
                     ORDER BY q.seq",
                )?;
                let rows = statement.query_map([session_id.to_string()], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                })?;
                rows.collect::<Result<Vec<_>, _>>()
            })
            .await
            .unwrap();
        assert_eq!(
            pending,
            vec![
                ("B".into(), "pending".into(), None),
                ("C".into(), "pending".into(), None)
            ],
            "follow-ups must wait in arrival order with pending inbox attribution"
        );
    }

    async fn wait_for_delivery(storage: &SqliteStorage) -> Vec<swage_storage::DeliveryRecord> {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let deliveries = storage.list_delivery_records().await.unwrap();
                if !deliveries.is_empty() {
                    return deliveries;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the completed delivery attempt must be recorded")
    }

    async fn recover_and_drain_queues_at_startup(state: &AppState) {
        state
            .storage
            .requeue_presented_for_inflight_turns()
            .await
            .unwrap();
        crate::shutdown::recover_orphaned_turns(
            state.storage.as_ref(),
            state.topic_store.as_ref(),
            &state.message_router(),
        )
        .await
        .unwrap();
        crate::turn_queue::drain_queues_at_startup(state)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn polling_returns_while_the_channel_turn_is_still_running() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let (started, reached) = oneshot::channel();
        let (release, waiting) = oneshot::channel();
        let state = test_state(
            storage,
            GatedProvider::new(vec![(started, waiting, "reply")]),
            client.clone(),
        );
        link_chat(&state, &client, &telegram, 1, 777).await;
        telegram.push_update(2, 777, "first");
        let polling_state = state.clone();
        let polling_client = client.clone();
        let mut poll =
            tokio::spawn(async move { poll_once(&polling_state, &polling_client).await });
        reached.await.unwrap();
        let returned = tokio::time::timeout(Duration::from_secs(1), &mut poll).await;
        release.send(()).unwrap();
        assert!(
            returned.is_ok(),
            "polling must return before the active model turn finishes"
        );
        returned.unwrap().unwrap().unwrap();
        telegram.wait_for_reply("777", "reply").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn link_and_reply_journey_uses_same_telegram_chat() {
        let (base_url, telegram_state) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![MockProvider::text_round("telegram reply")]),
            client.clone(),
        );

        Box::pin(link_chat(&state, &client, &telegram_state, 1, 777)).await;
        telegram_state.push_update(2, 777, "hello");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        telegram_state.wait_for_reply("777", "telegram reply").await;

        let sent = telegram_state.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].chat_id, "777");
        assert_eq!(sent[0].text, "Telegram is linked to Swage.");
        assert_eq!(sent[1].chat_id, "777");
        assert_eq!(sent[1].text, "telegram reply");

        let deliveries = wait_for_delivery(&storage).await;
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].status, "sent");
        assert_eq!(deliveries[0].content, "telegram reply");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_telegram_took_without_confirming_is_uncertain() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![MockProvider::text_round("telegram reply")]),
            client.clone(),
        );
        Box::pin(link_chat(&state, &client, &telegram, 1, 777)).await;
        let mut events = state.broadcast.subscribe();
        telegram.lose_answer.store(true, Ordering::SeqCst);
        telegram.push_update(2, 777, "hello");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        telegram.wait_for_reply("777", "telegram reply").await;
        let deliveries = wait_for_delivery(&storage).await;
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].status, "uncertain");
        let session_id = deliveries[0].session_id.unwrap();
        let log = crate::channel_gateway::read_delivery_log(
            &state,
            swage_protocol::channel::DeliveryLogQuery { session_id },
        )
        .await;
        assert_eq!(log.deliveries[0].status, "uncertain");
        let channels = crate::channel_gateway::list_channel_statuses(&state)
            .await
            .unwrap();
        let channel = channels
            .channels
            .iter()
            .find(|c| c.integration == "telegram")
            .unwrap();
        assert_eq!(channel.delivery_count, 0);
        assert_eq!(channel.last_delivery_at, None);
        let uncertain = channel.uncertain_replies.as_ref().unwrap();
        assert_eq!(uncertain.count, 1);
        assert_eq!(uncertain.conversation, "777");
        assert_eq!(uncertain.latest_at, deliveries[0].delivered_at);
        let notice = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let crate::websocket::ServerEvent::MessageAppended {
                    session_id: id,
                    message,
                } = events.recv().await.unwrap()
                    && id == session_id
                    && message.content.contains("may have arrived")
                {
                    break message;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(notice.turn_id, deliveries[0].turn_id);
        assert_eq!(notice.origin, swage_storage::MessageOrigin::Platform);
        assert!(notice.content.contains("777"));
        let messages = state
            .storage
            .list_messages_by_thread(notice.thread_id)
            .await
            .unwrap();
        assert!(
            messages
                .iter()
                .any(|m| m.id == notice.id && m.content == notice.content)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn link_codes_last_a_day_and_survive_reconstruction_until_redeemed() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let root = tempfile::tempdir().unwrap();
        let database = root.path().join("codes.db");
        let (state, storage) = file_state(&database, MockProvider::new(vec![]), client.clone());
        let before = chrono::Utc::now();
        let code = issue_link_code(&state).await;
        let after = chrono::Utc::now();
        drop(state);
        drop(storage);
        let (rebuilt, storage) = file_state(&database, MockProvider::new(vec![]), client.clone());
        let swage_protocol::client::channel::ChannelLinkCodeListResponse(visible) =
            crate::onboarding::list_channel_link_codes(&rebuilt)
                .await
                .unwrap();
        assert_eq!(
            visible.len(),
            1,
            "an unredeemed code must survive application reconstruction"
        );
        assert_eq!(visible[0].link_code, code);
        assert!(
            visible[0].expires_at >= before + chrono::Duration::hours(24)
                && visible[0].expires_at <= after + chrono::Duration::hours(24),
            "expiry must be between issuance bounds plus 24 hours"
        );
        assert_eq!(
            crate::onboarding::list_channel_link_codes(&rebuilt)
                .await
                .unwrap()
                .0[0]
                .link_code,
            code
        );
        assert!(
            storage.list_channel_links().await.unwrap().is_empty(),
            "reading a code must not create a link"
        );
        telegram.push_update(1, 777, &format!("/link {code}"));
        poll_once(&rebuilt, &client).await.unwrap();
        assert!(
            crate::onboarding::list_channel_link_codes(&rebuilt)
                .await
                .unwrap()
                .0
                .is_empty(),
            "redemption must remove a code from the readable view"
        );
        telegram.push_update(2, 888, &format!("/link {code}"));
        poll_once(&rebuilt, &client).await.unwrap();
        assert_eq!(storage.list_channel_links().await.unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn invalid_link_destination_does_not_consume_the_code() {
        let (base_url, _) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(storage.clone(), MockProvider::new(vec![]), client.clone());
        let code = crate::onboarding::create_channel_link_code(
            &state,
            CreateChannelLinkCodeRequest {
                integration: ExternalChannelIntegration::Telegram,
                topic_id: Some(uuid::Uuid::new_v4()),
                agent_id: None,
                home_target: None,
            },
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap()
        .link_code;
        let result = redeem_link_control(
            &state,
            &client,
            client.bot_id().unwrap(),
            LinkControl {
                update_id: "1".into(),
                chat_id: "777".into(),
                code: code.clone(),
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            crate::onboarding::list_channel_link_codes(&state)
                .await
                .unwrap()
                .0
                .iter()
                .map(|record| record.link_code.as_str())
                .collect::<Vec<_>>(),
            vec![code.as_str()],
            "validation failure must leave the code retrievable"
        );
        assert!(storage.list_channel_links().await.unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn link_code_is_single_use() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![MockProvider::text_round("unused")]),
            client.clone(),
        );
        let code = issue_link_code(&state).await;

        telegram.push_update(1, 777, &format!("/link {code}"));
        Box::pin(poll_once(&state, &client)).await.unwrap();
        telegram.push_update(2, 888, &format!("/link {code}"));
        Box::pin(poll_once(&state, &client)).await.unwrap();

        let links = storage.list_channel_links().await.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].conversation, "777");
        let sent = telegram.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].chat_id, "888");
        assert_eq!(sent[1].text, "That link code is invalid or has expired.");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn expired_link_code_is_rejected_without_creating_link() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![MockProvider::text_round("unused")]),
            client.clone(),
        );
        let code = issue_link_code(&state).await;
        let expired_code = code.clone();
        storage
            .with_conn(move |conn| {
                conn.execute(
                    "UPDATE channel_link_codes SET expires_at = ?1 WHERE code = ?2",
                    [
                        (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339(),
                        expired_code,
                    ],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        telegram.push_update(1, 777, &format!("/link {code}"));
        Box::pin(poll_once(&state, &client)).await.unwrap();

        assert!(storage.list_channel_links().await.unwrap().is_empty());
        let sent = telegram.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, "That link code is invalid or has expired.");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn link_redemption_survives_periodic_drain_race() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![MockProvider::text_round("unused")]),
            client.clone(),
        );
        let bot_id = client.bot_id().unwrap().to_string();
        let code = issue_link_code(&state).await;
        let update_id = "1".to_string();
        let chat_id = "777".to_string();

        // Reproduce the pre-fix interleaving: ingest commits the /link row,
        // the periodic queue drain sees an unlinked origin and discards it,
        // then redemption runs against the same control update.
        storage
            .ingest_channel_inbound(
                vec![NewChannelInboundMessage {
                    integration: "telegram".into(),
                    account: bot_id.clone(),
                    conversation: chat_id.clone(),
                    external_id: update_id.clone(),
                    sender: chat_id.clone(),
                    content: format!("/link {code}"),
                }],
                "telegram",
                &bot_id,
                &update_id,
            )
            .await
            .unwrap();
        crate::channel_gateway::drain_channel_queue_checked(&state)
            .await
            .unwrap();

        redeem_link_control(
            &state,
            &client,
            &bot_id,
            LinkControl {
                update_id,
                chat_id: chat_id.clone(),
                code,
            },
        )
        .await
        .unwrap();

        let links = storage.list_channel_links().await.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].conversation, chat_id);
        let sent = telegram.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].text, "Telegram is linked to Swage.");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restart_polling_resumes_offset_without_replaying_update() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("telegram-restart.db");
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;

        let (state, storage) = file_state(
            &db_path,
            MockProvider::new(vec![MockProvider::text_round("before restart")]),
            client.clone(),
        );
        Box::pin(link_chat(&state, &client, &telegram, 1, 777)).await;
        telegram.push_update(2, 777, "before");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        telegram.wait_for_reply("777", "before restart").await;
        let first_session = storage
            .find_session_by_channel_origin("telegram", client.bot_id().unwrap(), "777")
            .await
            .unwrap()
            .unwrap()
            .id;

        let (restarted, restarted_storage) = file_state(
            &db_path,
            MockProvider::new(vec![MockProvider::text_round("after restart")]),
            client.clone(),
        );
        telegram.push_update(3, 777, "after");
        Box::pin(poll_once(&restarted, &client)).await.unwrap();
        telegram.wait_for_reply("777", "after restart").await;

        assert!(
            telegram.offsets.lock().unwrap().contains(&Some(3)),
            "restarted poll should request offset after the last persisted update"
        );
        let session_after_restart = restarted_storage
            .find_session_by_channel_origin("telegram", client.bot_id().unwrap(), "777")
            .await
            .unwrap()
            .unwrap()
            .id;
        assert_eq!(first_session, session_after_restart);
        let turns = restarted_storage
            .list_turns_by_thread(
                restarted_storage
                    .list_by_session(first_session)
                    .await
                    .unwrap()[0]
                    .id,
            )
            .await
            .unwrap();
        let user_inputs: Vec<_> = turns
            .iter()
            .filter_map(|turn| turn.user_input.as_deref())
            .collect();
        assert_eq!(user_inputs, vec!["before", "after"]);
    }

    /// Linking a chat again moves it: the next message reaches the
    /// conversation the new link opened, in the topic its code named, and
    /// the one it reached before is left as it was.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_chat_linked_again_to_another_topic_reaches_its_new_conversation() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![
                MockProvider::text_round("first reply"),
                MockProvider::text_round("second reply"),
            ]),
            client.clone(),
        );
        let bot_id = client.ensure_bot_id().await.unwrap().to_string();
        let linked = || async {
            storage
                .get_channel_link("telegram", &bot_id, "777")
                .await
                .unwrap()
                .expect("the chat is linked")
        };

        Box::pin(link_chat(&state, &client, &telegram, 1, 777)).await;
        telegram.push_update(2, 777, "to the first");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        telegram.wait_for_reply("777", "first reply").await;
        let first = linked().await;

        let topic = swage_storage::TopicStore::create(
            storage.as_ref(),
            swage_storage::NewTopic {
                name: "Moved here".into(),
                slug: "moved-here".into(),
            },
        )
        .await
        .unwrap();
        let code = crate::onboarding::create_channel_link_code(
            &state,
            CreateChannelLinkCodeRequest {
                integration: ExternalChannelIntegration::Telegram,
                topic_id: Some(topic.id),
                agent_id: None,
                home_target: None,
            },
            crate::config_change::ConfigChangeCaller::OPERATOR_HTTP,
        )
        .await
        .unwrap()
        .link_code;
        telegram.push_update(3, 777, &format!("/link {code}"));
        Box::pin(poll_once(&state, &client)).await.unwrap();
        telegram.push_update(4, 777, "to the second");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        telegram.wait_for_reply("777", "second reply").await;

        let second = linked().await;
        assert_eq!(second.topic_id, topic.id);
        assert_ne!(first.session_id, second.session_id);
        for (link, said) in [(first, "to the first"), (second, "to the second")] {
            let threads = storage
                .list_by_session(link.session_id.unwrap())
                .await
                .unwrap();
            let turns = storage.list_turns_by_thread(threads[0].id).await.unwrap();
            let heard: Vec<_> = turns
                .iter()
                .filter_map(|turn| turn.user_input.as_deref())
                .collect();
            assert_eq!(heard, [said]);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn queued_mid_turn_messages_are_presented_together_next_turn() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let (first_started_tx, first_started_rx) = oneshot::channel();
        let (first_release_tx, first_release_rx) = oneshot::channel();
        let (second_started_tx, second_started_rx) = oneshot::channel();
        let (second_release_tx, second_release_rx) = oneshot::channel();
        let provider = GatedProvider::new(vec![
            (first_started_tx, first_release_rx, "first reply"),
            (second_started_tx, second_release_rx, "batched reply"),
        ]);
        let requests = provider.requests();
        let state = test_state(storage.clone(), provider, client.clone());

        Box::pin(link_chat(&state, &client, &telegram, 1, 777)).await;
        telegram.push_update(2, 777, "A");
        let first_state = state.clone();
        let first_client = client.clone();
        let first_poll = tokio::spawn(async move {
            Box::pin(poll_once(&first_state, &first_client))
                .await
                .unwrap();
        });
        first_started_rx.await.unwrap();

        telegram.push_update(3, 777, "B");
        telegram.push_update(4, 777, "C");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        let session_id = storage
            .find_session_by_channel_origin("telegram", client.bot_id().unwrap(), "777")
            .await
            .unwrap()
            .unwrap()
            .id;
        assert_queued_telegram_messages(&storage, session_id).await;

        first_release_tx.send(()).unwrap();
        first_poll.await.unwrap();

        second_started_rx.await.unwrap();
        second_release_tx.send(()).unwrap();
        telegram.wait_for_reply("777", "batched reply").await;

        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        // Queued inputs are separate message rows in the same request; the
        // first, which opens the turn, carries the time it began.
        let second_prompt = requests[1]
            .messages
            .iter()
            .map(crate::test_support::said)
            .collect::<Vec<_>>()
            .join("\n\n");
        assert!(
            second_prompt.contains("B\n\nC"),
            "second turn should present queued Telegram messages together; prompt was {second_prompt:?}"
        );
        let sent = telegram.sent.lock().unwrap().clone();
        assert_eq!(sent.last().unwrap().text, "batched reply");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restart_drains_messages_received_while_prior_turn_was_in_flight() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("telegram-requeue.db");
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;

        let (state, storage) = file_state(&db_path, MockProvider::new(vec![]), client.clone());
        Box::pin(link_chat(&state, &client, &telegram, 1, 777)).await;
        let session = storage
            .find_session_by_channel_origin("telegram", client.bot_id().unwrap(), "777")
            .await
            .unwrap()
            .unwrap();
        let turn_id =
            crate::automated_turn::create_placeholder_turn(&state, session.id, "gateway", "A")
                .await
                .unwrap();
        state
            .occupy_session(session.id, CancellationToken::new())
            .await;

        telegram.push_update(2, 777, "B");
        telegram.push_update(3, 777, "C");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        assert_queued_telegram_messages(&storage, session.id).await;

        let (restarted, restarted_storage) = file_state(
            &db_path,
            MockProvider::new(vec![MockProvider::text_round("after crash")]),
            client.clone(),
        );
        recover_and_drain_queues_at_startup(&restarted).await;
        telegram.wait_for_reply("777", "after crash").await;

        assert!(
            telegram.offsets.lock().unwrap().contains(&Some(2)),
            "second poll should have consumed B/C through getUpdates"
        );
        assert_eq!(
            restarted_storage
                .get_channel_cursor("telegram", client.bot_id().unwrap())
                .await
                .unwrap()
                .as_deref(),
            Some("3")
        );
        let session = restarted_storage
            .find_session_by_channel_origin("telegram", client.bot_id().unwrap(), "777")
            .await
            .unwrap()
            .unwrap();
        let thread = restarted_storage.list_by_session(session.id).await.unwrap()[0].clone();
        let turns = restarted_storage
            .list_turns_by_thread(thread.id)
            .await
            .unwrap();
        assert!(
            turns.iter().any(|turn| turn.state == TurnState::Interrupted
                && turn.id == turn_id
                && turn.user_input.as_deref() == Some("A")),
            "orphaned claimed turn should be interrupted"
        );
        assert!(
            turns
                .iter()
                .any(|turn| turn.user_input.as_deref() == Some("B\n\nC")
                    && turn.assistant_response.as_deref() == Some("after crash")),
            "pending messages should be presented together after restart; turns were {turns:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unlinked_chat_is_discarded_without_session_or_reply() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![MockProvider::text_round("should not run")]),
            client.clone(),
        );

        telegram.push_update(7, 999, "stranger");
        telegram.push_non_text_update(8, 999);
        Box::pin(poll_once(&state, &client)).await.unwrap();

        assert!(
            storage
                .find_session_by_channel_origin("telegram", client.bot_id().unwrap(), "999")
                .await
                .unwrap()
                .is_none()
        );
        assert!(telegram.sent.lock().unwrap().is_empty());
        assert_eq!(
            storage
                .get_channel_cursor("telegram", client.bot_id().unwrap())
                .await
                .unwrap()
                .as_deref(),
            Some("8")
        );
        let audits = storage.list_audit_events().await.unwrap();
        assert!(
            audits
                .iter()
                .any(|event| event.event_kind == "unsupported_update")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn non_private_chat_is_ignored_without_queueing_or_reply() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![MockProvider::text_round("should not run")]),
            client.clone(),
        );
        let code = issue_link_code(&state).await;

        telegram.push_non_private_update(9, 444, &format!("/link {code}"));
        Box::pin(poll_once(&state, &client)).await.unwrap();

        assert!(storage.list_channel_links().await.unwrap().is_empty());
        assert!(
            storage
                .list_pending_channel_origins()
                .await
                .unwrap()
                .is_empty()
        );
        assert!(telegram.sent.lock().unwrap().is_empty());
        assert_eq!(
            storage
                .get_channel_cursor("telegram", client.bot_id().unwrap())
                .await
                .unwrap()
                .as_deref(),
            Some("9")
        );
        let audits = storage.list_audit_events().await.unwrap();
        assert!(audits.iter().any(|event| {
            event.event_kind == "unsupported_update"
                && event
                    .metadata
                    .get("reason")
                    .and_then(|reason| reason.as_str())
                    == Some("non_private_chat")
        }));
    }

    /// What the channel list says of Telegram once `client` has polled for as
    /// long as it takes `settled` to hold.
    async fn telegram_status_once(
        state: &AppState,
        client: &Arc<TelegramClient>,
        settled: impl Fn(&TelegramClient) -> bool,
    ) -> swage_protocol::channel::ChannelStatusResponse {
        let shutdown = CancellationToken::new();
        let polling = tokio::spawn(Box::pin(run_poll_loop(
            state.clone(),
            Arc::clone(client),
            shutdown.clone(),
        )));
        tokio::time::timeout(Duration::from_secs(20), async {
            while !settled(client) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the client settles");
        let status = crate::channel_gateway::list_channel_statuses(state)
            .await
            .unwrap()
            .channels
            .into_iter()
            .find(|channel| channel.integration == "telegram")
            .expect("Telegram is listed");
        shutdown.cancel();
        polling.abort();
        status
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_channel_list_says_that_the_token_was_refused_until_it_is_taken() {
        let refusing = Arc::new(AtomicBool::new(true));
        let refuses = Arc::clone(&refusing);
        let app = Router::new().fallback(move |uri: axum::http::Uri| {
            let refused = refuses.load(Ordering::SeqCst);
            async move {
                if refused {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(json!({ "ok": false, "description": "Unauthorized" })),
                    )
                } else if uri.path().ends_with("/getMe") {
                    (
                        StatusCode::OK,
                        Json(json!({ "ok": true, "result": { "id": 1 } })),
                    )
                } else {
                    (StatusCode::OK, Json(json!({ "ok": true, "result": [] })))
                }
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Arc::new(
            TelegramClient::new(TelegramClientConfig {
                base_url: address.clone(),
                token: "test-token".into(),
                request_timeout: Duration::from_secs(5),
            })
            .unwrap(),
        );
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(storage, MockProvider::new(vec![]), Arc::clone(&client));

        let status = telegram_status_once(&state, &client, |client| client.problem().is_some());
        let status = status.await;
        assert_eq!(status.status, "degraded");
        let problem = status.problem.expect("it says why");
        assert!(
            problem.starts_with(&format!(
                "Telegram at {address} refused the bot token (HTTP 401"
            )),
            "{problem}"
        );
        assert!(!problem.contains("test-token"), "{problem}");

        refusing.store(false, Ordering::SeqCst);
        let status = telegram_status_once(&state, &client, |client| client.problem().is_none());
        let status = status.await;
        assert_eq!(status.status, "polling");
        assert_eq!(status.problem, None);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_channel_list_says_that_telegram_cannot_be_reached_and_where() {
        let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", free.local_addr().unwrap());
        drop(free);
        let client = Arc::new(
            TelegramClient::new(TelegramClientConfig {
                base_url: address.clone(),
                token: "test-token".into(),
                request_timeout: Duration::from_secs(5),
            })
            .unwrap(),
        );
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(storage, MockProvider::new(vec![]), Arc::clone(&client));

        let status = telegram_status_once(&state, &client, |client| client.problem().is_some());
        let status = status.await;
        assert_eq!(status.status, "degraded");
        let problem = status.problem.expect("it says why");
        assert!(
            problem.starts_with(&format!(
                "Telegram at {address} could not be reached: nothing is listening there"
            )),
            "{problem}"
        );
        assert!(!problem.contains("test-token"), "{problem}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn telegram_token_is_not_persisted_after_send_or_poll_failure() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let token = client.token.clone();
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![MockProvider::text_round("will fail delivery")]),
            client.clone(),
        );

        Box::pin(link_chat(&state, &client, &telegram, 1, 777)).await;
        telegram.fail_send.store(true, Ordering::SeqCst);
        telegram.push_update(2, 777, "fail send");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        let deliveries = wait_for_delivery(&storage).await;
        assert_eq!(
            deliveries[0].status, "failed",
            "the send-failure path must actually have run"
        );

        let bad_client = Arc::new(TelegramClient {
            http: reqwest::Client::builder()
                .timeout(Duration::from_millis(50))
                .build()
                .unwrap(),
            base_url: "http://127.0.0.1:9".into(),
            token: token.clone(),
            bot_id: {
                let bot_id = OnceCell::new();
                bot_id
                    .set(client.bot_id().unwrap().to_string())
                    .expect("test bot id should set once");
                bot_id
            },
            problem: Mutex::default(),
        });
        let shutdown = CancellationToken::new();
        let poll_state = state.clone();
        let poll_client = bad_client.clone();
        let handle = tokio::spawn(async move {
            Box::pin(run_poll_loop(poll_state, poll_client, shutdown.clone())).await;
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if storage
                    .list_audit_events()
                    .await
                    .unwrap()
                    .iter()
                    .any(|event| event.event_kind == "polling_failed")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the poll-failure path must actually have run");
        handle.abort();

        let audits = storage.list_audit_events().await.unwrap();
        let session = storage
            .find_session_by_channel_origin("telegram", client.bot_id().unwrap(), "777")
            .await
            .unwrap()
            .unwrap();
        let thread = storage.list_by_session(session.id).await.unwrap()[0].clone();
        let turns = storage.list_turns_by_thread(thread.id).await.unwrap();
        let durable = serde_json::to_string(&json!({
            "deliveries": deliveries,
            "audits": audits,
            "turns": turns,
        }))
        .unwrap();
        assert!(
            !durable.contains(&token),
            "durable records must not contain telegram token: {durable}"
        );
    }
}
