use std::{
    fmt,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha384};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use swage_core::GatewayError;
use swage_outbound_tls::ConnectFailure;
use swage_storage::{
    NewAuditEvent, NewChannelInboundMessage, NewPendingChannelLinkCommand,
    PendingChannelLinkCommand, PendingChannelOrigin, PendingLinkCommandOutcome, Storage,
};

use crate::{
    channel_gateway::{DeliveryTarget, ExternalChannelIntegration},
    onboarding::CreateChannelLinkRequest,
    state::AppState,
};

const TELEGRAM_MESSAGE_LIMIT_UTF16: usize = 4096;

#[derive(Clone, Copy)]
pub(crate) enum ChatQuestion<'a> {
    Permission { id: Uuid, label: &'a str },
    Agent { id: Uuid, copy: usize },
}

struct QuestionDelivery<'a> {
    state: &'a AppState,
    chat: PendingChannelOrigin,
    question: ChatQuestion<'a>,
}

impl QuestionDelivery<'_> {
    async fn expect(&self, digest: [u8; 48], last: bool) -> Result<(), GatewayError> {
        match self.question {
            ChatQuestion::Permission { id, .. } => {
                self.state
                    .storage
                    .expect_question_part(id, &self.chat, digest, last)
                    .await?;
                Ok(())
            }
            ChatQuestion::Agent { id, copy } => {
                crate::agent_questions::chats::sending(self.state, id, copy, digest, last).await
            }
        }
    }

    async fn confirm(&self, digest: [u8; 48], message: i64) -> Result<(), GatewayError> {
        match self.question {
            ChatQuestion::Permission { .. } => {
                self.state
                    .storage
                    .confirm_question_part(&self.chat, digest, message)
                    .await?;
                Ok(())
            }
            ChatQuestion::Agent { id, copy } => {
                crate::agent_questions::chats::received(self.state, id, copy, digest, message).await
            }
        }
    }
}

pub struct TelegramClient {
    http: reqwest::Client,
    pub(crate) request_timeout: Duration,
    base_url: String,
    token: TokenSource,
    // A replacement token can belong to a different bot with its own
    // cursor and linked chats. Cache getMe by the token's fingerprint.
    identity: Mutex<Option<([u8; 48], String)>>,
    problem: Mutex<Option<String>>,
    link_drain: tokio::sync::Mutex<()>,
}

enum TokenSource {
    Fixed(String),
    Secret(StoredToken),
}

/// A bot token kept under Logins. Reading it can run a command of the person's
/// own that asks them to unlock their password store, and each reading is
/// recorded, so what was read is kept until the login changes or Telegram
/// refuses the token.
struct StoredToken {
    storage: Arc<dyn Storage>,
    manager: Arc<crate::secret::SecretManager>,
    reference: String,
    last: tokio::sync::Mutex<Option<TokenReading>>,
}

struct TokenReading {
    login: LoginStanding,
    /// The token, or why there is none.
    read: Result<BotToken, String>,
    refused: bool,
    at: Instant,
    /// The readings, this one among them, since a token last worked.
    without_success: u32,
}

/// What a login's record says that decides whether it is read afresh.
#[derive(PartialEq)]
struct LoginStanding {
    changed: Option<chrono::DateTime<chrono::Utc>>,
    usable: bool,
}

/// What the token is wanted for.
#[derive(Clone, Copy, PartialEq)]
enum Wanted {
    /// The next look for messages, which comes round by itself.
    Poll,
    /// A message, which is lost where there is no token.
    Message,
}

impl TokenReading {
    /// Whether to read again though the login has not changed. A token that
    /// worked until now is read again at once. After that the wait is a minute
    /// and doubles up to an hour.
    fn is_due_again(&self, wanted: Wanted) -> bool {
        if !self.login.usable || !(self.refused || self.read.is_err()) {
            return false;
        }
        let minutes = match self.without_success {
            0 => 0,
            tries => (1 << (tries - 1).min(6)).min(60),
        };
        (wanted == Wanted::Message && self.read.is_err())
            || self.at.elapsed() >= Duration::from_secs(60) * minutes
    }
}

/// Held for a single poll or message, never across operations.
#[derive(Clone)]
pub(crate) struct BotToken {
    value: String,
    revision: Option<(Uuid, chrono::DateTime<chrono::Utc>)>,
}

impl StoredToken {
    async fn standing(&self) -> Result<LoginStanding, GatewayError> {
        let id = crate::secret::parse_secret_reference(&self.reference)?;
        let Some(record) = self.storage.get_secret(id).await? else {
            return Ok(LoginStanding {
                changed: None,
                usable: false,
            });
        };
        let over = record.ended_at.is_some()
            || match record.details.kept_until {
                Some(end) => self.storage.is_over(end, chrono::Utc::now()).await?,
                None => false,
            };
        Ok(LoginStanding {
            changed: Some(record.updated_at),
            usable: record.status == "active" && !over,
        })
    }

    async fn token(&self, wanted: Wanted) -> Result<BotToken, GatewayError> {
        // Held while the token is read, so that whatever else wants it takes
        // this reading.
        let mut last = self.last.lock().await;
        let login = self.standing().await?;
        let unchanged = last.as_ref().filter(|last| last.login == login);
        if let Some(last) = unchanged
            && !last.is_due_again(wanted)
        {
            return last.read.clone().map_err(GatewayError::ValidationError);
        }
        let without_success = unchanged.map_or(0, |last| last.without_success) + 1;
        let read = self.read().await;
        *last = Some(TokenReading {
            login,
            read: read.as_ref().map(Clone::clone).map_err(ToString::to_string),
            refused: false,
            at: Instant::now(),
            without_success,
        });
        read
    }

    async fn read(&self) -> Result<BotToken, GatewayError> {
        let resolved = self.manager.resolve(&self.reference).await?;
        if resolved.record.material_kind != "channel_token" {
            return Err(GatewayError::ValidationError(
                "The Telegram credential must be a channel token.".into(),
            ));
        }
        Ok(BotToken {
            value: resolved.value,
            revision: Some((resolved.record.id, resolved.record.updated_at)),
        })
    }

    /// Take note of what Telegram made of `token`.
    async fn answered(&self, token: &BotToken, accepted: bool) {
        if let Some(last) = self.last.lock().await.as_mut()
            && last
                .read
                .as_ref()
                .is_ok_and(|read| read.value == token.value)
        {
            last.refused = !accepted;
            if accepted {
                last.without_success = 0;
            }
        }
    }
}

impl TokenSource {
    async fn token(&self, wanted: Wanted) -> Result<BotToken, GatewayError> {
        match self {
            Self::Fixed(value) => Ok(BotToken {
                value: value.clone(),
                revision: None,
            }),
            Self::Secret(stored) => stored.token(wanted).await,
        }
    }

    async fn note_answer(&self, token: &BotToken, accepted: bool) {
        if let Self::Secret(stored) = self {
            stored.answered(token, accepted).await;
        }
    }

    // Check the same reading after a wait, without asking the person to
    // unlock their store again. Expiry applies even before removal runs.
    async fn check(&self, token: &BotToken) -> Result<(), GatewayError> {
        let Self::Secret(StoredToken { storage, .. }) = self else {
            return Ok(());
        };
        if let Some((id, version)) = token.revision
            && let Some(current) = storage.get_secret(id).await?
            && current.status == "active"
            && current.updated_at == version
            && current.ended_at.is_none()
        {
            if let Some(end) = current.details.kept_until
                && storage.is_over(end, chrono::Utc::now()).await?
            {
                return Err(GatewayError::ValidationError(
                    "The Telegram token has expired.".into(),
                ));
            }
            return Ok(());
        }
        Err(GatewayError::ValidationError(
            "The Telegram token has changed or is no longer available.".into(),
        ))
    }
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
        Self::build(
            &config.base_url,
            config.request_timeout,
            TokenSource::Fixed(config.token),
        )
    }

    pub(crate) fn with_secret(
        base_url: &str,
        timeout: Duration,
        state: &AppState,
        reference: String,
    ) -> Result<Self, GatewayError> {
        Self::build(
            base_url,
            timeout,
            TokenSource::Secret(StoredToken {
                storage: state.storage.clone(),
                manager: Arc::clone(&state.secret_manager),
                reference,
                last: tokio::sync::Mutex::default(),
            }),
        )
    }

    fn build(base_url: &str, timeout: Duration, token: TokenSource) -> Result<Self, GatewayError> {
        let http = swage_provider::http::build_client_for(base_url, |builder| {
            builder
                .timeout(timeout)
                .redirect(crate::channel_gateway::delivery_redirects())
        })
        .map_err(|reason| {
            GatewayError::ValidationError(format!("failed to build telegram HTTP client: {reason}"))
        })?;
        Ok(Self {
            http,
            request_timeout: timeout,
            base_url: base_url.trim_end_matches('/').to_string(),
            token,
            identity: Mutex::default(),
            problem: Mutex::default(),
            link_drain: tokio::sync::Mutex::default(),
        })
    }

    pub async fn connect(config: TelegramClientConfig) -> Result<Self, GatewayError> {
        let client = Self::new(config)?;
        client.current_bot(Wanted::Message).await?;
        Ok(client)
    }

    /// The last bot identified by getMe. Each request checks its own token.
    pub fn bot_id(&self) -> Option<String> {
        self.identity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|(_, id)| id.clone())
    }

    /// The bot that a message naming none Swage has met goes out through.
    pub(crate) async fn own_id(&self) -> Result<String, TelegramError> {
        self.current_bot(Wanted::Message).await.map(|(id, _)| id)
    }

    async fn current_bot(&self, wanted: Wanted) -> Result<(String, BotToken), TelegramError> {
        let token = self.token.token(wanted).await?;
        let fingerprint: [u8; 48] = Sha384::digest(token.value.as_bytes()).into();
        let cached = self
            .identity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some((known, id)) = cached
            && known == fingerprint
        {
            return Ok((id, token));
        }
        self.token.check(&token).await?;
        let id = self
            .get_me_bot_id(&token)
            .await
            .map_err(|error| TelegramError {
                // Whatever became of the question, no message had gone yet.
                unanswered: false,
                ..error
            })?;
        *self.identity.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((fingerprint, id.clone()));
        Ok((id, token))
    }

    fn method_url(&self, token: &BotToken, method: &str) -> String {
        format!("{}/bot{}/{}", self.base_url, token.value, method)
    }

    pub async fn send_message(
        &self,
        chat_id: &str,
        content: &str,
    ) -> Result<Vec<i64>, TelegramError> {
        let (_, token) = self.current_bot(Wanted::Message).await?;
        self.send(&token, chat_id, content, None, || true)
            .await
            .map(Option::unwrap_or_default)
    }

    pub async fn send_message_for_bot(
        &self,
        account: &str,
        chat_id: &str,
        content: &str,
    ) -> Result<Vec<i64>, TelegramError> {
        self.send_for_bot(account, chat_id, content, None).await
    }

    pub(crate) async fn send_question(
        &self,
        state: &AppState,
        account: &str,
        chat_id: &str,
        content: &str,
        question: ChatQuestion<'_>,
    ) -> Result<Vec<i64>, TelegramError> {
        let delivery = QuestionDelivery {
            state,
            chat: telegram_chat(account, chat_id),
            question,
        };
        self.send_for_bot(account, chat_id, content, Some(delivery))
            .await
    }

    /// Identify the current bot and verify the token without sending yet, so
    /// a caller can re-check live schedule membership or shutdown after token
    /// lookup and `getMe` finish.
    pub(crate) async fn prepare_send(
        &self,
        account: Option<&str>,
    ) -> Result<BotToken, TelegramError> {
        let (id, token) = self.current_bot(Wanted::Message).await?;
        if account.is_some_and(|account| id != account) {
            return Err(TelegramError {
                words: "This Telegram chat belongs to another bot.".into(),
                unanswered: false,
                confirmed_parts: 0,
            });
        }
        self.token.check(&token).await?;
        Ok(token)
    }

    /// Send using a token already prepared by [`Self::prepare_send`]. `None`
    /// means the caller stopped before the first part went out.
    pub(crate) async fn send_prepared(
        &self,
        token: &BotToken,
        chat_id: &str,
        content: &str,
        continue_sending: impl Fn() -> bool,
    ) -> Result<Option<Vec<i64>>, TelegramError> {
        self.send(token, chat_id, content, None, continue_sending)
            .await
    }

    /// None means the caller stopped before the first part went out.
    pub(crate) async fn send_while(
        &self,
        account: Option<&str>,
        chat_id: &str,
        content: &str,
        continue_sending: impl Fn() -> bool,
    ) -> Result<Option<Vec<i64>>, TelegramError> {
        let token = self.prepare_send(account).await?;
        self.send_prepared(&token, chat_id, content, continue_sending)
            .await
    }

    async fn send_for_bot(
        &self,
        account: &str,
        chat_id: &str,
        content: &str,
        question: Option<QuestionDelivery<'_>>,
    ) -> Result<Vec<i64>, TelegramError> {
        let (id, token) = self.current_bot(Wanted::Message).await?;
        if id != account {
            return Err(TelegramError {
                words: "This Telegram chat belongs to another bot.".into(),
                unanswered: false,
                confirmed_parts: 0,
            });
        }
        self.send(&token, chat_id, content, question, || true)
            .await
            .map(Option::unwrap_or_default)
    }

    async fn send(
        &self,
        token: &BotToken,
        chat_id: &str,
        content: &str,
        question: Option<QuestionDelivery<'_>>,
        continue_sending: impl Fn() -> bool,
    ) -> Result<Option<Vec<i64>>, TelegramError> {
        let mut message_ids = Vec::new();
        let parts = message_parts(content, question.as_ref().map(|q| q.question));
        for (confirmed_parts, text) in parts.iter().enumerate() {
            let mut request = SendMessageRequest {
                chat_id,
                text,
                entities: Vec::new(),
            };
            if question.is_some() {
                // Only questions start with bold text. Ordinary
                // agent text can repeat the exact words of a question.
                request.entities.push(MessageEntity {
                    kind: "bold".into(),
                    offset: 0,
                    length: text
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .encode_utf16()
                        .count(),
                });
            }
            let sent = match self.token.check(token).await {
                Err(error) => Err(error.into()),
                Ok(()) if !continue_sending() => {
                    if confirmed_parts == 0 {
                        return Ok(None);
                    }
                    return Err(TelegramError {
                        words: "Sending stopped before the next part.".into(),
                        unanswered: false,
                        confirmed_parts,
                    });
                }
                Ok(()) => {
                    if let Some(q) = &question {
                        q.expect(part_digest(text), confirmed_parts + 1 == parts.len())
                            .await
                            .map_err(|error| TelegramError {
                                words: format!("Could not send the question: {error}"),
                                unanswered: false,
                                confirmed_parts,
                            })?;
                    }
                    self.answered(token, "sendMessage", Some(&request)).await
                }
            };
            match sent {
                Ok(response) => {
                    let body = response
                        .json::<TelegramResponse<SentMessageResult>>()
                        .await
                        .map_err(|error| {
                            let mut err = TelegramError {
                                words: format!(
                                    "Telegram answered sendMessage with a body that could not be read: {}",
                                    error.without_url()
                                ),
                                unanswered: true,
                                confirmed_parts,
                            };
                            if confirmed_parts > 0 {
                                err.words = format!(
                                    "Telegram confirmed the reply up to part {confirmed_parts}. {}",
                                    err.words
                                );
                            }
                            err
                        })?;
                    if !body.ok {
                        let mut err = self.failed(format_args!(
                            "refused sendMessage: {}",
                            body.description
                                .unwrap_or_else(|| "it gave no reason".into())
                        ));
                        err.confirmed_parts = confirmed_parts;
                        if confirmed_parts > 0 {
                            err.words = format!(
                                "Telegram confirmed the reply up to part {confirmed_parts}. {}",
                                err.words
                            );
                        }
                        return Err(err);
                    }
                    let Some(message_id) = body.result.and_then(|result| result.message_id) else {
                        let mut err = TelegramError {
                            words: "Telegram answered sendMessage without confirming a message id."
                                .into(),
                            unanswered: true,
                            confirmed_parts,
                        };
                        if confirmed_parts > 0 {
                            err.words = format!(
                                "Telegram confirmed the reply up to part {confirmed_parts}. {}",
                                err.words
                            );
                        }
                        return Err(err);
                    };
                    message_ids.push(message_id);
                    if let Some(q) = &question {
                        q.confirm(part_digest(text), message_id)
                            .await
                            .map_err(|error| TelegramError {
                                words: format!("Could not record Telegram’s receipt: {error}"),
                                unanswered: true,
                                confirmed_parts: message_ids.len(),
                            })?;
                    }
                }
                Err(mut error) => {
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
        }
        Ok(Some(message_ids))
    }

    async fn poll(
        &self,
        state: &AppState,
        timeout_secs: u64,
    ) -> Result<(String, Vec<TelegramUpdate>), FailedPoll> {
        let (bot_id, token) = self
            .current_bot(Wanted::Poll)
            .await
            .map_err(|error| FailedPoll {
                bot_id: None,
                error,
            })?;
        match self.updates_for(state, &bot_id, &token, timeout_secs).await {
            Ok(updates) => Ok((bot_id, updates)),
            Err(error) => Err(FailedPoll {
                bot_id: Some(bot_id),
                error,
            }),
        }
    }

    async fn updates_for(
        &self,
        state: &AppState,
        bot_id: &str,
        token: &BotToken,
        timeout_secs: u64,
    ) -> Result<Vec<TelegramUpdate>, TelegramError> {
        let cursor = match state.storage.get_channel_cursor("telegram", bot_id).await {
            Ok(cursor) => cursor.and_then(|value| value.parse::<i64>().ok()),
            Err(error) => {
                warn!("failed to read telegram cursor: {error}");
                None
            }
        };
        self.token.check(token).await?;
        let request = GetUpdatesRequest {
            offset: cursor.map(|value| value + 1),
            timeout: timeout_secs,
            allowed_updates: &["message"],
        };
        let updates = self.call(token, "getUpdates", Some(&request)).await?;
        // An old poll cannot advance a cursor or start work after the
        // token has been replaced, revoked or reached its end.
        self.token.check(token).await?;
        Ok(updates.unwrap_or_default())
    }

    async fn get_me_bot_id(&self, token: &BotToken) -> Result<String, TelegramError> {
        let user: TelegramUser = self
            .call(token, "getMe", None::<&()>)
            .await?
            .ok_or_else(|| self.failed("answered getMe and named no bot"))?;
        Ok(user.id.to_string())
    }

    /// What `method` answers, or why it gave nothing.
    async fn call<T: DeserializeOwned>(
        &self,
        token: &BotToken,
        method: &str,
        request: Option<&impl Serialize>,
    ) -> Result<Option<T>, TelegramError> {
        let response = self.answered(token, method, request).await?;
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
        token: &BotToken,
        method: &str,
        request: Option<&impl Serialize>,
    ) -> Result<reqwest::Response, TelegramError> {
        let mut call = self.http.post(self.method_url(token, method));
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
        if status.is_success() || matches!(status.as_u16(), 401 | 404) {
            self.token.note_answer(token, status.is_success()).await;
        }
        match status.as_u16() {
            200..300 => Ok(response),
            401 => Err(self.failed(format_args!(
                "refused the bot token (HTTP {status}). Give Swage the token that BotFather shows \
                 for the bot, {}",
                match self.token {
                    TokenSource::Fixed(_) => "then restart it",
                    TokenSource::Secret(_) => "in place of the one it has under Logins in Settings",
                }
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

/// A poll that gave no messages.
struct FailedPoll {
    /// The bot the poll was for, where its token had named one.
    bot_id: Option<String>,
    error: TelegramError,
}

impl From<GatewayError> for TelegramError {
    fn from(error: GatewayError) -> Self {
        Self {
            words: error.to_string(),
            unanswered: false,
            confirmed_parts: 0,
        }
    }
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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    entities: Vec<MessageEntity>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MessageEntity {
    #[serde(rename = "type")]
    kind: String,
    offset: usize,
    length: usize,
}

fn telegram_chat(account: &str, conversation: &str) -> PendingChannelOrigin {
    PendingChannelOrigin {
        integration: "telegram".into(),
        account: account.into(),
        conversation: conversation.into(),
    }
}

// Telegram strips surrounding whitespace. Keep no second copy of the prompt.
fn part_digest(text: &str) -> [u8; 48] {
    Sha384::digest(text.trim().as_bytes()).into()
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

#[derive(Debug, Deserialize)]
struct SentMessageResult {
    #[serde(default)]
    message_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TelegramMessage {
    #[serde(default)]
    message_id: Option<i64>,
    #[serde(default)]
    date: Option<i64>,
    reply_to_message: Option<ReplyToMessage>,
    chat: TelegramChat,
    from: Option<TelegramUser>,
    text: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ReplyToMessage {
    message_id: i64,
    from: Option<TelegramUser>,
    chat: Option<TelegramChat>,
    text: Option<String>,
    entities: Option<Vec<MessageEntity>>,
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

        let timeout_secs = state
            .active_config()
            .channels
            .telegram
            .as_ref()
            .map(|config| config.poll_timeout_secs)
            .unwrap_or(25);

        let updates = tokio::select! {
            () = shutdown.cancelled() => break,
            result = client.poll(&state, timeout_secs) => result,
        };

        match updates {
            Ok((bot_id, updates)) => {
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
            Err(FailedPoll { bot_id, error }) => {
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
            controls.push(NewPendingChannelLinkCommand {
                integration: "telegram".into(),
                account: bot_id.to_string(),
                conversation: message.chat.id.to_string(),
                external_id: update.update_id.to_string(),
                code_digest: link_code_digest(&code),
            });
            continue;
        }
        // Telegram supplies the original message, independently of the
        // person's reply text. It can stand in for a lost send response,
        // but only for the exact part still awaiting it in this bot's chat.
        let mut reply_to_agent_question = false;
        let mut reply_to_question_code = None;
        if let Some(original) = &message.reply_to_message
            && original.message_id > 0
            && original
                .from
                .as_ref()
                .is_some_and(|user| user.id.to_string() == bot_id)
            && original
                .chat
                .as_ref()
                .is_some_and(|chat| chat.id == message.chat.id)
            && let Some(body) = &original.text
        {
            let question = original.entities.as_ref().is_some_and(|entities| {
                entities
                    .iter()
                    .any(|entity| entity.kind == "bold" && entity.offset == 0)
            });
            if question {
                let chat = telegram_chat(bot_id, &message.chat.id.to_string());
                reply_to_agent_question = crate::agent_questions::chats::marked_question(body);
                let digest = part_digest(body);
                state
                    .storage
                    .confirm_question_part(&chat, digest, original.message_id)
                    .await?;
                crate::agent_questions::chats::recover(state, &chat, digest, original.message_id)
                    .await?;
            } else {
                reply_to_question_code =
                    crate::agent_questions::chats::question_named_in(body).map(str::to_owned);
            }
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
            sent_at: message
                .date
                .and_then(|timestamp| chrono::DateTime::from_timestamp(timestamp, 0)),
            external_message_id: message.message_id,
            reply_to_message_id: message.reply_to_message.map(|reply| reply.message_id),
            reply_to_agent_question,
            reply_to_question_code,
        });
    }

    let (inserted, commands_inserted) = state
        .storage
        .ingest_channel_inbound_with_link_commands(
            messages,
            controls,
            "telegram",
            bot_id,
            &max_update_id.to_string(),
        )
        .await?;
    for (update_id, reason) in unsupported {
        if let Err(error) = record_unsupported_update(state, bot_id, update_id, reason).await {
            warn!("failed to audit unsupported telegram update: {error}");
        }
    }
    if state
        .turn_shutdown_started
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Ok(());
    }
    if commands_inserted > 0 {
        drain_pending_link_commands_with(state, client).await;
    }
    if inserted > 0 || commands_inserted > 0 {
        crate::channel_gateway::drain_channel_queue_checked(state).await?;
    }
    Ok(())
}

fn link_code_digest(code: &str) -> String {
    let digest = Sha384::digest(code.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn constant_time_eq(left: &str, right: &str) -> bool {
    let (left, right) = (left.as_bytes(), right.as_bytes());
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn link_reply_text(outcome: PendingLinkCommandOutcome) -> &'static str {
    match outcome {
        PendingLinkCommandOutcome::Linked => "Telegram is linked to Swage.",
        PendingLinkCommandOutcome::Invalid => "That link code is invalid or has expired.",
    }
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

/// Account for any Telegram link reply left in flight by the previous process.
/// Called at startup before polling or channel drains begin, so an in-flight
/// confirmation is never repeated automatically.
pub(crate) async fn recover_interrupted_link_commands(
    state: &AppState,
) -> Result<usize, GatewayError> {
    let pending = state.storage.list_pending_link_commands("telegram").await?;
    let mut recovered = 0usize;
    for command in pending {
        if !command.sending {
            continue;
        }
        let outcome = command
            .outcome
            .unwrap_or(PendingLinkCommandOutcome::Invalid);
        let reason = "Swage stopped before Telegram confirmed the link reply.";
        let audit = telegram_audit_event(
            "link_reply_uncertain",
            "telegram link reply interrupted by shutdown",
            serde_json::json!({
                "bot_id": command.account,
                "chat_id": command.conversation,
                "update_id": command.external_id,
                "outcome": outcome,
                "error": reason,
            }),
        );
        if state
            .storage
            .finish_pending_link_command(command.id, audit)
            .await?
        {
            recovered += 1;
        }
    }
    Ok(recovered)
}

/// Finish any acknowledged Telegram link commands whose redemption or reply
/// has not yet completed.
pub(crate) async fn drain_pending_link_commands(state: &AppState) {
    let Some(client) = state.telegram.as_ref() else {
        return;
    };
    drain_pending_link_commands_with(state, client).await;
}

async fn drain_pending_link_commands_with(state: &AppState, client: &TelegramClient) {
    if state
        .turn_shutdown_started
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return;
    }
    let _guard = client.link_drain.lock().await;
    let _sending = state.sends.token();
    let pending = match state.storage.list_pending_link_commands("telegram").await {
        Ok(pending) => pending,
        Err(error) => {
            warn!("failed to read pending telegram link commands: {error}");
            return;
        }
    };
    for command in pending {
        if state
            .turn_shutdown_started
            .load(std::sync::atomic::Ordering::Acquire)
        {
            break;
        }
        if command.sending {
            continue;
        }
        if let Err(error) = process_pending_link_command(state, client, command).await {
            warn!("failed to process pending telegram link command: {error}");
        }
    }
}

async fn process_pending_link_command(
    state: &AppState,
    client: &TelegramClient,
    command: PendingChannelLinkCommand,
) -> Result<(), GatewayError> {
    let outcome = match command.outcome {
        Some(outcome) => outcome,
        None => decide_pending_link_command(state, &command).await?,
    };
    if state
        .turn_shutdown_started
        .load(std::sync::atomic::Ordering::Acquire)
    {
        return Ok(());
    }
    if !state.storage.begin_pending_link_reply(command.id).await? {
        return Ok(());
    }
    let reply_text = link_reply_text(outcome);
    let sent = client
        .send_while(
            Some(&command.account),
            &command.conversation,
            reply_text,
            || {
                !state
                    .turn_shutdown_started
                    .load(std::sync::atomic::Ordering::Acquire)
            },
        )
        .await;
    match sent {
        Ok(None) => {
            state.storage.reset_pending_link_reply(command.id).await?;
        }
        Ok(Some(_)) => {
            let audit = telegram_audit_event(
                "link_reply_sent",
                "telegram link reply sent",
                serde_json::json!({
                    "bot_id": command.account,
                    "chat_id": command.conversation,
                    "update_id": command.external_id,
                    "outcome": outcome,
                }),
            );
            state
                .storage
                .finish_pending_link_command(command.id, audit)
                .await?;
        }
        Err(error) if error.unanswered || error.confirmed_parts > 0 => {
            let reason = error.to_string();
            let audit = telegram_audit_event(
                "link_reply_uncertain",
                "telegram link reply outcome uncertain",
                serde_json::json!({
                    "bot_id": command.account,
                    "chat_id": command.conversation,
                    "update_id": command.external_id,
                    "outcome": outcome,
                    "error": reason,
                }),
            );
            state
                .storage
                .finish_pending_link_command(command.id, audit)
                .await?;
        }
        Err(error) => {
            let reason = error.to_string();
            let audit = telegram_audit_event(
                "link_reply_failed",
                "telegram link reply failed",
                serde_json::json!({
                    "bot_id": command.account,
                    "chat_id": command.conversation,
                    "update_id": command.external_id,
                    "outcome": outcome,
                    "error": reason,
                }),
            );
            state
                .storage
                .finish_pending_link_command(command.id, audit)
                .await?;
        }
    }
    Ok(())
}

async fn decide_pending_link_command(
    state: &AppState,
    command: &PendingChannelLinkCommand,
) -> Result<PendingLinkCommandOutcome, GatewayError> {
    let now = chrono::Utc::now();
    let matched = match command.code_digest.as_deref() {
        Some(expected) => state
            .storage
            .list_channel_link_codes()
            .await?
            .into_iter()
            .find(|record| {
                record.integration == "telegram"
                    && record.expires_at >= now
                    && constant_time_eq(expected, &link_code_digest(&record.code))
            }),
        None => None,
    };

    if let Some(record) = matched {
        let home_target = record
            .home_target
            .map(serde_json::from_value)
            .transpose()
            .map_err(|error| GatewayError::ValidationError(error.to_string()))?
            .or(Some(DeliveryTarget::Channel {
                integration: ExternalChannelIntegration::Telegram,
                account: command.account.clone(),
                conversation: command.conversation.clone(),
            }));
        let bot_id = command.account.clone();
        let chat_id = command.conversation.clone();
        let update_id = command.external_id.clone();
        match crate::onboarding::create_channel_link_for_pending_command(
            state,
            CreateChannelLinkRequest {
                integration: "telegram".into(),
                account: command.account.clone(),
                conversation: command.conversation.clone(),
                topic_id: record.topic_id,
                agent_id: record.agent_id,
                home_target,
            },
            &record.code,
            command.id,
            move |session_id| {
                telegram_audit_event(
                    "link_redeemed",
                    "telegram link code redeemed",
                    serde_json::json!({
                        "bot_id": bot_id,
                        "chat_id": chat_id,
                        "update_id": update_id,
                        "session_id": session_id,
                    }),
                )
            },
        )
        .await
        {
            Ok(_) => {
                return Ok(PendingLinkCommandOutcome::Linked);
            }
            Err(GatewayError::ValidationError(message))
                if message == "link code is invalid or has expired" => {}
            Err(error) => return Err(error),
        }
    }

    let audit = telegram_audit_event(
        "link_rejected",
        "telegram link code invalid or expired",
        serde_json::json!({
            "bot_id": command.account,
            "chat_id": command.conversation,
            "update_id": command.external_id,
        }),
    );
    state
        .storage
        .mark_pending_link_command_invalid(command.id, audit)
        .await?;
    Ok(PendingLinkCommandOutcome::Invalid)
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

fn telegram_audit_event(
    event_kind: &str,
    summary: &str,
    metadata: serde_json::Value,
) -> NewAuditEvent {
    NewAuditEvent {
        id: Uuid::new_v4().to_string(),
        session_id: None,
        entity_kind: "telegram_channel".into(),
        entity_id: "telegram".into(),
        event_kind: event_kind.into(),
        summary: summary.into(),
        metadata,
    }
}

async fn record_telegram_audit(
    state: &AppState,
    event_kind: &str,
    summary: &str,
    metadata: serde_json::Value,
) -> Result<(), GatewayError> {
    state
        .storage
        .create_audit_event(telegram_audit_event(event_kind, summary, metadata))
        .await?;
    Ok(())
}

/// A reference seen in an early part cannot prove the whole question
/// arrived. Give those parts their own marker, distinct even on a resend,
/// and show the answer code only in the final message.
fn message_parts(content: &str, question: Option<ChatQuestion<'_>>) -> Vec<String> {
    // Take the first line from the same masked text as the body.
    let multipart = matches!(question, Some(ChatQuestion::Agent { .. }))
        && first_part(content).len() < content.len();
    let (code, body, marker) = if multipart && let Some((code, body)) = content.split_once('\n') {
        (
            code,
            body,
            format!("Question · {:.8}", Uuid::new_v4().simple().to_string()),
        )
    } else {
        ("", content, String::new())
    };
    let heading = |part: usize, last: bool| match question {
        Some(ChatQuestion::Permission { label, .. }) if part > 1 => {
            format!("Part {part} · #{label}\n")
        }
        Some(ChatQuestion::Agent { .. }) if !marker.is_empty() => {
            let label = if last { code } else { &marker };
            format!("Part {part} · {label}\n")
        }
        _ => String::new(),
    };
    let chunks = split_parts(body, |part| {
        heading(part, false)
            .encode_utf16()
            .count()
            .max(heading(part, true).encode_utf16().count())
    });
    chunks
        .iter()
        .enumerate()
        .map(|(i, chunk)| heading(i + 1, i + 1 == chunks.len()) + chunk)
        .collect()
}

pub fn split_telegram_message(content: &str) -> Vec<&str> {
    split_parts(content, |_| 0)
}

fn split_parts(content: &str, reserved: impl Fn(usize) -> usize) -> Vec<&str> {
    let mut chunks = Vec::new();
    let mut rest = content;
    loop {
        let chunk = fitting_part(
            rest,
            TELEGRAM_MESSAGE_LIMIT_UTF16 - reserved(chunks.len() + 1),
        );
        chunks.push(chunk);
        rest = &rest[chunk.len()..];
        if rest.is_empty() {
            break;
        }
    }
    chunks
}

/// As much of the start of `content` as Telegram takes in one message.
pub(crate) fn first_part(content: &str) -> &str {
    fitting_part(content, TELEGRAM_MESSAGE_LIMIT_UTF16)
}

fn fitting_part(content: &str, limit: usize) -> &str {
    let mut units = 0;
    let end = content.char_indices().find_map(|(at, character)| {
        units += character.len_utf16();
        (units > limit).then_some(at)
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
        requests: Arc<Mutex<Vec<String>>>,
        pause_poll: Arc<AtomicBool>,
        pause_second: Arc<AtomicBool>,
        hold_receipt: Arc<AtomicBool>,
        /// Hold the next message before it reaches the chat.
        hold_arrival: Arc<AtomicBool>,
        polling: Arc<Notify>,
        resume: Arc<Notify>,
        updates: Arc<Mutex<Vec<TelegramUpdate>>>,
        sent: Arc<Mutex<Vec<SentTelegramMessage>>>,
        sent_changed: Arc<Notify>,
        offsets: Arc<Mutex<Vec<Option<i64>>>>,
        fail_send: Arc<AtomicBool>,
        /// A token Telegram answers 401 to.
        refused: Arc<Mutex<Option<String>>>,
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
                    message_id: Some(update_id),
                    reply_to_message: None,
                    date: Some(chrono::Utc::now().timestamp()),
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
                    message_id: Some(update_id),
                    reply_to_message: None,
                    date: Some(chrono::Utc::now().timestamp()),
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
                    message_id: Some(update_id),
                    reply_to_message: None,
                    date: Some(chrono::Utc::now().timestamp()),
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
        #[serde(default)]
        entities: serde_json::Value,
        chat_id: String,
        text: String,
    }

    #[derive(Debug, Deserialize)]
    struct GetUpdatesBody {
        offset: Option<i64>,
    }

    async fn start_mock_telegram() -> (String, MockTelegramState) {
        async fn get_me(
            State(state): State<MockTelegramState>,
            axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
        ) -> Json<serde_json::Value> {
            state.requests.lock().unwrap().push(uri.path().into());
            let id = if uri.path() == "/botreplacement/getMe" {
                54321
            } else {
                12345
            };
            Json(json!({
                "ok": true,
                "result": { "id": id }
            }))
        }

        async fn send_message(
            State(state): State<MockTelegramState>,
            axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
            Json(body): Json<SentTelegramMessage>,
        ) -> axum::response::Response {
            state.requests.lock().unwrap().push(uri.path().into());
            if state.sent.lock().unwrap().len() == 1
                && state.pause_second.swap(false, Ordering::SeqCst)
            {
                state.polling.notify_one();
                state.resume.notified().await;
            }
            if state.hold_arrival.swap(false, Ordering::SeqCst) {
                state.polling.notify_one();
                state.resume.notified().await;
            }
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
            // Leave gaps for messages sent by someone else between parts.
            let message_id = {
                let mut sent = state.sent.lock().unwrap();
                sent.push(body);
                2 * sent.len()
            };
            state.sent_changed.notify_one();
            if state.hold_receipt.swap(false, Ordering::SeqCst) {
                state.polling.notify_one();
                state.resume.notified().await;
            }
            if state.lose_answer.load(Ordering::SeqCst) {
                return StatusCode::GATEWAY_TIMEOUT.into_response();
            }
            Json(json!({
                "ok": true,
                "result": { "message_id": message_id }
            }))
            .into_response()
        }

        async fn get_updates(
            State(state): State<MockTelegramState>,
            axum::extract::OriginalUri(uri): axum::extract::OriginalUri,
            Json(body): Json<GetUpdatesBody>,
        ) -> Json<serde_json::Value> {
            state.requests.lock().unwrap().push(uri.path().into());
            if state.pause_poll.swap(false, Ordering::SeqCst) {
                state.polling.notify_one();
                state.resume.notified().await;
            }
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

        async fn refuse(
            State(state): State<MockTelegramState>,
            request: axum::extract::Request,
            next: axum::middleware::Next,
        ) -> axum::response::Response {
            let refused = state.refused.lock().unwrap().clone();
            if refused.is_some_and(|token| {
                let path = request.uri().path();
                path.starts_with(&format!("/bot{token}/"))
            }) {
                return StatusCode::UNAUTHORIZED.into_response();
            }
            next.run(request).await
        }

        let state = MockTelegramState::default();
        let app = Router::new()
            .route("/bot{token}/getMe", post(get_me))
            .route("/bot{token}/getUpdates", post(get_updates))
            .route("/bot{token}/sendMessage", post(send_message))
            .layer(axum::middleware::from_fn_with_state(state.clone(), refuse))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{addr}"), state)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn telegram_polls_and_sends_only_with_the_current_unexpired_token() {
        use crate::secret::{ChangeSecretRequest, CreateSecretRequest, RotateSecretRequest};

        let _key = crate::secret::tests::with_secret_env().await;
        let (base_url, telegram) = start_mock_telegram().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let secrets = crate::secret::SecretManager::new(storage.clone());
        let token = secrets
            .create_secret(CreateSecretRequest {
                name: "telegram".into(),
                material_kind: "channel_token".into(),
                owner_kind: "operator".into(),
                backend_kind: "managed".into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: Some("initial".into()),
                external_reference: None,
                details: Default::default(),
            })
            .await
            .unwrap();
        let mut config = swage_config::ResolvedConfig::default();
        config.channels.telegram = Some(swage_config::TelegramChannelConfig {
            bot_token_secret_ref: Some(token.reference),
            api_base_url: base_url,
            ..Default::default()
        });
        let mut state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        secrets.revoke_secret(token.id).await.unwrap();
        state.telegram = crate::startup::create_telegram_client(&state);
        let client = state.telegram.as_ref().unwrap();
        let poll = || Box::pin(poll_once(&state, client));
        let requests = || std::mem::take(&mut *telegram.requests.lock().unwrap());
        assert!(poll().await.is_err());
        assert!(requests().is_empty());
        secrets.restore_secret(token.id).await.unwrap();
        poll().await.unwrap();
        client
            .send_message_for_bot("12345", "777", "one")
            .await
            .unwrap();
        assert_eq!(
            requests(),
            [
                "/botinitial/getMe",
                "/botinitial/getUpdates",
                "/botinitial/sendMessage"
            ]
        );
        secrets
            .rotate_secret(
                token.id,
                RotateSecretRequest {
                    value: Some("replacement".into()),
                    external_reference: None,
                    metadata: None,
                },
            )
            .await
            .unwrap();
        let send = || client.send_message_for_bot("54321", "777", "two");
        assert!(
            client
                .send_message_for_bot("12345", "777", "old chat")
                .await
                .is_err()
        );
        send().await.unwrap();
        poll().await.unwrap();
        assert_eq!(
            requests(),
            [
                "/botreplacement/getMe",
                "/botreplacement/sendMessage",
                "/botreplacement/getUpdates"
            ]
        );

        // A reply to a long poll that was already sent cannot move the cursor.
        telegram.push_non_text_update(42, 777);
        telegram.pause_poll.store(true, Ordering::SeqCst);
        let revoke = async {
            tokio::time::timeout(Duration::from_secs(5), telegram.polling.notified())
                .await
                .unwrap();
            secrets.revoke_secret(token.id).await.unwrap();
            telegram.resume.notify_one();
        };
        let (result, ()) = tokio::join!(poll(), revoke);
        assert!(result.is_err());
        assert_eq!(requests(), ["/botreplacement/getUpdates"]);
        let cursor = async || {
            storage
                .get_channel_cursor("telegram", "54321")
                .await
                .unwrap()
        };
        assert_eq!(cursor().await, None);
        assert!(send().await.is_err());
        assert!(poll().await.is_err());
        assert!(requests().is_empty());

        secrets.restore_secret(token.id).await.unwrap();
        poll().await.unwrap();
        send().await.unwrap();
        assert_eq!(
            requests(),
            ["/botreplacement/getUpdates", "/botreplacement/sendMessage"]
        );
        assert_eq!(cursor().await.as_deref(), Some("42"));
        secrets
            .change_secret(
                token.id,
                ChangeSecretRequest {
                    name: token.name,
                    details: swage_storage::LoginDetails {
                        kept_until: Some(swage_storage::KeptUntil::Date {
                            at: chrono::Utc::now() - chrono::Duration::seconds(1),
                        }),
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap();
        assert!(send().await.is_err());
        assert!(poll().await.is_err());
        assert!(requests().is_empty());
    }

    /// A token read by a command of the person's own, which notes each
    /// reading. Their store may ask to be unlocked for every one.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_idle_gateway_reads_its_token_when_it_changes_or_is_refused_and_records_no_more() {
        use crate::secret::CreateSecretRequest;

        let _key = crate::secret::tests::with_secret_env().await;
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        std::fs::write(at("token"), "initial").unwrap();
        let (base_url, telegram) = start_mock_telegram().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let secrets = crate::secret::SecretManager::new(storage.clone());
        let token = secrets
            .create_secret(CreateSecretRequest {
                name: "telegram".into(),
                material_kind: "channel_token".into(),
                owner_kind: "operator".into(),
                backend_kind: "command".into(),
                scope_kind: "global".into(),
                scope_id: None,
                metadata: None,
                value: None,
                external_reference: Some(format!(
                    "echo read >> '{}'; cat '{}'",
                    at("reads").display(),
                    at("token").display()
                )),
                details: Default::default(),
            })
            .await
            .unwrap();
        let mut config = swage_config::ResolvedConfig::default();
        config.channels.telegram = Some(swage_config::TelegramChannelConfig {
            bot_token_secret_ref: Some(token.reference),
            api_base_url: base_url,
            ..Default::default()
        });
        let mut state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(MockProvider::new(vec![])),
            config,
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state.telegram = crate::startup::create_telegram_client(&state);
        let client = state.telegram.as_ref().unwrap();
        let poll = || Box::pin(poll_once(&state, client));
        let reads = || {
            std::fs::read_to_string(at("reads"))
                .unwrap_or_default()
                .lines()
                .count()
        };
        let recorded = async || storage.list_audit_events().await.unwrap().len();

        poll().await.unwrap();
        let (read, events) = (reads(), recorded().await);
        for _ in 0..5 {
            poll().await.unwrap();
        }
        client
            .send_message_for_bot("12345", "777", "a reply")
            .await
            .unwrap();
        assert_eq!(reads(), read);
        assert_eq!(recorded().await, events);

        // The bot was given a new token, which the person put in their store.
        *telegram.refused.lock().unwrap() = Some("initial".into());
        std::fs::write(at("token"), "replacement").unwrap();
        assert!(poll().await.is_err());
        poll().await.unwrap();
        assert_eq!(reads(), read + 1);
        assert_eq!(client.bot_id().as_deref(), Some("54321"));

        // One that goes on being refused is not asked for at every attempt.
        *telegram.refused.lock().unwrap() = Some("replacement".into());
        let events = recorded().await;
        for _ in 0..5 {
            assert!(poll().await.is_err());
        }
        assert_eq!(reads(), read + 2);
        assert_eq!(recorded().await, events + 1);

        // Nor does one that nobody can use fill the record.
        secrets.revoke_secret(token.id).await.unwrap();
        assert!(poll().await.is_err());
        let events = recorded().await;
        for _ in 0..5 {
            assert!(poll().await.is_err());
        }
        assert_eq!(recorded().await, events);
    }

    /// What a schedule or a home address written by hand says of the bot was
    /// not looked at before chats belonged to one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_destination_is_kept_from_the_bot_only_where_it_is_known_to_be_anothers() {
        let (base_url, telegram) = start_mock_telegram().await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let client = connect_mock_client(base_url).await;
        let state = test_state(Arc::clone(&storage), MockProvider::new(vec![]), client);
        let topic = state.topic_store.general_scope().await.unwrap();
        storage
            .upsert_channel_link(swage_storage::NewChannelLink {
                integration: "telegram".into(),
                account: "54321".into(),
                conversation: "777".into(),
                topic_id: topic.id,
                agent_id: "agent".into(),
                session_id: None,
                home_target: None,
            })
            .await
            .unwrap();
        let send = async |account: &str| {
            let target = DeliveryTarget::Channel {
                integration: ExternalChannelIntegration::Telegram,
                account: account.into(),
                conversation: "777".into(),
            };
            crate::channel_gateway::deliver_to_targets(
                &state,
                None,
                crate::channel_gateway::DeliveryAttribution::default(),
                &[target],
                account,
            )
            .await
        };
        for written in ["12345", "bot", "@my_bot", "777", ""] {
            send(written).await.unwrap();
        }
        let refused = send("54321").await.unwrap_err();
        assert!(refused.to_string().contains("another bot"), "{refused}");
        let sent: Vec<_> = telegram
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|it| it.text.clone())
            .collect();
        assert_eq!(sent, ["12345", "bot", "@my_bot", "777", ""]);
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
        let (bot_id, updates) = client.poll(state, 0).await.map_err(|failed| failed.error)?;
        Box::pin(ingest_updates(state, client, &bot_id, updates)).await
    }

    #[derive(Debug)]
    struct LinkControl {
        update_id: String,
        chat_id: String,
        code: String,
    }

    async fn redeem_link_control(
        state: &AppState,
        client: &TelegramClient,
        bot_id: &str,
        control: LinkControl,
    ) -> Result<(), GatewayError> {
        state
            .storage
            .ingest_channel_inbound_with_link_commands(
                Vec::new(),
                vec![NewPendingChannelLinkCommand {
                    integration: "telegram".into(),
                    account: bot_id.to_string(),
                    conversation: control.chat_id,
                    external_id: control.update_id.clone(),
                    code_digest: link_code_digest(&control.code),
                }],
                "telegram",
                bot_id,
                &control.update_id,
            )
            .await?;
        let command = state
            .storage
            .list_pending_link_commands("telegram")
            .await?
            .into_iter()
            .find(|cmd| cmd.account == bot_id && cmd.external_id == control.update_id)
            .expect("ingested link command must be stored");
        process_pending_link_command(state, client, command).await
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
        crate::channel_gateway::OutstandingReplies::read(state)
            .await
            .unwrap()
            .deliver(state)
            .await;
        crate::turn_queue::drain_queues_at_startup(state)
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_schedule_notice_masks_stored_values_before_it_reaches_telegram() {
        let (base_url, telegram) = start_mock_telegram().await;
        let mut gateway = crate::question::fixture::started().await;
        gateway.state.telegram = Some(connect_mock_client(base_url).await);
        let state = &gateway.state;
        state
            .storage
            .upsert_channel_link(swage_storage::NewChannelLink {
                integration: "telegram".into(),
                account: "12345".into(),
                conversation: "777".into(),
                topic_id: state.topic_store.general_scope().await.unwrap().id,
                agent_id: gateway.agent_id.clone(),
                session_id: Some(gateway.session_id),
                home_target: None,
            })
            .await
            .unwrap();
        state
            .storage
            .registered_secret_values()
            .replace(vec!["private-value".into()]);
        crate::question::chats::say(
            state,
            gateway.session_id,
            "The schedule now runs: report private-value",
        )
        .await;
        let sent = telegram.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(sent[0].text.contains("report"));
        assert!(!sent[0].text.contains("private-value"));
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

    async fn linked_questions() -> (
        crate::question::fixture::Fixture,
        Arc<TelegramClient>,
        MockTelegramState,
    ) {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let mut gateway = crate::question::fixture::started().await;
        gateway.state.telegram = Some(client.clone());
        let state = &gateway.state;
        state
            .storage
            .upsert_channel_link(swage_storage::NewChannelLink {
                integration: "telegram".into(),
                account: "12345".into(),
                conversation: "777".into(),
                topic_id: state.topic_store.general_scope().await.unwrap().id,
                agent_id: gateway.agent_id.clone(),
                session_id: Some(gateway.session_id),
                home_target: None,
            })
            .await
            .unwrap();

        (gateway, client, telegram)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn telegram_question_part_is_known_during_send_and_after_failure() {
        let (gateway, _, telegram) = linked_questions().await;
        telegram.pause_second.store(true, Ordering::SeqCst);
        let mut ask = Box::pin(gateway.ask_for_administrator(gateway.session_id, "x".repeat(9000)));
        tokio::select! {
            _ = &mut ask => panic!("second part should still be sending"),
            _ = telegram.polling.notified() => {}
        }
        let check_reply = async || {
            use crate::question::chats::{Reply, answer_with_origin_meta};
            let origin = crate::channel_gateway::origin_of_link(
                &gateway.state.storage.list_channel_links().await.unwrap()[0],
            )
            .unwrap();
            let reply = answer_with_origin_meta(
                &gateway.state,
                &origin,
                gateway.session_id,
                "yes",
                chrono::Utc::now(),
                None,
                Some(3),
                Some(2),
            )
            .await
            .unwrap();
            let Some(Reply::Notice(notice)) = reply else {
                panic!("partial question must give a notice");
            };
            assert!(notice.contains("Answer it in Swage"), "{notice}");
        };
        check_reply().await;
        telegram.fail_send.store(true, Ordering::SeqCst);
        telegram.resume.notify_one();
        ask.await;
        check_reply().await;
        assert_eq!(gateway.waiting().await.len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn telegram_question_can_be_answered_after_stopping_before_the_send_receipt() {
        let (gateway, client, telegram) = linked_questions().await;
        telegram.hold_receipt.store(true, Ordering::SeqCst);
        // Drop the sender once the message has arrived but before the
        // gateway has received its message number.
        tokio::select! {
            _ = Box::pin(gateway.ask_for_administrator(gateway.session_id, "Allow the command?".into())) => panic!("receipt should be held"),
            _ = telegram.polling.notified() => {}
        }
        telegram.resume.notify_one();
        let [question] = gateway.waiting().await.try_into().unwrap();
        gateway.started_again().await;
        let sent = telegram.sent.lock().unwrap()[0].clone();
        let reply = async |id: i64, sender: i64, entities: serde_json::Value, words: &str| {
            let update = serde_json::from_value(json!({
                "update_id": id, "message": {
                    "message_id": id, "chat": {"id": 777, "type": "private"},
                    "reply_to_message": {"message_id": 2, "from": {"id": sender},
                        "chat": {"id": 777, "type": "private"}, "text": sent.text, "entities": entities},
                    "text": words
                }
            })).unwrap();
            Box::pin(ingest_updates(
                &gateway.state,
                &client,
                "12345",
                vec![update],
            ))
            .await
            .unwrap();
        };
        // A copy from the person or an ordinary echo from the agent is
        // not a delivery receipt, even with the same text.
        reply(6, 777, sent.entities.clone(), "allow #999").await;
        reply(7, 12345, json!([]), "allow #999").await;
        let records = gateway
            .state
            .storage
            .chat_delivery_records_for("telegram", "12345", "777")
            .await
            .unwrap();
        assert!(records[0].external_message_ids.is_empty());
        reply(8, 12345, sent.entities.clone(), "allow").await;
        assert_eq!(
            gateway
                .state
                .storage
                .get_approval(question.id)
                .await
                .unwrap()
                .unwrap()
                .state,
            swage_storage::ApprovalState::Approved
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_telegram_reply_reaches_only_the_question_in_the_message_it_names() {
        use swage_storage::ApprovalState;

        let (gateway, client, telegram) = linked_questions().await;
        let state = &gateway.state;
        let ask = async |prompt| {
            gateway
                .ask_for_administrator(gateway.session_id, prompt)
                .await
        };
        let old = ask("First question".into()).await;
        state
            .storage
            .withdraw_session_question(gateway.session_id, old.id, "withdrawn")
            .await
            .unwrap();
        let open = ask("x".repeat(9000)).await;
        // Message 2 carried the withdrawn question. Messages 4, 6 and 8
        // carry the open question. Message 5 was unrelated.
        assert_eq!(telegram.sent.lock().unwrap().len(), 4);
        let reply = async |id: i64, target: i64, words: &str| {
            let update = serde_json::from_value(json!({
                "update_id": id,
                "message": {
                    "message_id": id,
                    "date": chrono::Utc::now().timestamp() + 60,
                    "chat": {"id": 777, "type": "private"},
                    "reply_to_message": {"message_id": target, "chat": {"id": 777, "type": "private"}},
                    "text": words
                }
            })).unwrap();
            Box::pin(ingest_updates(state, &client, "12345", vec![update]))
                .await
                .unwrap();
            state
                .storage
                .get_approval(open.id)
                .await
                .unwrap()
                .unwrap()
                .state
        };
        // Even a direct reply must follow the final part.
        assert_eq!(reply(7, 4, "allow").await, ApprovalState::Pending);
        assert_eq!(reply(100, 2, "allow").await, ApprovalState::Pending);
        assert_eq!(reply(101, 5, "allow").await, ApprovalState::Pending);
        let other = ask("Another question".into()).await;
        let other_code = state.storage.chat_code_of(other.id).await.unwrap().unwrap();
        assert_eq!(
            reply(102, 6, &format!("allow #{other_code}")).await,
            ApprovalState::Pending
        );
        assert_eq!(reply(103, 6, "allow").await, ApprovalState::Approved);
        let [remaining] = gateway.waiting().await.try_into().unwrap();
        assert_eq!(remaining.id, other.id);
    }

    /// An agent that decides to wait for a question sends the chat the same
    /// wording again. The person may still reply to the first message.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_to_either_telegram_message_of_a_question_answers_it() {
        use swage_protocol::client::agent_question::{QuestionProgress, QuestionWording};
        use swage_storage::agent_questions::{Edit, Scope};

        // The stand-in numbers what it sends 2, 4 and so on. Both messages
        // also carry the same code for a reply written without quoting one.
        // Message 3 predates the resend. A code sent then can still answer
        // message 2, but a native reply to message 4 cannot borrow its receipt.
        for (replied_to, id, accepted) in [
            (Some(2), 9, true),
            (Some(4), 9, true),
            (None, 3, true),
            (Some(4), 3, false),
        ] {
            let (gateway, client, telegram) = linked_questions().await;
            let state = &gateway.state;
            let run = crate::question::fixture::running(&gateway, false).await;
            let questions = async || {
                state
                    .storage
                    .agent_questions(Scope::Turn(run.turn_id))
                    .await
                    .unwrap()
            };
            let ask = Edit::Ask {
                wording: QuestionWording {
                    question: "Is Bath close enough?".into(),
                    suggestions: vec![],
                    multiple: false,
                },
                wait: false,
            };
            let wait = Edit::Revise {
                number: 1,
                question: None,
                suggestions: None,
                multiple: None,
                wait: Some(true),
            };
            for (edit, message) in [(ask, 2), (wait, 4)] {
                let asked = crate::agent_questions::ask(state, run.turn_id, None, vec![edit])
                    .await
                    .unwrap();
                assert!(asked.is_ok());
                let arrived = gateway
                    .comes_to(|| async {
                        questions().await[0]
                            .chats
                            .iter()
                            .any(|copy| copy.message_ids.contains(&message))
                    })
                    .await;
                assert!(arrived);
            }
            // Hold the next turn so we can see exactly what reaches it.
            state
                .occupy_session(run.session_id, Default::default())
                .await;
            let mut message = json!({
                "message_id": id,
                "date": chrono::Utc::now().timestamp() + 60,
                "chat": {"id": 777, "type": "private"},
                "text": "Bath will do"
            });
            if let Some(target) = replied_to {
                message["reply_to_message"] = json!({
                    "message_id": target,
                    "chat": {"id": 777, "type": "private"}
                });
            } else {
                let sent = telegram.sent.lock().unwrap();
                let code = sent[0]
                    .text
                    .split_whitespace()
                    .find(|word| word.starts_with("#q"))
                    .unwrap();
                message["text"] = json!(format!("{code} Bath will do"));
            }
            let update =
                serde_json::from_value(json!({"update_id": id, "message": message})).unwrap();
            Box::pin(ingest_updates(state, &client, "12345", vec![update]))
                .await
                .unwrap();
            let queued = state
                .storage
                .list_queued_turn_inputs(run.session_id)
                .await
                .unwrap();
            state.vacate_session(run.session_id).await;
            let progress = &questions().await[0].view.progress;
            if !accepted {
                assert_eq!(*progress, QuestionProgress::Open);
                assert!(queued.is_empty());
                continue;
            }
            assert!(matches!(progress, QuestionProgress::Answered { .. }));
            assert_eq!(queued.len(), 1);
            assert!(queued[0].content.contains("Is Bath close enough?"));
            assert!(queued[0].content.contains("Bath will do"));
            assert_eq!(queued[0].delivery_targets.len(), 1);
        }
    }

    async fn ask_in_telegram(state: &AppState, turn: Uuid, text: String) {
        ask_in_telegram_between(state, turn, text, &[]).await;
    }

    async fn ask_in_telegram_between(
        state: &AppState,
        turn: Uuid,
        text: String,
        suggestions: &[&str],
    ) {
        use swage_protocol::client::agent_question::{QuestionWording, SuggestedAnswer};
        use swage_storage::agent_questions::Edit;
        let suggested = |label: &&str| SuggestedAnswer {
            label: (*label).into(),
            explanation: "One way to go".into(),
        };
        let ask = Edit::Ask {
            wording: QuestionWording {
                question: text,
                suggestions: suggestions.iter().map(suggested).collect(),
                multiple: false,
            },
            wait: true,
        };
        crate::agent_questions::ask(state, turn, None, vec![ask])
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_native_reply_can_supply_a_lost_receipt_only_for_the_part_it_names() {
        use swage_storage::agent_questions::Scope;
        for complete in [true, false] {
            let (gateway, client, telegram) = linked_questions().await;
            let state = &gateway.state;
            telegram.lose_answer.store(true, Ordering::SeqCst);
            let words = if complete {
                "Where next?".into()
            } else {
                "Long question ".repeat(600)
            };
            let turn = crate::question::fixture::running(&gateway, false)
                .await
                .turn_id;
            ask_in_telegram(state, turn, words).await;
            assert!(
                gateway
                    .comes_to(|| async {
                        !state
                            .storage
                            .list_delivery_records()
                            .await
                            .unwrap()
                            .is_empty()
                    })
                    .await
            );
            telegram.lose_answer.store(false, Ordering::SeqCst);
            assert_eq!(telegram.sent.lock().unwrap().len(), 1);
            let first = telegram.sent.lock().unwrap()[0].clone();
            state
                .storage
                .update_turn_state(turn, TurnState::Interrupted)
                .await
                .unwrap();
            crate::agent_questions::restore(state).await.unwrap();
            state
                .occupy_session(gateway.session_id, Default::default())
                .await;
            let reply = |id: i64, text: &str| {
                serde_json::from_value(json!({
                "update_id": id,
                "message": {
                    "message_id": id, "chat": {"id": 777, "type": "private"},
                    "reply_to_message": {"message_id": 2, "chat": {"id": 777, "type": "private"},
                        "from": {"id": 12345}, "text": first.text, "entities": first.entities},
                    "text": text
                }
            })).unwrap()
            };
            // The same update twice, then another message to the same copy.
            for update in [
                reply(11, "Bristol"),
                reply(11, "Bristol"),
                reply(12, "London"),
            ] {
                Box::pin(ingest_updates(state, &client, "12345", vec![update]))
                    .await
                    .unwrap();
            }
            let queued = state
                .storage
                .list_queued_turn_inputs(gateway.session_id)
                .await
                .unwrap();
            let row = state
                .storage
                .agent_questions(Scope::Turn(turn))
                .await
                .unwrap()
                .remove(0);
            assert_eq!(row.open(), !complete);
            if complete {
                assert_eq!(queued.len(), 1);
                assert!(queued[0].content.contains("Where next?"));
                assert!(queued[0].content.contains("Bristol"));
            } else {
                assert!(queued.is_empty());
            }
            assert!(
                state
                    .storage
                    .list_pending_channel_messages()
                    .await
                    .unwrap()
                    .is_empty()
            );
            let ordinary = serde_json::from_value(json!({
                "update_id": 13, "message": { "message_id": 13,
                    "chat": {"id": 777, "type": "private"},
                    "text": "#quarter-end prepare the report" }
            }))
            .unwrap();
            Box::pin(ingest_updates(state, &client, "12345", vec![ordinary]))
                .await
                .unwrap();
            let after = state
                .storage
                .list_queued_turn_inputs(gateway.session_id)
                .await
                .unwrap();
            assert_eq!(after.len(), queued.len() + 1);
            assert_eq!(
                after.last().unwrap().content,
                "#quarter-end prepare the report"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_code_on_the_last_part_answers_even_after_a_lost_receipt_and_restart() {
        for long in [false, true] {
            let (gateway, client, telegram) = linked_questions().await;
            let state = &gateway.state;
            let run = crate::question::fixture::running(&gateway, false).await;
            telegram.pause_second.store(long, Ordering::SeqCst);
            telegram.lose_answer.store(!long, Ordering::SeqCst);
            ask_in_telegram(
                state,
                run.turn_id,
                "Where next? ".repeat(if long { 500 } else { 1 }),
            )
            .await;
            if long {
                tokio::time::timeout(Duration::from_secs(5), telegram.polling.notified())
                    .await
                    .unwrap();
                telegram.lose_answer.store(true, Ordering::SeqCst);
                telegram.resume.notify_one();
            }
            state.drain_sends().await;
            telegram.lose_answer.store(false, Ordering::SeqCst);
            let mut sent = telegram.sent.lock().unwrap().clone();
            let last = sent.pop().unwrap();
            let code = last
                .text
                .split_whitespace()
                .find(|word| word.starts_with("#q"))
                .unwrap();
            assert!(sent.iter().all(|part| !part.text.contains(code)));
            state
                .storage
                .update_turn_state(run.turn_id, TurnState::Interrupted)
                .await
                .unwrap();
            crate::agent_questions::restore(state).await.unwrap();
            state
                .occupy_session(run.session_id, Default::default())
                .await;
            let separator = if long { "; " } else { " " };
            let reply = |id: i64, date: i64, answer: &str| {
                serde_json::from_value(json!({
                    "update_id": id, "message": {
                        "message_id": id, "date": date, "chat": {"id": 777, "type": "private"},
                        "text": format!("{code}{separator}{answer}")
                    }
                }))
                .unwrap()
            };
            let now = chrono::Utc::now().timestamp();
            for update in [
                reply(10, 1, "Bath"),
                reply(11, now, "Bristol"),
                reply(11, now, "Bristol"),
                reply(12, now, "London"),
            ] {
                Box::pin(ingest_updates(state, &client, "12345", vec![update]))
                    .await
                    .unwrap();
            }
            let queued = state
                .storage
                .list_queued_turn_inputs(run.session_id)
                .await
                .unwrap();
            assert_eq!(queued.len(), 1);
            assert!(queued[0].content.contains("Bristol"));
            crate::agent_questions::tests::finish_answer(&gateway, "The itinerary").await;
            assert_eq!(
                telegram
                    .sent
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|m| m.text == "The itinerary")
                    .count(),
                1
            );
        }
    }

    async fn fresh_reporting_run() -> (
        crate::question::fixture::Fixture,
        Arc<TelegramClient>,
        MockTelegramState,
        Uuid,
        swage_agent::context::TurnExecutionContext,
    ) {
        let (mut gateway, client, telegram) = linked_questions().await;
        let reporting = gateway.session_id;
        let policy = swage_storage::SessionPolicy::Fresh {
            topic_id: Some(gateway.state.topic_store.general_scope().await.unwrap().id),
            agent_id: gateway.agent_id.clone(),
        };
        let target = DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::Telegram,
            account: "12345".into(),
            conversation: "777".into(),
        };
        let (_, run) =
            crate::agent_questions::tests::scheduled_run(&mut gateway, policy, &[target]).await;
        (gateway, client, telegram, reporting, run)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn punctuation_keeps_an_answer_with_the_question_and_out_of_the_reporting_chat() {
        use swage_protocol::client::agent_question::{PersonAnswer, QuestionProgress};
        use swage_storage::agent_questions::Scope;

        for (before, after) in [
            ("", ": "),
            ("", ", "),
            ("", ". "),
            ("(", ") "),
            ("“", "”："),
            ("", "— "),
        ] {
            let (gateway, client, telegram, reporting, run) = fresh_reporting_run().await;
            let state = &gateway.state;
            ask_in_telegram(state, run.turn_id, "Where next?".into()).await;
            state.drain_sends().await;
            state
                .storage
                .update_turn_state(run.turn_id, TurnState::Completed)
                .await
                .unwrap();
            state.occupy_session(reporting, Default::default()).await;
            state
                .occupy_session(run.session_id, Default::default())
                .await;
            let code = telegram.sent.lock().unwrap()[0]
                .text
                .split_whitespace()
                .find(|word| word.starts_with("#q"))
                .unwrap()
                .to_owned();
            let prefix = format!("{before}{code}{after}");
            // No answer, then an answer, then another reply after closure.
            telegram.push_update(10, 777, &format!("{code}:"));
            telegram.push_update(11, 777, &format!("{prefix}Bristol, please!"));
            telegram.push_update(12, 777, &format!("{prefix}Bath"));
            Box::pin(poll_once(state, &client)).await.unwrap();

            let question = state
                .storage
                .agent_questions(Scope::Turn(run.turn_id))
                .await
                .unwrap()
                .remove(0);
            let QuestionProgress::Answered { answer, .. } = question.view.progress else {
                panic!("the question did not receive the reply starting with {prefix}");
            };
            assert_eq!(
                answer,
                PersonAnswer::Text {
                    text: "Bristol, please!".into()
                }
            );
            let queued = state
                .storage
                .list_queued_turn_inputs(run.session_id)
                .await
                .unwrap();
            assert_eq!(queued.len(), 1);
            assert!(queued[0].content.contains("Bristol, please!"));
            assert!(
                state
                    .storage
                    .list_queued_turn_inputs(reporting)
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(
                telegram.sent.lock().unwrap().len(),
                4,
                "each reply gets a notice"
            );

            let ordinary = format!("{code}st draft");
            telegram.push_update(13, 777, &ordinary);
            Box::pin(poll_once(state, &client)).await.unwrap();
            let messages = state
                .storage
                .list_queued_turn_inputs(reporting)
                .await
                .unwrap();
            assert_eq!(messages.len(), 1);
            assert_eq!(messages[0].content, ordinary);
        }
    }

    /// What the person writes is what the agent gets, with the code before it
    /// or after it, and a reply to word that an answer was no use tries again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reply_answers_as_written_with_the_code_at_either_end_or_quoting_the_notice() {
        use swage_protocol::client::agent_question::{PersonAnswer, QuestionProgress};
        use swage_storage::agent_questions::Scope;

        let text = |text: &str| PersonAnswer::Text { text: text.into() };
        let second = || PersonAnswer::Choices { indices: vec![1] };
        for (written, suggestions, expected) in [
            (&["{code} : 2"][..], &["Bath", "York"][..], second()),
            (&["{code}: 2."], &["Bath", "York"], second()),
            (&["2 {code}"], &["Bath", "York"], second()),
            (
                &["{code} You decide."],
                &["Bath", "York"],
                PersonAnswer::UseJudgement,
            ),
            (&["{code}: .."], &[], text("..")),
            (&["../reports {code}"], &[], text("../reports")),
            (&["Bath, please! {code}"], &[], text("Bath, please!")),
            // There is no seventh suggestion, and the notice says so.
            (&["{code} 7", "2"], &["Bath", "York"], second()),
        ] {
            let (gateway, client, telegram, reporting, run) = fresh_reporting_run().await;
            let state = &gateway.state;
            let question = "Where next?".into();
            ask_in_telegram_between(state, run.turn_id, question, suggestions).await;
            state.drain_sends().await;
            state
                .storage
                .update_turn_state(run.turn_id, TurnState::Completed)
                .await
                .unwrap();
            for session in [reporting, run.session_id] {
                state.occupy_session(session, Default::default()).await;
            }
            let code = telegram.sent.lock().unwrap()[0]
                .text
                .split_whitespace()
                .find(|word| word.starts_with("#q"))
                .unwrap()
                .to_owned();
            for (again, words) in written.iter().enumerate() {
                let sent = telegram.sent.lock().unwrap().len();
                let id = 2 * sent + 1;
                let mut message = json!({
                    "message_id": id,
                    "date": chrono::Utc::now().timestamp(),
                    "chat": {"id": 777, "type": "private"},
                    "text": words.replace("{code}", &code)
                });
                if again > 0 {
                    let notice = telegram.sent.lock().unwrap()[sent - 1].clone();
                    message["reply_to_message"] = json!({
                        "message_id": 2 * sent,
                        "chat": {"id": 777, "type": "private"},
                        "from": {"id": 12345},
                        "text": notice.text,
                        "entities": notice.entities,
                    });
                }
                let update = json!({"update_id": id, "message": message});
                let update = serde_json::from_value(update).unwrap();
                Box::pin(ingest_updates(state, &client, "12345", vec![update]))
                    .await
                    .unwrap();
            }
            let asked = state.storage.agent_questions(Scope::Turn(run.turn_id));
            let question = asked.await.unwrap().remove(0);
            let QuestionProgress::Answered { answer, .. } = question.view.progress else {
                panic!("{written:?} did not answer the question");
            };
            assert_eq!(answer, expected, "{written:?}");
            let started = state.storage.list_queued_turn_inputs(reporting).await;
            assert!(started.unwrap().is_empty(), "{written:?} began other work");
        }
    }

    /// A chat that gets a schedule's reports is asked what the schedule's
    /// work asks, however its bot is spelt there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_schedules_chat_is_asked_by_any_name_of_its_own_bot_alone() {
        for (bot, chat, asked) in [
            ("mybot", "777", true),
            ("@my_bot", "777", true),
            ("54321", "777", false),
            ("mybot", "888", false),
        ] {
            let (mut gateway, _client, telegram) = linked_questions().await;
            let policy = swage_storage::SessionPolicy::Fresh {
                topic_id: Some(gateway.state.topic_store.general_scope().await.unwrap().id),
                agent_id: gateway.agent_id.clone(),
            };
            let target = DeliveryTarget::Channel {
                integration: ExternalChannelIntegration::Telegram,
                account: bot.into(),
                conversation: chat.into(),
            };
            if bot == "54321" {
                // Another bot whose messages Swage has read.
                gateway
                    .state
                    .storage
                    .ingest_channel_inbound_with_link_commands(
                        Vec::new(),
                        Vec::new(),
                        "telegram",
                        bot,
                        "1",
                    )
                    .await
                    .unwrap();
            }
            let (schedule, run) =
                crate::agent_questions::tests::scheduled_run(&mut gateway, policy, &[target]).await;
            let state = &gateway.state;
            ask_in_telegram(state, run.turn_id, "Where next?".into()).await;
            state.drain_sends().await;
            let got = {
                let sent = telegram.sent.lock().unwrap();
                sent.iter()
                    .filter(|m| m.text.contains("Where next?"))
                    .count()
            };
            assert_eq!(got, usize::from(asked), "{bot} in {chat}");
            let mut permission = gateway
                .ask_for_administrator(run.session_id, "Restart the server?".into())
                .await;
            permission.place.as_mut().unwrap().schedule_id = Some(schedule);
            let chats = crate::question::chats::chats_for(state, &permission).await;
            assert_eq!(
                chats.unwrap().len(),
                usize::from(asked),
                "permission, {bot} in {chat}"
            );
        }
    }

    /// The chat answered, so it hears how the work its answer took up ended,
    /// for as long as it is linked and gets the schedule's reports.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reporting_chat_that_answered_hears_when_no_report_will_come() {
        use crate::agent_questions::tests::{change_destinations, end_answer};
        use swage_storage::model::TurnEnding;

        for ending in ["deleted", "closing", "failed"] {
            for (change, told) in [
                ("none", 1),
                ("own conversation deleted", 1),
                ("unlinked", 0),
                ("unscheduled", 0),
            ] {
                let (gateway, client, telegram, reporting, run) = fresh_reporting_run().await;
                let state = &gateway.state;
                ask_in_telegram(state, run.turn_id, "Where next?".into()).await;
                state.drain_sends().await;
                state
                    .storage
                    .update_turn_state(run.turn_id, TurnState::Completed)
                    .await
                    .unwrap();
                state
                    .occupy_session(run.session_id, Default::default())
                    .await;
                let code = telegram.sent.lock().unwrap()[0]
                    .text
                    .split_whitespace()
                    .find(|word| word.starts_with("#q"))
                    .unwrap()
                    .to_owned();
                say_in_chat(&telegram, &format!("{code} Bath"));
                Box::pin(poll_once(state, &client)).await.unwrap();
                match change {
                    "own conversation deleted" => {
                        assert!(state.storage.delete_session(reporting).await.unwrap());
                    }
                    "unlinked" => {
                        let links = &state.storage;
                        let gone = links.delete_channel_link("telegram", "12345", "777").await;
                        assert!(gone.unwrap());
                    }
                    "unscheduled" => {
                        let runs = state.storage.schedule_runs_of_turn(run.turn_id).await;
                        let schedule = runs.unwrap().remove(0).schedule_id;
                        change_destinations(&gateway, schedule, &[]).await;
                    }
                    _ => {}
                }
                let before = telegram.sent.lock().unwrap().len();
                match ending {
                    "deleted" => {
                        let deleted = state.storage.delete_session(run.session_id).await;
                        assert!(deleted.unwrap());
                        for _ in 0..2 {
                            crate::channel_gateway::drain_channel_queue_checked(state)
                                .await
                                .unwrap();
                        }
                    }
                    "closing" => {
                        state.turn_shutdown_started.store(true, Ordering::Release);
                        crate::agent_questions::tests::shut_down_answer(&gateway).await;
                    }
                    _ => end_answer(&gateway, TurnEnding::Failed("It broke".into())).await,
                }
                let sent = telegram.sent.lock().unwrap();
                let heard: Vec<_> = sent[before..].iter().map(|m| m.chat_id.as_str()).collect();
                assert_eq!(heard, vec!["777"; told], "{ending}, {change}");
            }
        }
    }

    /// A store that cannot say for a moment whether the chat is still linked
    /// has not said that it is not.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_report_waits_for_a_link_that_cannot_be_looked_up_yet() {
        use crate::agent_questions::tests::{answer_in_browser, finish_answer};
        let (gateway, _client, telegram, _, run) = fresh_reporting_run().await;
        answer_in_browser(&gateway, &run).await;
        let state = &gateway.state;
        // Closing keeps the finished report for the next start.
        state.turn_shutdown_started.store(true, Ordering::Release);
        finish_answer(&gateway, "The itinerary").await;
        state.turn_shutdown_started.store(false, Ordering::Release);
        let rename = async |from: &str, to: &str| {
            let sql = format!("ALTER TABLE {from} RENAME TO {to}");
            let renamed = gateway
                .storage
                .with_conn(move |conn| conn.execute(&sql, []));
            renamed.await.unwrap();
        };
        let left = crate::channel_gateway::OutstandingReplies::read(state)
            .await
            .unwrap();
        rename("channel_links", "out_of_reach").await;
        let starting = state.clone();
        let sending = tokio::spawn(async move { left.deliver(&starting).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!sending.is_finished());
        rename("out_of_reach", "channel_links").await;
        sending.await.unwrap();
        let sent = telegram.sent.lock().unwrap();
        let reports = sent.iter().filter(|m| m.text == "The itinerary").count();
        assert_eq!(reports, 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_reporting_conversation_keeps_the_schedule_question_and_reply() {
        for between_parts in [false, true] {
            let (gateway, client, telegram, reporting, run) = fresh_reporting_run().await;
            let state = &gateway.state;
            telegram.hold_receipt.store(between_parts, Ordering::SeqCst);
            ask_in_telegram(state, run.turn_id, "Where next? ".repeat(500)).await;
            if between_parts {
                tokio::time::timeout(Duration::from_secs(5), telegram.polling.notified())
                    .await
                    .unwrap();
                assert!(state.storage.delete_session(reporting).await.unwrap());
                telegram.resume.notify_one();
            }
            state.drain_sends().await;
            let parts = telegram.sent.lock().unwrap().clone();
            assert_eq!(parts.len(), 2);
            let code = parts[1]
                .text
                .split_whitespace()
                .find(|w| w.starts_with("#q"))
                .unwrap();
            state
                .storage
                .update_turn_state(run.turn_id, TurnState::Completed)
                .await
                .unwrap();
            state
                .occupy_session(run.session_id, Default::default())
                .await;
            if !between_parts {
                assert!(state.storage.delete_session(reporting).await.unwrap());
            }
            // The first reply opens the chat's replacement conversation.
            for (id, answer) in [(10, "Bristol"), (10, "Bristol"), (11, "Bath")] {
                telegram.push_update(id, 777, &format!("{code} {answer}"));
                Box::pin(poll_once(state, &client)).await.unwrap();
            }
            let replacement = state
                .storage
                .get_channel_link("telegram", "12345", "777")
                .await
                .unwrap()
                .unwrap()
                .session_id
                .unwrap();
            assert_ne!(replacement, reporting);
            assert_ne!(replacement, run.session_id);
            let queued = state
                .storage
                .list_queued_turn_inputs(run.session_id)
                .await
                .unwrap();
            assert_eq!(queued.len(), 1);
            assert!(queued[0].content.contains("Bristol"));
            assert!(
                state
                    .storage
                    .list_queued_turn_inputs(replacement)
                    .await
                    .unwrap()
                    .is_empty()
            );
            crate::agent_questions::tests::finish_answer(&gateway, "The itinerary").await;
            let sent = telegram.sent.lock().unwrap();
            assert_eq!(
                sent.iter()
                    .filter(|m| m.chat_id == "777" && m.text == "The itinerary")
                    .count(),
                1
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_browser_answer_reports_while_the_reporting_conversation_is_absent() {
        use crate::agent_questions::tests::{answer_in_browser, finish_answer};
        let (gateway, _, telegram, reporting, run) = fresh_reporting_run().await;
        let queued = answer_in_browser(&gateway, &run).await;
        let state = &gateway.state;
        assert!(state.storage.delete_session(reporting).await.unwrap());
        let targets =
            crate::channel_gateway::reply_targets(state, run.session_id, (&queued).into())
                .await
                .unwrap();
        assert!(targets.withheld_output.is_empty());
        assert_eq!(targets.output.len(), 1);
        finish_answer(&gateway, "The itinerary").await;
        let sent = telegram.sent.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[1].chat_id, "777");
        assert_eq!(sent[1].text, "The itinerary");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn explicitly_linking_in_the_same_topic_does_not_restore_the_exchange() {
        use crate::agent_questions::tests::{answer_in_browser, finish_answer};
        for browser in [false, true] {
            let (gateway, client, telegram, reporting, run) = fresh_reporting_run().await;
            let state = &gateway.state;
            if browser {
                answer_in_browser(&gateway, &run).await;
            } else {
                ask_in_telegram(state, run.turn_id, "Where next?".into()).await;
                state.drain_sends().await;
                state
                    .storage
                    .update_turn_state(run.turn_id, TurnState::Completed)
                    .await
                    .unwrap();
                state
                    .occupy_session(run.session_id, Default::default())
                    .await;
            }
            assert!(state.storage.delete_session(reporting).await.unwrap());
            Box::pin(link_chat(state, &client, &telegram, 10, 777)).await;
            let linked = state
                .storage
                .get_channel_link("telegram", "12345", "777")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                linked.topic_id,
                state.topic_store.general_scope().await.unwrap().id
            );
            assert_eq!(linked.agent_id, gateway.agent_id);
            if browser {
                // Even deleting the new conversation cannot revive the old link.
                assert!(
                    state
                        .storage
                        .delete_session(linked.session_id.unwrap())
                        .await
                        .unwrap()
                );
                finish_answer(&gateway, "The itinerary").await;
                assert!(
                    telegram
                        .sent
                        .lock()
                        .unwrap()
                        .iter()
                        .all(|m| m.text != "The itinerary")
                );
            } else {
                let question = telegram.sent.lock().unwrap()[0].text.clone();
                let code = question
                    .split_whitespace()
                    .find(|w| w.starts_with("#q"))
                    .unwrap();
                telegram.push_update(11, 777, &format!("{code} Bristol"));
                Box::pin(poll_once(state, &client)).await.unwrap();
                assert!(
                    state
                        .storage
                        .list_queued_turn_inputs(run.session_id)
                        .await
                        .unwrap()
                        .is_empty()
                );
                assert_eq!(
                    state
                        .storage
                        .agent_questions(swage_storage::agent_questions::Scope::Open)
                        .await
                        .unwrap()
                        .len(),
                    1
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn replies_to_a_deleted_runs_question_never_instruct_the_reporting_conversation() {
        let (gateway, client, telegram, reporting, run) = fresh_reporting_run().await;
        let state = &gateway.state;
        ask_in_telegram(state, run.turn_id, "Where next? ".repeat(500)).await;
        state.drain_sends().await;
        let sent = telegram.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        state
            .storage
            .update_turn_state(run.turn_id, TurnState::Completed)
            .await
            .unwrap();
        state.occupy_session(reporting, Default::default()).await;
        let reply = |id: i64, part: usize, marked: bool| {
            let original = &sent[part];
            serde_json::from_value(json!({
                "update_id": id, "message": {
                    "message_id": id, "chat": {"id": 777, "type": "private"},
                    "reply_to_message": {"message_id": (part + 1) * 2,
                        "chat": {"id": 777, "type": "private"}, "from": {"id": 12345},
                        "text": original.text, "entities": if marked {original.entities.clone()} else {json!([])}},
                    "text": "Bristol"
                }
            })).unwrap()
        };
        // The first reply is already in the inbox when the question disappears.
        state.turn_shutdown_started.store(true, Ordering::Release);
        Box::pin(ingest_updates(
            state,
            &client,
            "12345",
            vec![reply(11, 0, true)],
        ))
        .await
        .unwrap();
        assert!(state.storage.delete_session(run.session_id).await.unwrap());
        state.turn_shutdown_started.store(false, Ordering::Release);
        crate::channel_gateway::drain_channel_queue_checked(state)
            .await
            .unwrap();
        for update in [reply(12, 1, true), reply(12, 1, true)] {
            Box::pin(ingest_updates(state, &client, "12345", vec![update]))
                .await
                .unwrap();
        }
        assert!(
            state
                .storage
                .list_queued_turn_inputs(reporting)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            state
                .storage
                .list_pending_channel_messages()
                .await
                .unwrap()
                .is_empty()
        );
        assert_eq!(telegram.sent.lock().unwrap().len(), 4);
        // The same words in an ordinary message carry no question marker.
        Box::pin(ingest_updates(
            state,
            &client,
            "12345",
            vec![reply(13, 0, false)],
        ))
        .await
        .unwrap();
        let queued = state
            .storage
            .list_queued_turn_inputs(reporting)
            .await
            .unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].content, "Bristol");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scheduled_report_goes_to_destinations_that_were_never_asked() {
        use crate::agent_questions::tests::{answer_in_browser, finish_answer, scheduled_run};
        let (mut gateway, _, telegram) = linked_questions().await;
        // The link for 777 uses the bot's numeric id, so it is asked. 888 has
        // no link, and 999 first links after the question.
        let targets =
            [("mybot", "777"), ("mybot", "888"), ("12345", "999")].map(|(account, chat)| {
                DeliveryTarget::Channel {
                    integration: ExternalChannelIntegration::Telegram,
                    account: account.into(),
                    conversation: chat.into(),
                }
            });
        let policy = swage_storage::SessionPolicy::Continuation {
            session_id: gateway.session_id,
        };
        let (_, run) = scheduled_run(&mut gateway, policy, &targets).await;
        answer_in_browser(&gateway, &run).await;
        let asked: Vec<_> = {
            let sent = telegram.sent.lock().unwrap();
            sent.iter().map(|m| m.chat_id.clone()).collect()
        };
        assert_eq!(asked, ["777"]);
        let state = &gateway.state;
        state
            .storage
            .upsert_channel_link(swage_storage::NewChannelLink {
                integration: "telegram".into(),
                account: "12345".into(),
                conversation: "999".into(),
                topic_id: state.topic_store.general_scope().await.unwrap().id,
                agent_id: gateway.agent_id.clone(),
                session_id: Some(gateway.session_id),
                home_target: None,
            })
            .await
            .unwrap();
        let report = "Here is the itinerary";
        finish_answer(&gateway, report).await;
        let sent = telegram.sent.lock().unwrap();
        let reports = &sent[asked.len()..];
        let mut chats: Vec<_> = reports.iter().map(|m| m.chat_id.as_str()).collect();
        chats.sort_unstable();
        assert_eq!(chats, ["777", "888", "999"]);
        assert!(reports.iter().all(|m| m.text == report));
    }

    /// Everything the person writes in the chat is numbered after what the
    /// bot has sent there.
    fn say_in_chat(telegram: &MockTelegramState, words: &str) {
        let after = 2 * telegram.sent.lock().unwrap().len() + 1;
        telegram.push_update(after.try_into().unwrap(), 777, words);
    }

    /// A schedule asks for permission, and below it in the chat the
    /// conversation's agent asks a question of its own.
    async fn permission_above_a_question(
        suggestions: &[&str],
    ) -> (
        crate::question::fixture::Fixture,
        Arc<TelegramClient>,
        MockTelegramState,
        swage_storage::ApprovalRequest,
        Uuid,
    ) {
        use swage_protocol::client::agent_question::{QuestionWording, SuggestedAnswer};
        let (mut gateway, client, telegram) = linked_questions().await;
        let talking = gateway.session_id;
        let policy = swage_storage::SessionPolicy::Fresh {
            topic_id: Some(gateway.state.topic_store.general_scope().await.unwrap().id),
            agent_id: gateway.agent_id.clone(),
        };
        let chat = DeliveryTarget::Channel {
            integration: ExternalChannelIntegration::Telegram,
            account: "12345".into(),
            conversation: "777".into(),
        };
        let (_, run) =
            crate::agent_questions::tests::scheduled_run(&mut gateway, policy, &[chat]).await;
        let permit = gateway
            .ask_for_administrator(run.session_id, "Restart the server?".into())
            .await;
        gateway.session_id = talking;
        let turn = crate::question::fixture::running(&gateway, false)
            .await
            .turn_id;
        let ask = swage_storage::agent_questions::Edit::Ask {
            wording: QuestionWording {
                question: "Is Bath close enough?".into(),
                suggestions: suggestions
                    .iter()
                    .map(|label| SuggestedAnswer {
                        label: (*label).into(),
                        explanation: "One way to go".into(),
                    })
                    .collect(),
                multiple: false,
            },
            wait: true,
        };
        crate::agent_questions::ask(&gateway.state, turn, None, vec![ask])
            .await
            .unwrap()
            .unwrap();
        gateway.state.drain_sends().await;
        {
            let sent = telegram.sent.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert!(sent[0].text.contains("Restart the server?"));
            assert!(sent[1].text.contains("Is Bath close enough?"));
        }
        gateway
            .state
            .occupy_session(talking, Default::default())
            .await;
        (gateway, client, telegram, permit, turn)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_yes_meant_for_an_agents_question_never_gives_a_permission() {
        use swage_protocol::client::agent_question::{PersonAnswer, RespondToQuestion};
        use swage_storage::ApprovalState;
        use swage_storage::agent_questions::{Change, Edit, Scope};

        for closing in ["withdrawn", "expired", "answered in Swage", "deleted"] {
            let (gateway, client, telegram, permit, turn) =
                permission_above_a_question(&["Bath", "York"]).await;
            let state = &gateway.state;
            let question = state
                .storage
                .agent_questions(Scope::Turn(turn))
                .await
                .unwrap()
                .remove(0);
            // Written while the question is open, and read once it is not.
            say_in_chat(&telegram, "yes");
            match closing {
                "withdrawn" => {
                    let withdraw = Change::Edit {
                        turn,
                        hold: false,
                        minutes: None,
                        route: Default::default(),
                        edits: vec![Edit::Withdraw { number: 1 }],
                    };
                    let changed = state.storage.change_agent_questions(withdraw).await;
                    assert!(changed.unwrap().is_ok());
                }
                "expired" => {
                    state
                        .storage
                        .update_turn_state(turn, TurnState::Completed)
                        .await
                        .unwrap();
                    gateway
                        .storage
                        .with_conn(|db| {
                            db.execute(
                                "UPDATE agent_questions
                                 SET record = json_set(record, '$.view.deadline', ?1)",
                                [chrono::Utc::now().to_rfc3339()],
                            )
                        })
                        .await
                        .unwrap();
                }
                "answered in Swage" => {
                    let respond = Change::Respond {
                        id: question.view.id,
                        response: RespondToQuestion::Send {
                            revision: 1,
                            answer: PersonAnswer::Text {
                                text: "Too far".into(),
                            },
                        },
                        source: None,
                    };
                    let changed = state.storage.change_agent_questions(respond).await;
                    assert!(changed.unwrap().is_ok());
                }
                _ => {
                    let deleted = state.storage.delete_session(gateway.session_id).await;
                    assert!(deleted.unwrap());
                }
            }
            let standing = async || {
                let stored = state.storage.get_approval(permit.id).await;
                stored.unwrap().unwrap().state
            };
            Box::pin(poll_once(state, &client)).await.unwrap();
            assert_eq!(standing().await, ApprovalState::Pending, "{closing}");
            assert_eq!(telegram.sent.lock().unwrap().len(), 3, "{closing}");
            let chats_own = state
                .storage
                .get_channel_link("telegram", "12345", "777")
                .await
                .unwrap()
                .unwrap()
                .session_id
                .unwrap();
            let queued = state.storage.list_queued_turn_inputs(chats_own).await;
            assert!(queued.unwrap().is_empty(), "{closing}");

            // Nothing in the chat says that it closed, so a yes or numbered
            // choice an hour later can still be meant for it.
            gateway
                .storage
                .with_conn(|db| {
                    let before = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
                    db.execute(
                        "UPDATE agent_questions SET record = json_set(record, '$.closed_at', ?1)",
                        [&before],
                    )?;
                    db.execute(
                        "UPDATE removed_question_copies SET closed_at = ?1",
                        [&before],
                    )
                })
                .await
                .unwrap();
            for ambiguous in [
                "yes",
                "Yes, everywhere",
                "yes, always",
                "yes, just this once",
                "yes, for this conversation",
                "ok for everyone",
                "do it once",
                "Approved",
                "approve",
                "Approve it",
                "allowed",
                "approve, always",
                "approved for everyone",
                "approve 1",
                "reject it",
                "deny",
                "refuse",
                "yes 1",
                "yes, always 1",
            ] {
                say_in_chat(&telegram, ambiguous);
                Box::pin(poll_once(state, &client)).await.unwrap();
                assert_eq!(
                    standing().await,
                    ApprovalState::Pending,
                    "{closing}: {ambiguous}"
                );
            }

            let code = state
                .storage
                .chat_code_of(permit.id)
                .await
                .unwrap()
                .unwrap();
            say_in_chat(&telegram, &format!("yes #{code}"));
            Box::pin(poll_once(state, &client)).await.unwrap();
            assert_eq!(standing().await, ApprovalState::Approved, "{closing}");
        }
    }

    /// Close every agent's question as `ago`, as though elsewhere.
    async fn closed_elsewhere(
        gateway: &crate::question::fixture::Fixture,
        turn: Uuid,
        ago: chrono::Duration,
    ) {
        use swage_storage::agent_questions::{Change, Edit};
        let withdraw = Change::Edit {
            turn,
            hold: false,
            minutes: None,
            route: Default::default(),
            edits: vec![Edit::Withdraw { number: 1 }],
        };
        let changed = gateway.state.storage.change_agent_questions(withdraw).await;
        assert!(changed.unwrap().is_ok());
        gateway
            .storage
            .with_conn(move |db| {
                db.execute(
                    "UPDATE agent_questions SET record = json_set(record, '$.closed_at', ?1)",
                    [(chrono::Utc::now() - ago).to_rfc3339()],
                )
            })
            .await
            .unwrap();
    }

    /// Making a question wait sends it to the chat again. The chat can get
    /// the first copy last, below a request for permission that came between.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_yes_below_a_late_copy_of_an_agents_question_never_gives_a_permission() {
        use swage_storage::ApprovalState;
        use swage_storage::agent_questions::Edit;

        for receipt_lost in [false, true] {
            let (gateway, client, telegram) = linked_questions().await;
            let state = &gateway.state;
            let turn = crate::question::fixture::running(&gateway, false)
                .await
                .turn_id;
            telegram.hold_arrival.store(true, Ordering::SeqCst);
            ask_in_telegram(state, turn, "Is Bath close enough?".into()).await;
            telegram.polling.notified().await;
            let wait_less = Edit::Revise {
                number: 1,
                question: None,
                suggestions: None,
                multiple: None,
                wait: Some(false),
            };
            crate::agent_questions::ask(state, turn, None, vec![wait_less])
                .await
                .unwrap()
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while telegram.sent.lock().unwrap().is_empty() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the second copy arrives while the first is held");
            let permit = gateway
                .ask_for_administrator(gateway.session_id, "Restart the server?".into())
                .await;
            telegram.lose_answer.store(receipt_lost, Ordering::SeqCst);
            telegram.resume.notify_one();
            state.drain_sends().await;
            telegram.lose_answer.store(false, Ordering::SeqCst);
            {
                let sent = telegram.sent.lock().unwrap();
                let texts: Vec<_> = sent.iter().map(|m| m.text.as_str()).collect();
                assert!(texts[0].contains("Is Bath close enough?"), "{texts:?}");
                assert!(texts[1].contains("Restart the server?"), "{texts:?}");
                assert!(texts[2].contains("Is Bath close enough?"), "{texts:?}");
            }
            closed_elsewhere(&gateway, turn, chrono::Duration::hours(1)).await;
            let standing = async || {
                let stored = state.storage.get_approval(permit.id).await;
                stored.unwrap().unwrap().state
            };
            for words in ["yes", "yes 1", "Approved", "yes, always"] {
                say_in_chat(&telegram, words);
                Box::pin(poll_once(state, &client)).await.unwrap();
                assert_eq!(
                    standing().await,
                    ApprovalState::Pending,
                    "{words}, receipt lost: {receipt_lost}"
                );
            }
            say_in_chat(&telegram, "allow #1");
            Box::pin(poll_once(state, &client)).await.unwrap();
            assert_eq!(standing().await, ApprovalState::Approved);
        }
    }

    /// A copy Telegram never confirmed arrived, if at all, before its request
    /// ran out. It doesn't stand below everything that is asked afterwards.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_plain_yes_still_answers_a_permission_asked_long_after_an_unconfirmed_question() {
        let (gateway, client, telegram) = linked_questions().await;
        let state = &gateway.state;
        let turn = crate::question::fixture::running(&gateway, false)
            .await
            .turn_id;
        telegram.lose_answer.store(true, Ordering::SeqCst);
        ask_in_telegram(state, turn, "Is Bath close enough?".into()).await;
        state.drain_sends().await;
        telegram.lose_answer.store(false, Ordering::SeqCst);
        closed_elsewhere(&gateway, turn, chrono::Duration::minutes(30)).await;
        gateway
            .storage
            .with_conn(|db| {
                db.execute(
                    "UPDATE agent_questions SET record = json_set(record,
                         '$.chats[0].started_at', ?1, '$.chats[0].pending.started_at', ?1)",
                    [(chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339()],
                )
            })
            .await
            .unwrap();
        let permit = gateway
            .ask_for_administrator(gateway.session_id, "Restart the server?".into())
            .await;
        say_in_chat(&telegram, "yes");
        Box::pin(poll_once(state, &client)).await.unwrap();
        let stored = state.storage.get_approval(permit.id).await;
        assert_eq!(
            stored.unwrap().unwrap().state,
            swage_storage::ApprovalState::Approved
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn keep_it_beside_an_agents_question_keeps_no_change() {
        use swage_storage::ApprovalState;

        for (unclear, clear, expected) in [
            ("keep it", "keep it #1", ApprovalState::Approved),
            ("put it back", "put it back #1", ApprovalState::Rejected),
            ("Keep that.", "allow", ApprovalState::Approved),
            ("undo it 1", "undo it #1", ApprovalState::Rejected),
        ] {
            for closed in [false, true] {
                let (gateway, client, telegram) = linked_questions().await;
                let state = &gateway.state;
                let change = gateway.ask_to_keep_a_change().await;
                let turn = crate::question::fixture::running(&gateway, false)
                    .await
                    .turn_id;
                ask_in_telegram(state, turn, "Keep the old layout?".into()).await;
                state.drain_sends().await;
                state
                    .occupy_session(gateway.session_id, Default::default())
                    .await;
                if closed {
                    closed_elsewhere(&gateway, turn, chrono::Duration::hours(1)).await;
                }
                for (words, expected) in
                    [(unclear, ApprovalState::Pending), (clear, expected.clone())]
                {
                    say_in_chat(&telegram, words);
                    Box::pin(poll_once(state, &client)).await.unwrap();
                    let stored = state.storage.get_approval(change.id).await;
                    let stored = stored.unwrap().unwrap().state;
                    assert_eq!(stored, expected, "{words}, closed: {closed}");
                    let notice = telegram.sent.lock().unwrap().last().unwrap().text.clone();
                    if expected == ApprovalState::Pending {
                        assert!(notice.contains("keep it #1"), "{notice}");
                    }
                }
            }
        }

        // With no change to keep, the words are for the agent.
        let (gateway, client, telegram) = linked_questions().await;
        let state = &gateway.state;
        let turn = crate::question::fixture::running(&gateway, false)
            .await
            .turn_id;
        ask_in_telegram(state, turn, "Keep the old layout?".into()).await;
        state.drain_sends().await;
        state
            .occupy_session(gateway.session_id, Default::default())
            .await;
        say_in_chat(&telegram, "keep it");
        Box::pin(poll_once(state, &client)).await.unwrap();
        let queued = state
            .storage
            .list_queued_turn_inputs(gateway.session_id)
            .await
            .unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].content, "keep it");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_delayed_yes_sent_while_an_agents_question_above_a_permission_was_open_gives_nothing()
    {
        use swage_storage::ApprovalState;
        use swage_storage::agent_questions::{Change, Edit, Scope};

        let (gateway, client, telegram) = linked_questions().await;
        let state = &gateway.state;
        let turn = crate::question::fixture::running(&gateway, false)
            .await
            .turn_id;
        ask_in_telegram(state, turn, "Is Bath close enough?".into()).await;
        state.drain_sends().await;
        let permit = gateway
            .ask_for_administrator(gateway.session_id, "Restart the server?".into())
            .await;
        state
            .occupy_session(gateway.session_id, Default::default())
            .await;

        let written_at = chrono::Utc::now() - chrono::Duration::minutes(2);
        let closed_at = chrono::Utc::now() - chrono::Duration::minutes(1);
        let withdraw = Change::Edit {
            turn,
            hold: false,
            minutes: None,
            route: Default::default(),
            edits: vec![Edit::Withdraw { number: 1 }],
        };
        assert!(
            state
                .storage
                .change_agent_questions(withdraw)
                .await
                .unwrap()
                .is_ok()
        );
        // Simulate a message written before the question closed, then read
        // after Swage came back up well past the closure window.
        gateway
            .storage
            .with_conn(|db| {
                let asked = (written_at - chrono::Duration::seconds(10)).to_rfc3339();
                db.execute(
                    "UPDATE agent_questions
                     SET record = json_set(record,
                                           '$.closed_at', ?1,
                                           '$.chats[0].started_at', ?2,
                                           '$.chats[0].delivered_at', ?2)",
                    [closed_at.to_rfc3339(), asked],
                )
            })
            .await
            .unwrap();
        for words in [
            "yes",
            "Yes, everywhere",
            "yes, just this once",
            "Approved",
            "approve, always",
            "reject it",
        ] {
            let after = (2 * telegram.sent.lock().unwrap().len() + 1) as i64;
            telegram.updates.lock().unwrap().push(TelegramUpdate {
                update_id: after,
                message: Some(TelegramMessage {
                    message_id: Some(after),
                    reply_to_message: None,
                    date: Some(written_at.timestamp()),
                    chat: TelegramChat {
                        id: 777,
                        kind: "private".into(),
                    },
                    from: Some(TelegramUser { id: 777 }),
                    text: Some(words.into()),
                }),
            });
            Box::pin(poll_once(state, &client)).await.unwrap();
            assert_eq!(
                state
                    .storage
                    .get_approval(permit.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                ApprovalState::Pending,
                "{words}"
            );
        }
        assert!(
            state
                .storage
                .agent_questions(Scope::Open)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn words_for_the_permission_itself_allow_it_beside_an_agents_question() {
        use swage_storage::ApprovalState;
        for (unclear, clear) in [
            ("yes", "allow"),
            ("Yes, everywhere", "allow everywhere"),
            ("yes, always", "allow everywhere"),
            ("yes, just this once", "allow just this once"),
            ("yes, this time", "yes, everywhere #1"),
            ("yes, for this conversation", "allow for this conversation"),
            ("ok for everyone", "allow everywhere 1"),
            ("do it once", "yes #1"),
            ("Approved", "allow"),
            ("approved.", "approved #1"),
            ("approve", "allow everywhere"),
            ("Approve it", "approve #1"),
            ("allowed", "allow"),
            ("approve, always", "allow everywhere"),
            ("approved for everyone", "allow everywhere 1"),
            ("approve 1", "approve #1"),
            ("reject it", "allow"),
            ("deny", "allow"),
            ("refuse", "allow"),
            ("yes 1", "yes #1"),
            ("yes 1", "allow 1"),
        ] {
            let (gateway, client, telegram, permit, _) = permission_above_a_question(&[]).await;
            let state = &gateway.state;
            for (words, expected) in [
                (unclear, ApprovalState::Pending),
                (clear, ApprovalState::Approved),
            ] {
                say_in_chat(&telegram, words);
                Box::pin(poll_once(state, &client)).await.unwrap();
                let stored = state.storage.get_approval(permit.id).await;
                assert_eq!(stored.unwrap().unwrap().state, expected, "{words}");
            }
            let open = swage_storage::agent_questions::Scope::Open;
            assert_eq!(
                state.storage.agent_questions(open).await.unwrap().len(),
                1,
                "the agent's question still waits"
            );
        }

        // A native reply to the permission message still answers it while an
        // agent's question sits below it.
        {
            let (gateway, client, telegram, permit, _) =
                permission_above_a_question(&["Bath", "York"]).await;
            let state = &gateway.state;
            let permit_msg_id = state
                .storage
                .chat_delivery_records_for("telegram", "12345", "777")
                .await
                .unwrap()
                .into_iter()
                .find(|d| d.question.id == permit.id)
                .unwrap()
                .external_message_ids[0];
            let after = (2 * telegram.sent.lock().unwrap().len() + 1) as i64;
            let native_yes: TelegramUpdate = serde_json::from_value(json!({
                "update_id": after,
                "message": {
                    "message_id": after,
                    "date": chrono::Utc::now().timestamp(),
                    "chat": {"id": 777, "type": "private"},
                    "reply_to_message": {"message_id": permit_msg_id, "chat": {"id": 777, "type": "private"}},
                    "text": "yes"
                }
            }))
            .unwrap();
            Box::pin(ingest_updates(state, &client, "12345", vec![native_yes]))
                .await
                .unwrap();
            assert_eq!(
                state
                    .storage
                    .get_approval(permit.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                ApprovalState::Approved
            );
            assert_eq!(
                state
                    .storage
                    .agent_questions(swage_storage::agent_questions::Scope::Open)
                    .await
                    .unwrap()
                    .len(),
                1
            );
        }

        // Once this chat has answered the agent's question itself, a plain yes
        // written afterwards answers the remaining permission right away.
        {
            let (gateway, client, telegram, permit, _) =
                permission_above_a_question(&["Bath", "York"]).await;
            let state = &gateway.state;
            let code = telegram.sent.lock().unwrap()[1]
                .text
                .split_whitespace()
                .find(|word| word.starts_with("#q"))
                .unwrap()
                .to_owned();
            say_in_chat(&telegram, &format!("{code} Bath"));
            Box::pin(poll_once(state, &client)).await.unwrap();
            let after = (2 * telegram.sent.lock().unwrap().len() + 1) as i64;
            telegram.updates.lock().unwrap().push(TelegramUpdate {
                update_id: after,
                message: Some(TelegramMessage {
                    message_id: Some(after),
                    reply_to_message: None,
                    date: Some(chrono::Utc::now().timestamp() + 2),
                    chat: TelegramChat {
                        id: 777,
                        kind: "private".into(),
                    },
                    from: Some(TelegramUser { id: 777 }),
                    text: Some("yes".into()),
                }),
            });
            Box::pin(poll_once(state, &client)).await.unwrap();
            assert_eq!(
                state
                    .storage
                    .get_approval(permit.id)
                    .await
                    .unwrap()
                    .unwrap()
                    .state,
                ApprovalState::Approved
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_plain_yes_still_answers_a_permission_asked_after_the_agents_question_closed() {
        use swage_storage::ApprovalState;
        for words in ["yes", "approve"] {
            let (gateway, client, telegram) = linked_questions().await;
            let state = &gateway.state;
            let turn = crate::question::fixture::running(&gateway, false)
                .await
                .turn_id;
            ask_in_telegram(state, turn, "Where next?".into()).await;
            state.drain_sends().await;
            state
                .storage
                .update_turn_state(turn, TurnState::Cancelled)
                .await
                .unwrap();
            let open = swage_storage::agent_questions::Scope::Open;
            assert!(
                state
                    .storage
                    .agent_questions(open)
                    .await
                    .unwrap()
                    .is_empty()
            );
            gateway
                .storage
                .with_conn(|db| {
                    db.execute(
                        "UPDATE agent_questions SET record = json_set(record, '$.closed_at', ?1)",
                        [(chrono::Utc::now() - chrono::Duration::minutes(1)).to_rfc3339()],
                    )
                })
                .await
                .unwrap();
            let permit = gateway
                .ask_for_administrator(gateway.session_id, "Restart the server?".into())
                .await;
            say_in_chat(&telegram, words);
            Box::pin(poll_once(state, &client)).await.unwrap();
            let stored = state.storage.get_approval(permit.id).await;
            assert_eq!(
                stored.unwrap().unwrap().state,
                ApprovalState::Approved,
                "{words}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_cut_off_by_closing_arrives_whole_at_the_next_start() {
        use swage_protocol::client::agent_question::{PersonAnswer, QuestionProgress};
        use swage_storage::agent_questions::Scope;
        for begun in [true, false] {
            let (gateway, client, telegram) = linked_questions().await;
            let state = &gateway.state;
            let turn = crate::question::fixture::running(&gateway, false)
                .await
                .turn_id;
            let words = "Where next? ".repeat(500);
            telegram.hold_receipt.store(begun, Ordering::SeqCst);
            if !begun {
                state.turn_shutdown_started.store(true, Ordering::Release);
            }
            ask_in_telegram(state, turn, words.clone()).await;
            if begun {
                tokio::time::timeout(Duration::from_secs(5), telegram.polling.notified())
                    .await
                    .unwrap();
                // Turns are still being ended, and the last signal is to come.
                state.turn_shutdown_started.store(true, Ordering::Release);
                telegram.resume.notify_one();
            }
            state.drain_sends().await;
            let cut_off = usize::from(begun);
            assert_eq!(telegram.sent.lock().unwrap().len(), cut_off);
            assert!(
                gateway.told().await.is_empty(),
                "nothing is left for the person to check"
            );
            state
                .storage
                .update_turn_state(turn, TurnState::Interrupted)
                .await
                .unwrap();
            state
                .occupy_session(gateway.session_id, Default::default())
                .await;

            // A second start finds nothing more to send.
            state.turn_shutdown_started.store(false, Ordering::Release);
            for _ in 0..2 {
                crate::agent_questions::restore(state).await.unwrap();
                state.drain_sends().await;
            }
            let parts = telegram.sent.lock().unwrap()[cut_off..].to_vec();
            assert_eq!(parts.len(), 2);
            let whole: String = parts.iter().map(|part| part.text.as_str()).collect();
            assert_eq!(whole.matches("next?").count(), 500);
            let code = parts[1]
                .text
                .split_whitespace()
                .find(|word| word.starts_with("#q"))
                .unwrap();
            for answer in ["../reports", "Bath"] {
                say_in_chat(&telegram, &format!("{code}:{answer}"));
                Box::pin(poll_once(state, &client)).await.unwrap();
            }
            let row = state
                .storage
                .agent_questions(Scope::Turn(turn))
                .await
                .unwrap()
                .remove(0);
            let QuestionProgress::Answered { answer, .. } = row.view.progress else {
                panic!("the question sent again takes an answer");
            };
            assert_eq!(
                answer,
                PersonAnswer::Text {
                    text: "../reports".into()
                }
            );
            let queued = state
                .storage
                .list_queued_turn_inputs(gateway.session_id)
                .await
                .unwrap();
            assert_eq!(queued.len(), 1);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn starting_sends_no_question_that_has_closed_or_whose_chat_has_moved() {
        for moved in [true, false] {
            let (gateway, _, telegram) = linked_questions().await;
            let state = &gateway.state;
            let turn = crate::question::fixture::running(&gateway, false)
                .await
                .turn_id;
            state.turn_shutdown_started.store(true, Ordering::Release);
            ask_in_telegram(state, turn, "Where next?".into()).await;
            state.drain_sends().await;
            let (ending, chat) = if moved {
                (TurnState::Interrupted, "777")
            } else {
                (TurnState::Cancelled, "888")
            };
            state.storage.update_turn_state(turn, ending).await.unwrap();
            crate::onboarding::create_channel_link(
                state,
                CreateChannelLinkRequest {
                    integration: "telegram".into(),
                    account: "12345".into(),
                    conversation: chat.into(),
                    topic_id: None,
                    agent_id: Some(gateway.agent_id.clone()),
                    home_target: None,
                },
            )
            .await
            .unwrap();
            state.turn_shutdown_started.store(false, Ordering::Release);
            crate::agent_questions::restore(state).await.unwrap();
            state.drain_sends().await;
            assert!(telegram.sent.lock().unwrap().is_empty(), "moved: {moved}");
        }
    }

    /// The chat answered a question of its conversation's, and the answer is
    /// in the queue.
    async fn answered_from_the_chat() -> (
        crate::question::fixture::Fixture,
        Arc<TelegramClient>,
        MockTelegramState,
    ) {
        let (gateway, client, telegram) = linked_questions().await;
        let state = &gateway.state;
        let turn = crate::question::fixture::running(&gateway, false)
            .await
            .turn_id;
        ask_in_telegram(state, turn, "Where next?".into()).await;
        state.drain_sends().await;
        state
            .storage
            .update_turn_state(turn, TurnState::Completed)
            .await
            .unwrap();
        state
            .occupy_session(gateway.session_id, Default::default())
            .await;
        let code = telegram.sent.lock().unwrap()[0]
            .text
            .split_whitespace()
            .find(|word| word.starts_with("#q"))
            .unwrap()
            .to_owned();
        say_in_chat(&telegram, &format!("{code} Bath"));
        Box::pin(poll_once(state, &client)).await.unwrap();
        let queued = state
            .storage
            .list_queued_turn_inputs(gateway.session_id)
            .await;
        assert_eq!(queued.unwrap().len(), 1);
        (gateway, client, telegram)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn word_that_the_asking_conversation_went_reaches_only_the_link_that_answered() {
        for change in ["none", "unlinked", "moved"] {
            let (gateway, _client, telegram) = answered_from_the_chat().await;
            let state = &gateway.state;
            let home = |chat: &str| DeliveryTarget::Channel {
                integration: ExternalChannelIntegration::Telegram,
                account: "12345".into(),
                conversation: chat.into(),
            };
            match change {
                "unlinked" => {
                    let gone = state
                        .storage
                        .delete_channel_link("telegram", "12345", "777")
                        .await;
                    assert!(gone.unwrap());
                }
                "moved" => {
                    crate::onboarding::create_channel_link(
                        state,
                        CreateChannelLinkRequest {
                            integration: "telegram".into(),
                            account: "12345".into(),
                            conversation: "777".into(),
                            topic_id: None,
                            agent_id: Some(gateway.agent_id.clone()),
                            home_target: Some(home("999")),
                        },
                    )
                    .await
                    .unwrap();
                }
                _ => {}
            }
            let before = telegram.sent.lock().unwrap().len();
            let deleted = state.storage.delete_session(gateway.session_id).await;
            assert!(deleted.unwrap());
            for _ in 0..2 {
                crate::channel_gateway::drain_channel_queue_checked(state)
                    .await
                    .unwrap();
            }
            {
                let sent = telegram.sent.lock().unwrap();
                let chats: Vec<_> = sent[before..].iter().map(|m| m.chat_id.as_str()).collect();
                let expected: &[&str] = if change == "none" { &["777"] } else { &[] };
                assert_eq!(chats, expected, "{change}");
            }
            assert!(
                state
                    .storage
                    .discarded_chat_inputs()
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_chat_that_answered_hears_that_swage_is_closing_before_it_closes() {
        for linked in [true, false] {
            let (gateway, _client, telegram) = answered_from_the_chat().await;
            let state = &gateway.state;
            if !linked {
                let gone = state
                    .storage
                    .delete_channel_link("telegram", "12345", "777")
                    .await;
                assert!(gone.unwrap());
            }
            let before = telegram.sent.lock().unwrap().len();
            state.turn_shutdown_started.store(true, Ordering::Release);
            crate::agent_questions::tests::shut_down_answer(&gateway).await;
            {
                let sent = telegram.sent.lock().unwrap();
                assert_eq!(sent.len() - before, usize::from(linked));
                assert!(sent[before..].iter().all(|m| m.chat_id == "777"));
            }
            let left = state.storage.pending_chat_deliveries().await.unwrap();
            assert!(left.is_empty(), "nothing is said again at the next start");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_question_stops_between_parts_and_before_another_chat() {
        use crate::agent_questions::tests::{change_destinations, scheduled_run};
        use swage_storage::agent_questions::{Change, Edit};
        for reason in ["unlink", "relink", "schedule", "withdraw", "stop"] {
            let (mut gateway, _, telegram) = linked_questions().await;
            let targets = ["777", "888"].map(|chat| DeliveryTarget::Channel {
                integration: ExternalChannelIntegration::Telegram,
                account: "12345".into(),
                conversation: chat.into(),
            });
            let policy = swage_storage::SessionPolicy::Continuation {
                session_id: gateway.session_id,
            };
            let (schedule, run) = scheduled_run(&mut gateway, policy, &targets).await;
            let turn = run.turn_id;
            let state = &gateway.state;
            state
                .storage
                .upsert_channel_link(swage_storage::NewChannelLink {
                    integration: "telegram".into(),
                    account: "12345".into(),
                    conversation: "888".into(),
                    topic_id: state.topic_store.general_scope().await.unwrap().id,
                    agent_id: gateway.agent_id.clone(),
                    session_id: Some(gateway.session_id),
                    home_target: None,
                })
                .await
                .unwrap();
            telegram.hold_receipt.store(true, Ordering::SeqCst);
            ask_in_telegram(state, turn, "Where next? ".repeat(900)).await;
            tokio::time::timeout(Duration::from_secs(5), telegram.polling.notified())
                .await
                .unwrap();
            match reason {
                "schedule" => {
                    change_destinations(&gateway, schedule, &[DeliveryTarget::LocalStorage]).await
                }
                "unlink" => {
                    for chat in ["777", "888"] {
                        assert!(
                            state
                                .storage
                                .delete_channel_link("telegram", "12345", chat)
                                .await
                                .unwrap()
                        );
                    }
                }
                "relink" => {
                    for chat in ["777", "888"] {
                        crate::onboarding::create_channel_link(
                            state,
                            CreateChannelLinkRequest {
                                integration: "telegram".into(),
                                account: "12345".into(),
                                conversation: chat.into(),
                                topic_id: None,
                                agent_id: Some(gateway.agent_id.clone()),
                                home_target: None,
                            },
                        )
                        .await
                        .unwrap();
                    }
                }
                "withdraw" => {
                    state
                        .storage
                        .change_agent_questions(Change::Edit {
                            turn,
                            hold: false,
                            minutes: None,
                            route: Default::default(),
                            edits: vec![Edit::Withdraw { number: 1 }],
                        })
                        .await
                        .unwrap()
                        .unwrap();
                }
                _ => {
                    state
                        .storage
                        .update_turn_state(turn, TurnState::Cancelled)
                        .await
                        .unwrap();
                }
            }
            telegram.resume.notify_one();
            state.drain_sends().await;
            let sent = telegram.sent.lock().unwrap().clone();
            assert_eq!(sent.len(), 1, "{reason}");
            assert_eq!(sent[0].chat_id, "777");
            assert_eq!(
                state.storage.list_delivery_records().await.unwrap()[0].status,
                "uncertain"
            );
        }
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
            &client.bot_id().unwrap(),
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
        let bot_id = client.bot_id().unwrap();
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
                    ..Default::default()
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
            .find_session_by_channel_origin("telegram", &client.bot_id().unwrap(), "777")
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
            .find_session_by_channel_origin("telegram", &client.bot_id().unwrap(), "777")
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
        let bot_id = client.current_bot(Wanted::Poll).await.unwrap().0;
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
            .find_session_by_channel_origin("telegram", &client.bot_id().unwrap(), "777")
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
    async fn a_fresh_telegram_message_starts_work_after_stop() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let (started, ready) = oneshot::channel();
        let (_hold, wait) = oneshot::channel();
        let (next, _) = oneshot::channel();
        let (release, go) = oneshot::channel();
        release.send(()).unwrap();
        let provider = GatedProvider::new(vec![
            (started, wait, "stopped reply"),
            (next, go, "fresh answer"),
        ]);
        let state = test_state(storage.clone(), provider, client.clone());
        Box::pin(link_chat(&state, &client, &telegram, 1, 777)).await;
        let session = storage
            .find_session_by_channel_origin("telegram", &client.bot_id().unwrap(), "777")
            .await
            .unwrap()
            .unwrap();
        telegram.push_update(2, 777, "First");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        ready.await.unwrap();
        crate::turn::cancel_turn(&state, session.id).await.unwrap();
        telegram
            .wait_for_reply(
                "777",
                "No answer came to your message. The agent was stopped before it finished.",
            )
            .await;

        telegram.push_update(3, 777, "Another question");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        telegram.wait_for_reply("777", "fresh answer").await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_waiting_telegram_message_tells_its_chat_and_retires_the_inbox_row() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(storage.clone(), MockProvider::new(vec![]), client.clone());
        Box::pin(link_chat(&state, &client, &telegram, 1, 777)).await;
        let session = storage
            .find_session_by_channel_origin("telegram", &client.bot_id().unwrap(), "777")
            .await
            .unwrap()
            .unwrap();
        state
            .occupy_session(session.id, CancellationToken::new())
            .await;
        telegram.push_update(2, 777, "Still waiting");
        Box::pin(poll_once(&state, &client)).await.unwrap();
        assert_eq!(
            state
                .storage
                .list_queued_turn_inputs(session.id)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(storage.delete_session(session.id).await.unwrap());
        state.vacate_session(session.id).await;
        assert!(
            storage
                .list_pending_channel_origins()
                .await
                .unwrap()
                .is_empty()
        );
        for _ in 0..2 {
            crate::channel_gateway::drain_channel_queue_checked(&state)
                .await
                .unwrap();
        }
        let notice = crate::channel_gateway::reply::Reply::conversation_deleted();
        assert_eq!(
            telegram
                .sent
                .lock()
                .unwrap()
                .iter()
                .filter(|sent| sent.chat_id == "777" && sent.text == notice.text)
                .count(),
            1
        );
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
            .find_session_by_channel_origin("telegram", &client.bot_id().unwrap(), "777")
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
                .get_channel_cursor("telegram", &client.bot_id().unwrap())
                .await
                .unwrap()
                .as_deref(),
            Some("3")
        );
        let session = restarted_storage
            .find_session_by_channel_origin("telegram", &client.bot_id().unwrap(), "777")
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
                .find_session_by_channel_origin("telegram", &client.bot_id().unwrap(), "999")
                .await
                .unwrap()
                .is_none()
        );
        assert!(telegram.sent.lock().unwrap().is_empty());
        assert_eq!(
            storage
                .get_channel_cursor("telegram", &client.bot_id().unwrap())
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
                .get_channel_cursor("telegram", &client.bot_id().unwrap())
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
        let token = client.token.token(Wanted::Poll).await.unwrap().value;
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
            token: TokenSource::Fixed(token.clone()),
            identity: Mutex::new(client.identity.lock().unwrap().clone()),
            problem: Mutex::default(),
            request_timeout: Duration::from_millis(50),
            link_drain: tokio::sync::Mutex::default(),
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
            .find_session_by_channel_origin("telegram", &client.bot_id().unwrap(), "777")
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

    #[tokio::test(flavor = "multi_thread")]
    async fn incomplete_or_unreadable_telegram_send_response_is_uncertain() {
        use std::sync::atomic::AtomicUsize;

        // Server that returns valid message_id on part 1 and omits message_id
        // on part 2, plus a mode that returns an unreadable 200 body.
        let calls = Arc::new(AtomicUsize::new(0));
        let mode = Arc::new(AtomicUsize::new(0)); // 0 = missing id on 2nd call, 1 = truncated body
        let calls_for_route = calls.clone();
        let mode_for_route = mode.clone();
        let app = Router::new()
            .route(
                "/bot{token}/getMe",
                post(|| async { Json(json!({ "ok": true, "result": { "id": 999 } })) }),
            )
            .route(
                "/bot{token}/sendMessage",
                post(move || {
                    let calls = calls_for_route.clone();
                    let mode = mode_for_route.clone();
                    async move {
                        let n = calls.fetch_add(1, Ordering::SeqCst);
                        if mode.load(Ordering::SeqCst) == 1 {
                            return (StatusCode::OK, "not-valid-json").into_response();
                        }
                        if n == 0 {
                            Json(json!({ "ok": true, "result": { "message_id": 42 } }))
                                .into_response()
                        } else {
                            Json(json!({ "ok": true, "result": {} })).into_response()
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let client = connect_mock_client(format!("http://{addr}")).await;

        // 1. Multipart message where part 1 gets message_id 42 and part 2 omits
        //    message_id must fail as unanswered (uncertain), never returning 42.
        let two_parts = "a".repeat(5000);
        let err = client
            .send_message("777", &two_parts)
            .await
            .expect_err("missing final message_id must not report delivered");
        assert!(err.unanswered, "expected unanswered=true, got {err}");
        assert_eq!(err.confirmed_parts, 1);

        // 2. HTTP 200 with unreadable body must fail as unanswered (uncertain).
        mode.store(1, Ordering::SeqCst);
        let err = client
            .send_message("777", "short question")
            .await
            .expect_err("unreadable 200 body must not report delivered");
        assert!(err.unanswered, "expected unanswered=true, got {err}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_mixed_batch_of_link_commands_and_messages_survives_restart_without_exposing_codes() {
        use swage_core::FinishReason;

        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("swage.db");
        let storage = Arc::new(SqliteStorage::open(&db_path).unwrap());
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url.clone()).await;
        let mut state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MultiRoundMockProvider::new(vec![
                vec![
                    StreamChunk::Delta {
                        content: "reply-after-restart".into(),
                    },
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::Stop),
                    },
                ],
                vec![
                    StreamChunk::Delta {
                        content: "reply-after-restart".into(),
                    },
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::Stop),
                    },
                ],
            ])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state.telegram = Some(client.clone());

        // Link chat 500 first so the mixed batch contains both an already-linked
        // chat and a brand-new link command followed immediately by a message.
        Box::pin(link_chat(&state, &client, &telegram, 1, 500)).await;
        telegram.sent.lock().unwrap().clear();

        let valid_code = issue_link_code(&state).await;
        let bad_code = "invalid-secret-code-8822";

        // Simulate shutdown immediately after the batch is acknowledged with
        // the poll cursor, before any link redemption or message drain runs.
        state
            .turn_shutdown_started
            .store(true, std::sync::atomic::Ordering::Release);
        telegram.push_update(10, 500, "from already linked");
        telegram.push_update(11, 777, &format!("/link {valid_code}"));
        telegram.push_update(12, 888, &format!("/link {bad_code}"));
        telegram.push_update(13, 777, "after linking in same batch");
        Box::pin(poll_once(&state, &client)).await.unwrap();

        assert_eq!(
            storage
                .get_channel_cursor("telegram", &client.bot_id().unwrap())
                .await
                .unwrap()
                .as_deref(),
            Some("13"),
            "cursor must advance atomically with messages and link commands"
        );
        assert_eq!(
            storage
                .list_pending_link_commands("telegram")
                .await
                .unwrap()
                .len(),
            2
        );
        assert!(telegram.sent.lock().unwrap().is_empty());

        // Check that neither link code is stored in plain text in pending
        // commands, inbound messages, delivery records, or audit events.
        async fn assert_no_codes_exposed(store: &SqliteStorage, valid_code: &str, bad_code: &str) {
            let pending = store.list_pending_link_commands("telegram").await.unwrap();
            let inbound = store.list_pending_channel_messages().await.unwrap();
            let deliveries = store.list_delivery_records().await.unwrap();
            let audits = store.list_audit_events().await.unwrap();
            let dump = format!("{pending:?} {inbound:?} {deliveries:?} {audits:?}");
            assert!(
                !dump.contains(valid_code) && !dump.contains(bad_code),
                "link codes must never appear in durable queues, deliveries, or audits: {dump}"
            );
        }
        assert_no_codes_exposed(&storage, &valid_code, bad_code).await;

        // Reopen the file-backed SQLite store as a restarted gateway.
        drop(state);
        drop(storage);
        let reopened = Arc::new(SqliteStorage::open(&db_path).unwrap());
        let client2 = connect_mock_client(base_url).await;
        let mut state2 = AppState::for_test(
            reopened.clone(),
            reopened.clone(),
            Arc::new(crate::test_support::MultiRoundMockProvider::new(vec![
                vec![
                    StreamChunk::Delta {
                        content: "reply-after-restart".into(),
                    },
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::Stop),
                    },
                ],
                vec![
                    StreamChunk::Delta {
                        content: "reply-after-restart".into(),
                    },
                    StreamChunk::Done {
                        finish_reason: Some(FinishReason::Stop),
                    },
                ],
            ])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state2.telegram = Some(client2.clone());

        assert_eq!(recover_interrupted_link_commands(&state2).await.unwrap(), 0);
        // Draining the channel queue processes pending link commands first, so
        // chat 777's message in the same batch finds its new link.
        crate::channel_gateway::drain_channel_queue_checked(&state2)
            .await
            .unwrap();
        // A subsequent poll resumes at offset 14 and never replays updates 10..=13.
        Box::pin(poll_once(&state2, &client2)).await.unwrap();
        assert_eq!(telegram.offsets.lock().unwrap().last(), Some(&Some(14)));

        // Wait for both chats' turns to deliver their answers.
        telegram.wait_for_reply("500", "reply-after-restart").await;
        telegram.wait_for_reply("777", "reply-after-restart").await;

        let sent = telegram.sent.lock().unwrap().clone();
        let count_for = |chat: &str, text: &str| {
            sent.iter()
                .filter(|msg| msg.chat_id == chat && msg.text == text)
                .count()
        };
        assert_eq!(count_for("777", "Telegram is linked to Swage."), 1);
        assert_eq!(
            count_for("888", "That link code is invalid or has expired."),
            1
        );
        assert_eq!(count_for("500", "reply-after-restart"), 1);
        assert_eq!(count_for("777", "reply-after-restart"), 1);
        assert_eq!(
            sent.len(),
            4,
            "no message or link reply may repeat: {sent:?}"
        );
        assert!(
            reopened
                .list_pending_link_commands("telegram")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            reopened
                .get_channel_link("telegram", &client2.bot_id().unwrap(), "777")
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            reopened
                .get_channel_link("telegram", &client2.bot_id().unwrap(), "888")
                .await
                .unwrap()
                .is_none()
        );
        assert_no_codes_exposed(&reopened, &valid_code, bad_code).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_after_redemption_or_during_link_reply_accounts_for_the_command_once() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("swage.db");
        let storage = Arc::new(SqliteStorage::open(&db_path).unwrap());
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url.clone()).await;
        let mut state = AppState::for_test(
            storage.clone(),
            storage.clone(),
            Arc::new(crate::test_support::MultiRoundMockProvider::new(vec![])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state.telegram = Some(client.clone());
        let bot_id = client.bot_id().unwrap();

        // Case A: crash after redeeming the code (outcome='linked', code gone)
        // before sending the Telegram confirmation.
        let code_a = issue_link_code(&state).await;
        let (_, inserted_a) = storage
            .ingest_channel_inbound_with_link_commands(
                Vec::new(),
                vec![NewPendingChannelLinkCommand {
                    integration: "telegram".into(),
                    account: bot_id.clone(),
                    conversation: "701".into(),
                    external_id: "20".into(),
                    code_digest: link_code_digest(&code_a),
                }],
                "telegram",
                &bot_id,
                "20",
            )
            .await
            .unwrap();
        assert_eq!(inserted_a, 1);
        let cmd_a = storage
            .list_pending_link_commands("telegram")
            .await
            .unwrap()
            .pop()
            .unwrap();
        assert_eq!(
            decide_pending_link_command(&state, &cmd_a).await.unwrap(),
            PendingLinkCommandOutcome::Linked
        );
        // The code is already consumed, and digest is cleared.
        let after_redeem = storage
            .list_pending_link_commands("telegram")
            .await
            .unwrap();
        assert_eq!(after_redeem.len(), 1);
        assert_eq!(
            after_redeem[0].outcome,
            Some(PendingLinkCommandOutcome::Linked)
        );
        assert!(after_redeem[0].code_digest.is_none());
        assert!(!after_redeem[0].sending);

        // Case B: crash while sending the reply (sending=true).
        let code_b = issue_link_code(&state).await;
        storage
            .ingest_channel_inbound_with_link_commands(
                Vec::new(),
                vec![NewPendingChannelLinkCommand {
                    integration: "telegram".into(),
                    account: bot_id.clone(),
                    conversation: "702".into(),
                    external_id: "21".into(),
                    code_digest: link_code_digest(&code_b),
                }],
                "telegram",
                &bot_id,
                "21",
            )
            .await
            .unwrap();
        let cmd_b = storage
            .list_pending_link_commands("telegram")
            .await
            .unwrap()
            .into_iter()
            .find(|cmd| cmd.conversation == "702")
            .unwrap();
        assert_eq!(
            decide_pending_link_command(&state, &cmd_b).await.unwrap(),
            PendingLinkCommandOutcome::Linked
        );
        assert!(storage.begin_pending_link_reply(cmd_b.id).await.unwrap());

        // Reopen store to simulate restart.
        drop(state);
        drop(storage);
        let reopened = Arc::new(SqliteStorage::open(&db_path).unwrap());
        let client2 = connect_mock_client(base_url).await;
        let mut state2 = AppState::for_test(
            reopened.clone(),
            reopened.clone(),
            Arc::new(crate::test_support::MultiRoundMockProvider::new(vec![])),
            Default::default(),
            crate::tool::ToolDispatcher::allow_all(vec![]),
            None,
        );
        state2.telegram = Some(client2);

        assert_eq!(
            recover_interrupted_link_commands(&state2).await.unwrap(),
            1,
            "in-flight reply from prior process must be accounted as uncertain"
        );
        drain_pending_link_commands(&state2).await;

        let sent = telegram.sent.lock().unwrap().clone();
        assert_eq!(
            sent.len(),
            1,
            "only unsent confirmation 701 should send: {sent:?}"
        );
        assert_eq!(sent[0].chat_id, "701");
        assert_eq!(sent[0].text, "Telegram is linked to Swage.");
        assert!(
            reopened
                .list_pending_link_commands("telegram")
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            reopened
                .list_audit_events()
                .await
                .unwrap()
                .iter()
                .any(|event| event.event_kind == "link_reply_uncertain"
                    && event.metadata["chat_id"] == "702")
        );
        assert!(
            reopened
                .list_audit_events()
                .await
                .unwrap()
                .iter()
                .any(|event| event.event_kind == "link_reply_sent"
                    && event.metadata["chat_id"] == "701")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_periodic_drain_cannot_discard_a_message_behind_an_undecided_link_command() {
        let (base_url, telegram) = start_mock_telegram().await;
        let client = connect_mock_client(base_url).await;
        let storage = Arc::new(SqliteStorage::in_memory().unwrap());
        let state = test_state(
            storage.clone(),
            MockProvider::new(vec![MockProvider::text_round("after link")]),
            client.clone(),
        );
        let code = issue_link_code(&state).await;
        let bot_id = client.bot_id().unwrap();

        // Commit a mixed batch (/link + message) atomically, simulating
        // ingestion committing right after a periodic drain saw no pending
        // link commands and right before it reads pending messages.
        let (msgs, cmds) = storage
            .ingest_channel_inbound_with_link_commands(
                vec![swage_storage::NewChannelInboundMessage {
                    integration: "telegram".into(),
                    account: bot_id.clone(),
                    conversation: "777".into(),
                    external_id: "101".into(),
                    sender: "777".into(),
                    content: "hello right after link".into(),
                    sent_at: None,
                    external_message_id: Some(101),
                    reply_to_message_id: None,
                    reply_to_agent_question: false,
                    reply_to_question_code: None,
                }],
                vec![NewPendingChannelLinkCommand {
                    integration: "telegram".into(),
                    account: bot_id.clone(),
                    conversation: "777".into(),
                    external_id: "100".into(),
                    code_digest: link_code_digest(&code),
                }],
                "telegram",
                &bot_id,
                "101",
            )
            .await
            .unwrap();
        assert_eq!((msgs, cmds), (1, 1));

        // Simulate a periodic drain running without having drained the link
        // command yet (e.g. its telegram link check already returned empty).
        let mut racing_state = state.clone();
        racing_state.telegram = None;
        crate::channel_gateway::drain_channel_queue_checked(&racing_state)
            .await
            .unwrap();

        // The message must still be pending (never discarded as unlinked).
        assert!(
            storage
                .list_pending_channel_messages()
                .await
                .unwrap()
                .is_empty(),
            "message behind undecided link command stays hidden from message drains"
        );
        assert!(
            storage
                .get_channel_link("telegram", &bot_id, "777")
                .await
                .unwrap()
                .is_none()
        );

        // Once the link command drains, the held-back message routes to the
        // new link and receives its reply.
        crate::channel_gateway::drain_channel_queue_checked(&state)
            .await
            .unwrap();
        telegram.wait_for_reply("777", "after link").await;
        let sent = telegram.sent.lock().unwrap().clone();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].text, "Telegram is linked to Swage.");
        assert_eq!(sent[1].text, "after link");
    }
}
