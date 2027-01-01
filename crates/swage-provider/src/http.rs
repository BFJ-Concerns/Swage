use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::header::HeaderMap;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use swage_core::{ProviderAttemptDestination, ProviderError, StreamChunk};
use swage_outbound_tls::PeerTrust;
use swage_protocol::plugin::provider_call::ProviderCallPurpose;

use crate::call_wrapper::{
    CallStopped, CallWrapper, ConnectionWatch, WrappedReply, stopped_in, watching_redirects,
};
use crate::provider::spawn_stream_forwarder;

/// The longest a provider client that streams waits between one read of a
/// reply and the next ([`provider_read_bound`]).
pub(crate) const READ_IDLE_LIMIT: Duration = Duration::from_secs(300);

/// `builder` with the bound a provider client that streams sets between one
/// read of a reply and the next.
pub(crate) fn provider_read_bound(
    builder: reqwest::ClientBuilder,
    stream: bool,
) -> reqwest::ClientBuilder {
    if stream {
        builder.read_timeout(READ_IDLE_LIMIT)
    } else {
        builder
    }
}

/// Reqwest drops Authorization on a change of origin, but keeps custom
/// authentication headers, including Anthropic's and Google's API keys.
pub(crate) fn key_redirects(custom_key: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        if custom_key
            && attempt
                .previous()
                .first()
                .is_some_and(|original| original.origin() != attempt.url().origin())
        {
            return attempt.stop();
        }
        reqwest::redirect::Policy::default().redirect(attempt)
    })
}

/// Make the client `configure` describes for `provider_id`'s requests to
/// `address`, following redirects as `follows` decides where no wrapper
/// stands around them ([`under_wrapper`]), or the error a turn reports when
/// this machine cannot make it — no certificate store to verify an HTTPS
/// provider with, for instance.
pub(crate) fn build_provider_client(
    provider_id: &str,
    address: &str,
    wrapper: Option<&Arc<dyn CallWrapper>>,
    configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
    follows: impl Fn() -> reqwest::redirect::Policy,
) -> Result<reqwest::Client, ProviderError> {
    build_client_for(address, |builder| {
        under_wrapper(wrapper, configure(builder), follows())
    })
    .map_err(|message| ProviderError::ClientUnavailable {
        provider: provider_id.to_owned(),
        message,
    })
}

/// `builder` for a client that sends provider calls, `wrapper` standing
/// around them where one is placed, following redirects as `follows`
/// decides; the client's redirect policy is set here and nowhere else. Its
/// connections and the redirects its endpoints answer with are watched
/// ([`ConnectionWatch`]), so a call is taken for sent exactly when it
/// reached an endpoint. A client under a wrapper builds its requests and
/// sends none of them: each leaves on a connection the transport opened for
/// it and told the wrapper of (`call_wrapper::connection`), which follows
/// no redirect, since a redirect would carry the request on to a peer the
/// wrapper was never asked about. The redirect comes back as the reply
/// instead, which the wrapper reads like any other.
pub fn under_wrapper(
    wrapper: Option<&Arc<dyn CallWrapper>>,
    builder: reqwest::ClientBuilder,
    follows: reqwest::redirect::Policy,
) -> reqwest::ClientBuilder {
    let follows = match wrapper {
        Some(_) => reqwest::redirect::Policy::none(),
        None => follows,
    };
    builder
        // An endpoint URL may itself contain credentials.
        .referer(false)
        .connector_layer(ConnectionWatch)
        .redirect(watching_redirects(follows))
}

/// Make the client `configure` describes for requests to `address`, or say
/// in words why this machine cannot.
///
/// `configure` is handed a builder whose TLS is Swage's own
/// (`swage_outbound_tls::http_client_builder`) and sets everything else.
/// The peer is verified against the machine's certificate store. Where this
/// machine cannot load one, a plain-HTTP address is still served, by a client
/// that trusts no certificate and so fails any HTTPS address a redirect
/// leads it to; an HTTPS address is refused with the reason the store could
/// not be loaded.
pub fn build_client_for(
    address: &str,
    configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, String> {
    let made = |trust: &PeerTrust| {
        let builder =
            swage_outbound_tls::http_client_builder(trust).map_err(|error| error_chain(&error))?;
        configure(builder)
            .build()
            .map_err(|error| error_chain(&error))
    };
    made(&PeerTrust::machine_store()).or_else(|error| {
        let plain_http =
            reqwest::Url::parse(address.trim()).is_ok_and(|url| url.scheme() == "http");
        if plain_http && let Ok(client) = made(&PeerTrust::no_certificate()) {
            return Ok(client);
        }
        Err(error)
    })
}

/// Whether `error` is an endpoint's refusal of the request itself, which the
/// same request would meet again. Streaming can retry timeouts and conflicts
/// before any output.
pub(crate) fn rejects_the_request(error: &ProviderError) -> bool {
    matches!(
        error,
        ProviderError::HttpError {
            status: 400..=499,
            ..
        }
    ) && !matches!(
        error,
        ProviderError::HttpError {
            status: 408 | 409 | 429,
            ..
        }
    )
}

/// Keep known causes through the stream. A free-form stream error
/// carries no status, whatever the endpoint wrote in its message.
pub(crate) fn failure_chunk(error: ProviderError) -> StreamChunk {
    let message = error.to_string();
    match error {
        ProviderError::Auth { .. }
        | ProviderError::KeyUnavailable { .. }
        | ProviderError::KeyRefusedBefore { .. }
        | ProviderError::NotConnected(_)
        | ProviderError::AfterRedirect(_) => StreamChunk::ProviderFailure(error),
        _ if rejects_the_request(&error) => StreamChunk::ProviderFailure(error),
        ProviderError::ClientUnavailable { .. } => {
            StreamChunk::ProviderClientUnavailable { message }
        }
        ProviderError::CallStopped { sent, .. } => {
            StreamChunk::ProviderCallStopped { message, sent }
        }
        ProviderError::Redirect { .. } => StreamChunk::ProviderRedirected { message },
        _ => StreamChunk::Error { message },
    }
}

const FAILURE_DRAIN_LIMIT: Duration = Duration::from_secs(2);
const FAILURE_BODY_LIMIT: usize = 64 * 1024;

/// Read enough of a failure body to describe it, within a bound wrapped or
/// not, with any key the provider's configured `address` carries masked.
/// A wrapper reading the reply may stop the call within that bound.
pub async fn failure_text(
    response: reqwest::Response,
    address: &str,
) -> Result<String, CallStopped> {
    let (body, error) = read_failure_body(response).await;
    match error.as_ref().and_then(stopped_in) {
        Some(stopped) => Err(stopped),
        None => Ok(crate::call_wrapper::mask_address_credentials(
            &body, address,
        )),
    }
}

/// A reply body that could not be read: stopped by what stands around the
/// call, or `describe`d from an error naming its URL with any key the
/// configured `address` carries masked.
pub fn body_read_failure(
    error: reqwest::Error,
    address: &str,
    describe: impl FnOnce(String) -> ProviderError,
) -> ProviderError {
    stopped_in(&error).map_or_else(
        || describe(crate::call_wrapper::address_masked(error, address).to_string()),
        Into::into,
    )
}

/// A successful reply's JSON body, with any key the configured `address`
/// carries masked before it is parsed, so that an endpoint echoing its own
/// address hands no key on. `describe` names a body that could not be read
/// or parsed.
pub async fn reply_json<R: DeserializeOwned>(
    response: reqwest::Response,
    address: &str,
    describe: impl Fn(String) -> ProviderError,
) -> Result<R, ProviderError> {
    let body = response
        .bytes()
        .await
        .map_err(|error| body_read_failure(error, address, &describe))?;
    let text =
        crate::call_wrapper::mask_address_credentials(&String::from_utf8_lossy(&body), address);
    serde_json::from_str(&text).map_err(|error| describe(error.to_string()))
}

/// Some endpoints return a protocol error in a successful HTTP reply,
/// including for non-streamed completions and token counts.
pub(crate) async fn completion_json<R: DeserializeOwned>(
    response: reqwest::Response,
    address: &str,
    provider: &str,
) -> Result<R, ProviderError> {
    let reply: Value = reply_json(response, address, ProviderError::InvalidResponse).await?;
    check_reply_key(&reply, provider)?;
    let reply = unwrap_error_list(reply);
    // An error envelope may have none of the fields a successful reply
    // needs. Where the adapter can read it, let it keep any usage as well.
    let too_long = reply_error(&reply).is_some_and(crate::context_length::refused);
    if too_long && reply.get("error").is_none() {
        return Err(ProviderError::InvalidResponse(
            crate::context_length::FULL_CONTEXT.into(),
        ));
    }
    serde_json::from_value(reply).map_err(|error| {
        ProviderError::InvalidResponse(if too_long {
            crate::context_length::FULL_CONTEXT.into()
        } else {
            error.to_string()
        })
    })
}

pub(crate) fn check_reply_key(reply: &Value, provider: &str) -> Result<(), ProviderError> {
    match reply_error(reply).and_then(|error| credential_error(provider, error)) {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Preserve an unexplained permission denial for the caller who knows
/// whether the account has ever answered. Never echo an error's contents.
fn credential_error(provider: &str, error: &Value) -> Option<ProviderError> {
    if identifies_key_failure(error) {
        Some(ProviderError::Auth {
            model: None,
            provider: provider.to_owned(),
        })
    } else if unexplained_permission_denial(error) {
        Some(ProviderError::HttpError {
            status: 403,
            body: String::new(),
        })
    } else {
        None
    }
}

fn unexplained_permission_denial(error: &Value) -> bool {
    let forbidden = |value: &Value| value.as_u64() == Some(403) || value.as_str() == Some("403");
    (error["status"] == "PERMISSION_DENIED"
        || forbidden(&error["code"])
        || forbidden(&error["status"]))
        && bare_denial(error)
}

/// A 403 that gives no reason for refusing this particular request.
pub fn unexplained_forbidden(body: &str) -> bool {
    serde_json::from_str::<Value>(body.trim())
        .map_or_else(|_| bare_words(body), |value| bare_denial(&value))
}

fn bare_denial(value: &Value) -> bool {
    match value {
        Value::String(text) => bare_words(text),
        Value::Array(items) => items.iter().all(bare_denial),
        Value::Object(fields) => fields.values().all(bare_denial),
        _ => true,
    }
}

fn bare_words(text: &str) -> bool {
    text.split(|c: char| !c.is_alphanumeric()).all(|word| {
        matches!(
            word.to_ascii_lowercase().as_str(),
            "" | "403"
                | "http"
                | "error"
                | "status"
                | "forbidden"
                | "access"
                | "permission"
                | "denied"
        )
    })
}

pub(crate) async fn read_failure_body(
    mut response: reqwest::Response,
) -> (String, Option<reqwest::Error>) {
    let wrapped = response.extensions().get::<WrappedReply>().cloned();
    let reads_reply = wrapped.as_ref().is_some_and(WrappedReply::reads_reply);
    let mut body = Vec::new();
    let error = {
        let read = async {
            while let Some(chunk) = response.chunk().await? {
                let remaining = FAILURE_BODY_LIMIT - body.len();
                body.extend_from_slice(&chunk[..remaining.min(chunk.len())]);
                if !reads_reply && body.len() == FAILURE_BODY_LIMIT {
                    if let Some(wrapped) = &wrapped {
                        wrapped.mark_finished();
                    }
                    break;
                }
            }
            Ok::<_, reqwest::Error>(())
        };
        tokio::pin!(read);
        match tokio::time::timeout(FAILURE_DRAIN_LIMIT, &mut read).await {
            Ok(result) => result.err(),
            Err(_) => match &wrapped {
                Some(wrapped) if reads_reply => {
                    wrapped.close();
                    tokio::time::timeout(CLOSING_LIMIT, read)
                        .await
                        .ok()
                        .and_then(Result::err)
                }
                Some(wrapped) => {
                    wrapped.mark_finished();
                    None
                }
                None => None,
            },
        }
    };
    (String::from_utf8_lossy(&body).into_owned(), error)
}

/// `error` with each cause behind it, which is where reqwest keeps the
/// reason a client could not be made.
fn error_chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

// ---------------------------------------------------------------------------
// SseEvent
// ---------------------------------------------------------------------------

/// A parsed Server-Sent Event.
#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    pub event_type: Option<String>,
    pub data: String,
}

/// Give every adapter the same error envelope, including for an error
/// sent without SSE framing.
fn json_error_event(text: &str) -> Option<SseEvent> {
    let reply = unwrap_error_list(serde_json::from_str(text).ok()?);
    let error = reply_error(&reply)?;
    Some(SseEvent {
        event_type: Some("error".into()),
        data: if reply.get("error").is_some() {
            reply.to_string()
        } else {
            serde_json::json!({"error":error}).to_string()
        },
    })
}

impl SseEvent {
    fn normalise_error(self) -> Self {
        json_error_event(&self.data).unwrap_or(self)
    }

    /// Some servers omit the event line and send its type in the JSON alone.
    pub(crate) fn with_payload_type(mut self) -> Self {
        if self
            .event_type
            .as_deref()
            .is_none_or(|kind| kind.is_empty() || kind == "message")
        {
            self.event_type = serde_json::from_str::<serde_json::Value>(&self.data)
                .ok()
                .and_then(|payload| {
                    payload["type"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| payload["error"].is_object().then(|| "error".to_owned()))
                });
        }
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamResponseMetadata {
    pub status: u16,
    pub request_id: Option<String>,
    pub(crate) wrapped: Option<WrappedReply>,
}

/// Where a request to `path` under `base_url` goes, as an adapter states it
/// for an attempt's record: the URL the client requests, which joins the base
/// URL and the path as written, without any credentials it carries or the
/// fragment, which is never sent, and with any key the base URL carries
/// masked (`call_wrapper::address_credentials`). The rest of a query is part
/// of the destination and stays. An address that does not read as a URL has
/// no destination to state, since nothing says what it holds.
pub(crate) fn request_destination(
    base_url: &str,
    path: &str,
) -> Option<ProviderAttemptDestination> {
    destination_at(&format!("{base_url}{path}"), base_url)
}

/// [`request_destination`] for a request sent to `url`, built from the
/// configured `address` by the adapter's own rule.
pub(crate) fn destination_at(url: &str, address: &str) -> Option<ProviderAttemptDestination> {
    let mut url = url::Url::parse(url).ok()?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);
    Some(ProviderAttemptDestination {
        url: crate::call_wrapper::mask_address_credentials(url.as_str(), address),
    })
}

// ---------------------------------------------------------------------------
// HttpClient
// ---------------------------------------------------------------------------

/// Thin wrapper around `reqwest::Client` for LLM API calls. Every request
/// it makes goes through [`crate::call_wrapper::send`].
pub struct HttpClient {
    client: reqwest::Client,
    base_url: String,
    default_headers: HeaderMap,
    provider_id: String,
    wrapper: Option<Arc<dyn CallWrapper>>,
}

impl HttpClient {
    /// Build a client for the provider with its base URL and default headers,
    /// or say why this machine cannot make one. `wrapper` is what stands
    /// around the provider's calls (`ProviderConfig::call_wrapper`); it is
    /// asked for by name so that no adapter can leave it out.
    pub fn new(
        provider_id: &str,
        base_url: String,
        default_headers: HeaderMap,
        stream: bool,
        wrapper: Option<Arc<dyn CallWrapper>>,
    ) -> Result<Self, ProviderError> {
        let client = build_provider_client(
            provider_id,
            &base_url,
            wrapper.as_ref(),
            |builder| provider_read_bound(builder, stream),
            || key_redirects(default_headers.contains_key("x-api-key")),
        )?;

        Ok(Self {
            client,
            base_url,
            default_headers,
            provider_id: provider_id.to_owned(),
            wrapper,
        })
    }

    fn api_key(&self) -> Option<&str> {
        self.default_headers
            .get("x-api-key")
            .and_then(|value| value.to_str().ok())
            .or_else(|| {
                self.default_headers
                    .get(reqwest::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.strip_prefix("Bearer "))
            })
    }

    /// POST JSON body to `path` and deserialise the response. `sent` is
    /// told that the request left, as `call_wrapper::send_observed` tells it.
    pub async fn post_json<T, R>(
        &self,
        purpose: ProviderCallPurpose,
        path: &str,
        body: &T,
        sent: impl crate::call_wrapper::Departing,
    ) -> Result<R, ProviderError>
    where
        T: Serialize,
        R: DeserializeOwned,
    {
        let url = format!("{}{}", self.base_url, path);

        let response = crate::call_wrapper::send_observed(
            purpose,
            self.wrapper.as_ref(),
            &self.provider_id,
            &self.base_url,
            self.client
                .post(&url)
                .headers(self.default_headers.clone())
                .json(body),
            sent,
        )
        .await?;

        let status = response.status().as_u16();

        if !response.status().is_success() {
            let body_text = failure_text(response, &self.base_url).await?;
            return Err(map_keyed_http_error(
                &self.provider_id,
                status,
                body_text,
                None,
                self.api_key(),
            ));
        }

        completion_json(response, &self.base_url, &self.provider_id).await
    }

    /// POST JSON body to `path` and return a stream of parsed SSE events.
    ///
    /// `extra_headers` are merged with the client's defaults for this request.
    /// `sent` is told that the request left, as `call_wrapper::send_observed`
    /// tells it.
    pub async fn post_stream(
        &self,
        purpose: ProviderCallPurpose,
        path: &str,
        body: &impl Serialize,
        extra_headers: HeaderMap,
        sent: impl crate::call_wrapper::Departing,
    ) -> Result<
        (
            StreamResponseMetadata,
            impl Stream<Item = Result<SseEvent, ProviderError>>,
        ),
        ProviderError,
    > {
        let url = format!("{}{}", self.base_url, path);

        let mut headers = self.default_headers.clone();
        headers.extend(extra_headers);
        let response = crate::call_wrapper::send_observed(
            purpose,
            self.wrapper.as_ref(),
            &self.provider_id,
            &self.base_url,
            self.client.post(&url).headers(headers).json(body),
            sent,
        )
        .await?;

        let status = response.status().as_u16();

        if !response.status().is_success() {
            // Try to parse Retry-After before consuming the body.
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            let body_text = failure_text(response, &self.base_url).await?;
            return Err(map_keyed_http_error(
                &self.provider_id,
                status,
                body_text,
                retry_after,
                self.api_key(),
            ));
        }

        let request_id = reply_request_id(&response, &self.base_url);
        let wrapped = wrapped_reply(&response);
        let reads_reply = reply_is_wrapped(&response);
        Ok((
            StreamResponseMetadata {
                status,
                request_id,
                wrapped,
            },
            sse_stream_from_bytes(response.bytes_stream(), reads_reply, &self.base_url),
        ))
    }
}

/// The id the endpoint gave `response` in its `request-id` or
/// `x-request-id` header, with any key in `address` it repeats masked as the
/// reply's body is.
pub(crate) fn reply_request_id(response: &reqwest::Response, address: &str) -> Option<String> {
    let headers = response.headers();
    headers
        .get("request-id")
        .or_else(|| headers.get("x-request-id"))
        .and_then(|value| value.to_str().ok())
        .map(|id| crate::call_wrapper::mask_address_credentials(id, address))
}

// ---------------------------------------------------------------------------
// SSE stream adapter
// ---------------------------------------------------------------------------

/// The data of the event that ends an LLM event stream.
pub(crate) const END_OF_EVENTS: &str = "[DONE]";

/// Convert a raw byte stream into a stream of parsed SSE events.
///
/// Frame events before decoding UTF-8, since network chunks can end anywhere.
/// The [`END_OF_EVENTS`] event is passed on as the last event; after it, an
/// stream ends unless a reply-reading wrapper must finish and report any error
/// that keeps the body from its end, a wrapper's stop among them.
///
/// Any key the configured `address` carries is masked in each event's data,
/// so that an endpoint echoing its address — in an error event, say — hands
/// no key on to what reads the events.
pub(crate) fn sse_stream_from_bytes(
    byte_stream: impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
    reads_reply: bool,
    address: &str,
) -> impl Stream<Item = Result<SseEvent, ProviderError>> + Send + 'static {
    let credentials = crate::call_wrapper::address_secrets(address);
    let address = address.to_owned();
    spawn_stream_forwarder(move |tx| async move {
        let mut buffer = Vec::new();
        let mut line_start = 0;
        tokio::pin!(byte_stream);

        while let Some(chunk) = byte_stream.next().await {
            let bytes = match chunk {
                Err(e) => {
                    let _ = tx.send(Err(body_read_failure(
                        e,
                        &address,
                        ProviderError::StreamError,
                    )));
                    return;
                }
                Ok(b) => b,
            };

            for segment in bytes.split_inclusive(|byte| *byte == b'\n') {
                buffer.extend_from_slice(segment);
                if !segment.ends_with(b"\n") {
                    continue;
                }
                if !matches!(&buffer[line_start..], b"\n" | b"\r\n") {
                    line_start = buffer.len();
                    continue;
                }

                let block = match std::str::from_utf8(&buffer[..line_start]) {
                    Ok(block) => block,
                    Err(error) => {
                        let _ = tx.send(Err(ProviderError::StreamError(format!(
                            "invalid UTF-8 in stream: {error}"
                        ))));
                        if reads_reply {
                            read_bytes_to_end(&mut byte_stream, &tx, &address).await;
                        }
                        return;
                    }
                };
                let event = parse_sse_block(block).map(|event| {
                    let mut event = event.normalise_error();
                    event.data = crate::call_wrapper::mask_text(&event.data, &credentials);
                    event.event_type = event
                        .event_type
                        .map(|name| crate::call_wrapper::mask_text(&name, &credentials));
                    event
                });
                buffer.clear();
                line_start = 0;
                if let Some(event) = event {
                    // [DONE] is the standard LLM stream termination sentinel.
                    // Nothing after it is passed on. A wrapped reply's bytes
                    // are still read to their end, so that what stands
                    // around the call reads the whole reply.
                    if event.data == END_OF_EVENTS {
                        if tx.send(Ok(event)).is_err() {
                            return;
                        }
                        if reads_reply {
                            read_bytes_to_end(&mut byte_stream, &tx, &address).await;
                        }
                        return;
                    }
                    if tx.send(Ok(event)).is_err() {
                        return; // Receiver dropped — stop processing.
                    }
                }
            }
        }
        // A server may answer a streaming request with an ordinary JSON
        // error instead of SSE. Only dispatch a complete error at EOF.
        if let Ok(text) = std::str::from_utf8(&buffer)
            && let Some(mut event) = json_error_event(text)
        {
            event.data = crate::call_wrapper::mask_text(&event.data, &credentials);
            let _ = tx.send(Ok(event));
        }
    })
}

/// Read what is left of a reply's bytes once its events are over, passing
/// on any error that prevented the body from reaching its end.
async fn read_bytes_to_end(
    bytes: &mut (impl Stream<Item = Result<Bytes, reqwest::Error>> + Unpin),
    tx: &tokio::sync::mpsc::UnboundedSender<Result<SseEvent, ProviderError>>,
    address: &str,
) {
    while let Some(chunk) = bytes.next().await {
        if let Err(error) = chunk {
            let _ = tx.send(Err(body_read_failure(
                error,
                address,
                ProviderError::StreamError,
            )));
            return;
        }
    }
}

/// Whether there is a reader that needs the rest of this reply.
pub fn reply_is_wrapped(response: &reqwest::Response) -> bool {
    response
        .extensions()
        .get::<WrappedReply>()
        .is_some_and(WrappedReply::reads_reply)
}

/// The reader standing around this reply, as whoever settles the reply
/// holds it ([`end_reply`]); none for a reply no reader reads.
pub(crate) fn wrapped_reply(response: &reqwest::Response) -> Option<WrappedReply> {
    response.extensions().get::<WrappedReply>().cloned()
}

/// Settle a reply whose provider has given its last word as `terminal`.
///
/// An unwrapped reply settles at once. A wrapped one is read on so that its
/// wrappers read the rest and may stop the call at the body's end: up to
/// [`WRAPPED_END_LIMIT`] after a completed reply and [`FAILURE_DRAIN_LIMIT`]
/// after a known failure. When that bound passes the reply is closed: no
/// more of the provider's bytes are read, and a part a wrapper is already
/// deciding on is given up to [`CLOSING_LIMIT`] more, so that a stop it
/// decided in time is not lost to the time its record takes. Only a
/// wrapper's stop takes the place of `terminal`, wherever in the rest it
/// comes; a read that fails or runs out of time leaves the provider's word
/// as it was, so a reply the endpoint finished is never sent again for what
/// followed it.
///
/// `account` is what the adapter has left to tell of the reply. Where the
/// reply failed after calls of it were sent, those still waiting lose their
/// place before that is told and before the rest is read. A failure before
/// any call has no queue to close, and may still be retried.
pub(crate) async fn end_reply(
    tx: &tokio::sync::mpsc::UnboundedSender<StreamChunk>,
    events: impl Stream<Item = Result<SseEvent, ProviderError>> + Unpin,
    account: Option<StreamChunk>,
    terminal: StreamChunk,
    wrapped: Option<&WrappedReply>,
    sent_tool_calls: bool,
) {
    ReadOn::default()
        .end(tx, events, account, terminal, wrapped, sent_tool_calls)
        .await;
}

/// [`end_reply`] for an adapter that read on past its provider's last word
/// and set `deadline` there: the rest is read no later than it, so reading
/// on never stretches the bound.
async fn settle_reply(
    events: impl Stream<Item = Result<SseEvent, ProviderError>> + Unpin,
    terminal: StreamChunk,
    wrapped: Option<&WrappedReply>,
    deadline: Option<tokio::time::Instant>,
) -> StreamChunk {
    let limit = match (&terminal, wrapped) {
        (StreamChunk::Done { .. }, Some(wrapped)) if wrapped.reads_reply() => {
            Some((WRAPPED_END_LIMIT, wrapped))
        }
        (
            StreamChunk::Error { .. }
            | StreamChunk::ProviderFailure(_)
            | StreamChunk::ProviderAnomaly { .. },
            Some(wrapped),
        ) if wrapped.reads_reply() => Some((FAILURE_DRAIN_LIMIT, wrapped)),
        (_, Some(wrapped)) => {
            wrapped.mark_finished();
            None
        }
        _ => None,
    };
    match limit {
        Some((limit, wrapped)) => {
            let bound = tokio::time::Instant::now() + limit;
            let bound = deadline.map_or(bound, |deadline| deadline.min(bound));
            let reading = stop_before_end(events);
            tokio::pin!(reading);
            let stopped = match tokio::time::timeout_at(bound, &mut reading).await {
                Ok(stopped) => stopped,
                Err(_) => {
                    wrapped.close();
                    tokio::time::timeout(CLOSING_LIMIT, reading)
                        .await
                        .ok()
                        .flatten()
                }
            };
            stopped.map_or(terminal, failure_chunk)
        }
        None => terminal,
    }
}

/// How long a wrapped reply closed at its bound is still read for a part a
/// wrapper was already deciding on, and recording, when the bound passed.
pub(crate) const CLOSING_LIMIT: Duration = Duration::from_secs(2);

/// The read of a stream that goes on past its provider's last word, for an
/// adapter whose provider can say more after it — usage, and on Chat
/// Completions the finished choice's late reasoning. Until the last word is
/// [`heard`](Self::heard) the stream is read as it comes; from it, no later
/// than [`WRAPPED_END_LIMIT`] after, so that reading on never holds a reply
/// open longer than a wrapped reply's end is read.
#[derive(Default)]
pub(crate) struct ReadOn {
    settles_by: Option<tokio::time::Instant>,
}

impl ReadOn {
    /// The stream's next item; `None` at its end, or once the bound set at
    /// the last word has passed.
    pub(crate) async fn next<S: Stream + Unpin>(&mut self, events: &mut S) -> Option<S::Item> {
        match self.settles_by {
            None => events.next().await,
            // A part a wrapper is deciding on stays in the stream when the
            // bound passes, for `end` to read on as the reply closes.
            Some(deadline) => tokio::time::timeout_at(deadline, events.next())
                .await
                .unwrap_or(None),
        }
    }

    /// The provider has given its last word; the first time sets the bound.
    pub(crate) fn heard(&mut self) {
        self.settles_by
            .get_or_insert_with(|| tokio::time::Instant::now() + WRAPPED_END_LIMIT);
    }

    pub(crate) fn has_heard(&self) -> bool {
        self.settles_by.is_some()
    }

    /// Settle the reply on `terminal` as [`end_reply`] does, reading
    /// what remains of `events` no later than the bound set at the last
    /// word. Where that bound has already passed, a wrapped reply is closed
    /// at once and a stop a wrapper was already deciding on is still read
    /// for [`CLOSING_LIMIT`].
    pub(crate) async fn settle(
        self,
        events: impl Stream<Item = Result<SseEvent, ProviderError>> + Unpin,
        terminal: StreamChunk,
        wrapped: Option<&WrappedReply>,
    ) -> StreamChunk {
        settle_reply(events, terminal, wrapped, self.settles_by).await
    }

    pub(crate) async fn end(
        self,
        tx: &tokio::sync::mpsc::UnboundedSender<StreamChunk>,
        events: impl Stream<Item = Result<SseEvent, ProviderError>> + Unpin,
        account: Option<StreamChunk>,
        terminal: StreamChunk,
        wrapped: Option<&WrappedReply>,
        sent_tool_calls: bool,
    ) {
        if sent_tool_calls && terminal.fails_reply() {
            let _ = tx.send(StreamChunk::ToolCallsClosed);
        }
        if let Some(account) = account {
            let _ = tx.send(account);
        }
        let _ = tx.send(self.settle(events, terminal, wrapped).await);
    }
}

/// How long a wrapped reply is read on after the provider's final event,
/// for its wrappers to reach the body's end.
pub(crate) const WRAPPED_END_LIMIT: Duration = Duration::from_secs(10);

/// The wrapper's stop in what is left of a reply, read to its end past any
/// other error.
async fn stop_before_end(
    mut events: impl Stream<Item = Result<SseEvent, ProviderError>> + Unpin,
) -> Option<ProviderError> {
    while let Some(event) = events.next().await {
        if let Err(stopped @ ProviderError::CallStopped { .. }) = event {
            return Some(stopped);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// SSE block parser
// ---------------------------------------------------------------------------

/// Parse a single SSE block (the text between two `\n\n` boundaries) into an
/// `SseEvent`. Returns `None` for blocks that carry no data (e.g. only comments).
pub(crate) fn parse_sse_block(block: &str) -> Option<SseEvent> {
    let mut event_type: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();

    for line in block.lines() {
        if line.starts_with(':') {
            // Comment — ignore per SSE spec.
            continue;
        }

        if let Some(val) = line.strip_prefix("event:") {
            event_type = Some(val.trim_start_matches(' ').to_owned());
        } else if let Some(val) = line.strip_prefix("data:") {
            // Leading single space is stripped per spec; additional spaces are kept.
            let content = val.strip_prefix(' ').unwrap_or(val);
            data_lines.push(content.to_owned());
        }
    }

    if data_lines.is_empty() {
        return json_error_event(block);
    }

    Some(SseEvent {
        event_type,
        data: data_lines.join("\n"),
    })
}

// ---------------------------------------------------------------------------
// HTTP error mapping
// ---------------------------------------------------------------------------

/// Some endpoints report request validation failures as server errors.
/// Recover only the upstream body formatted by `map_keyed_http_error` below,
/// leaving transport failures and the default retry policy alone.
pub(crate) fn server_error_body(error: &ProviderError) -> Option<&str> {
    match error {
        ProviderError::Network { provider, message } if provider == "upstream" => {
            let (status, body) = message.split_once(": ")?;
            matches!(status, "HTTP 500" | "HTTP 502" | "HTTP 503" | "HTTP 504").then_some(body)
        }
        _ => None,
    }
}

/// Google's OpenAI-compatible endpoint can wrap a single error in a list.
/// A successful listing can itself be a list, so only unwrap an error.
fn unwrap_error_list(mut reply: Value) -> Value {
    if reply.is_array() && reply_error(&reply).is_some() {
        return reply[0].take();
    }
    reply
}

/// The protocol error in a reply, including a bare authentication error.
pub fn reply_error(reply: &Value) -> Option<&Value> {
    let reply = match reply.as_array().map(Vec::as_slice) {
        Some([one]) => one,
        Some(_) => return None,
        None => reply,
    };
    reply
        .get("error")
        .filter(|error| !error.is_null())
        .or_else(|| {
            let bare_error = reply["type"] == "error"
                || crate::context_length::has_length_code(reply)
                || matches!(
                    reply["status"].as_str(),
                    Some("INVALID_ARGUMENT" | "PERMISSION_DENIED")
                )
                || unexplained_permission_denial(reply)
                || identifies_key_failure(reply);
            bare_error.then_some(reply)
        })
}

/// The provider refused the credential itself. A feature refusal or quota
/// error can mention the key without invalidating it.
pub fn identifies_key_failure(error: &Value) -> bool {
    let identifier = |value: &Value| {
        value.as_u64() == Some(401)
            || matches!(
                value.as_str(),
                Some(
                    "401"
                        | "invalid_api_key"
                        | "authentication_error"
                        | "UNAUTHENTICATED"
                        | "API_KEY_INVALID"
                        | "API_KEY_EXPIRED"
                        | "API_KEY_SERVICE_BLOCKED"
                        | "API_KEY_HTTP_REFERRER_BLOCKED"
                        | "API_KEY_IP_ADDRESS_BLOCKED"
                        | "API_KEY_ANDROID_APP_BLOCKED"
                        | "API_KEY_IOS_APP_BLOCKED"
                )
            )
    };
    // Google sometimes omits ErrorInfo. Match the diagnostic it gives
    // instead, never a mention of a key in a feature's explanation.
    let invalid_argument = error["status"] == "INVALID_ARGUMENT"
        && error["message"].as_str().is_some_and(|message| {
            let first = message.split('.').next().unwrap_or_default().trim();
            [
                "API key not valid",
                "API key is invalid",
                "Invalid API key",
                "Please pass a valid API key",
                "API key expired",
            ]
            .iter()
            .any(|diagnostic| first.eq_ignore_ascii_case(diagnostic))
        });
    invalid_argument
        || identifier(&error["code"])
        || identifier(&error["type"])
        || identifier(&error["status"])
        || error["details"]
            .as_array()
            .is_some_and(|details| details.iter().any(|detail| identifier(&detail["reason"])))
}

/// The failure in a stream's error event. Never repeat an authentication
/// error's body, which may include the key itself.
pub(crate) fn stream_failure(
    provider: &str,
    error: &Value,
    fallback: impl FnOnce() -> String,
) -> StreamChunk {
    if let Some(error) = credential_error(provider, error) {
        StreamChunk::ProviderFailure(error)
    } else {
        StreamChunk::Error {
            message: crate::context_length::with_reason(error, fallback()),
        }
    }
}

/// Whether an endpoint's failure reply refuses the key it was sent. A 403
/// alone does not: it may reject a particular feature, such as reasoning
/// summaries, or keep the model listing from a key that may run models.
pub fn key_refused(status: u16, body: &str) -> bool {
    status == 401
        || serde_json::from_str::<Value>(body)
            .is_ok_and(|reply| reply_error(&reply).is_some_and(identifies_key_failure))
}

#[cfg(test)]
pub(crate) fn map_http_error(
    provider: &str,
    status: u16,
    body: String,
    retry_after: Option<u64>,
) -> ProviderError {
    map_keyed_http_error(provider, status, body, retry_after, None)
}

/// Map an HTTP error status code to the appropriate `ProviderError` variant.
///
/// Server errors (500, 502, 503, 504) are classified as `Network` — transient
/// and retriable. This is critical for the reliability stack: retry, circuit
/// breaker, and failover decorators all key off `is_retriable()`.
pub(crate) fn map_keyed_http_error(
    provider_id: &str,
    status: u16,
    body: String,
    retry_after: Option<u64>,
    key: Option<&str>,
) -> ProviderError {
    // A short credential can itself be part of an error identifier
    // such as `invalid_api_key`. Classify before masking it.
    if key_refused(status, &body) {
        return ProviderError::Auth {
            model: None,
            provider: provider_id.to_owned(),
        };
    }
    let body = match key {
        Some(_) => crate::provider::without_key(&body, key),
        None => body,
    };
    match status {
        // Rate limiting and upstream overload have different causes.
        429 => ProviderError::RateLimited {
            provider: provider_id.to_owned(),
            // Convert seconds (u64) to Duration; None stays None.
            retry_after: retry_after.map(Duration::from_secs),
        },
        529 => ProviderError::Overloaded {
            provider: provider_id.to_owned(),
            message: body,
            retry_after: retry_after.map(Duration::from_secs),
        },
        // Server errors are transient — the upstream may recover on retry.
        500 | 502 | 503 | 504 => ProviderError::Network {
            provider: "upstream".to_string(),
            message: format!("HTTP {status}: {body}"),
        },
        _ => ProviderError::HttpError { status, body },
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::task::{Context, Poll};

    use super::*;

    /// A client this machine cannot make is an error naming the provider and
    /// the cause, which a turn reports, never a panic.
    #[test]
    fn a_client_that_cannot_be_made_is_an_error_naming_the_cause() {
        let error = build_provider_client(
            "example",
            "http://127.0.0.1:1",
            None,
            |builder| builder.user_agent("not\na header"),
            reqwest::redirect::Policy::default,
        )
        .expect_err("an invalid header cannot make a client");
        let ProviderError::ClientUnavailable { provider, message } = &error else {
            panic!("unexpected error {error:?}");
        };
        assert_eq!(provider, "example");
        assert!(!message.is_empty());
        assert!(
            error
                .to_string()
                .contains("could not make the HTTP client for provider example")
        );
        assert!(!error.is_retriable());
    }

    #[test]
    fn a_request_destination_is_the_url_requested_without_its_credentials() {
        let url = |base_url, path| request_destination(base_url, path).map(|d| d.url);
        // Joined as the client joins them: a path that lands inside a base
        // URL's query is where the request goes, so it is what is stated.
        assert_eq!(
            url(
                "http://127.0.0.1:19341/v1?deployment=red",
                "/chat/completions"
            )
            .as_deref(),
            Some("http://127.0.0.1:19341/v1?deployment=red/chat/completions")
        );
        assert_eq!(
            url("https://user:hunter2@proxy.example/v1", "/responses#notes").as_deref(),
            Some("https://proxy.example/v1/responses")
        );
        assert_eq!(url("proxy.example/v1", "/responses"), None);
    }

    struct PendingByteStream {
        dropped: Arc<AtomicBool>,
    }

    impl Stream for PendingByteStream {
        type Item = Result<Bytes, reqwest::Error>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            Poll::Pending
        }
    }

    impl Drop for PendingByteStream {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    // --- SSE parsing ---

    #[test]
    fn parse_single_event() {
        let block = "data: hello world";
        let event = parse_sse_block(block).expect("should parse");
        assert_eq!(event.data, "hello world");
        assert!(event.event_type.is_none());
    }

    #[test]
    fn parse_event_with_type() {
        let block = "event: message\ndata: {\"text\":\"hi\"}";
        let event = parse_sse_block(block).expect("should parse");
        assert_eq!(event.event_type.as_deref(), Some("message"));
        assert_eq!(event.data, "{\"text\":\"hi\"}");
    }

    #[test]
    fn parse_multi_line_data() {
        // Multiple data: lines are concatenated with \n per SSE spec.
        let block = "data: line one\ndata: line two\ndata: line three";
        let event = parse_sse_block(block).expect("should parse");
        assert_eq!(event.data, "line one\nline two\nline three");
    }

    #[test]
    fn parse_ignores_comments() {
        let block = ": this is a comment\ndata: actual data\n: another comment";
        let event = parse_sse_block(block).expect("should parse");
        assert_eq!(event.data, "actual data");
    }

    #[test]
    fn parse_comment_only_block_returns_none() {
        let block = ": just a comment\n: another comment";
        assert!(parse_sse_block(block).is_none());
    }

    #[test]
    fn parse_empty_block_returns_none() {
        assert!(parse_sse_block("").is_none());
        assert!(parse_sse_block("   ").is_none());
    }

    #[test]
    fn parse_done_sentinel() {
        let block = "data: [DONE]";
        let event = parse_sse_block(block).expect("should parse");
        assert_eq!(event.data, "[DONE]");
    }

    #[test]
    fn parse_strips_single_leading_topic_from_data() {
        // SSE spec: "data: value" → "value" (one leading space stripped).
        let block = "data: value with leading space";
        let event = parse_sse_block(block).expect("should parse");
        assert_eq!(event.data, "value with leading space");
    }

    #[test]
    fn parse_multiple_events_from_raw_text() {
        // Simulate splitting a raw SSE response on \n\n.
        let raw = "data: first\n\ndata: second\n\n: comment\n\ndata: third\n\n";
        let events: Vec<SseEvent> = raw.split("\n\n").filter_map(parse_sse_block).collect();

        assert_eq!(events.len(), 3);
        assert_eq!(events[0].data, "first");
        assert_eq!(events[1].data, "second");
        assert_eq!(events[2].data, "third");
    }

    #[tokio::test]
    async fn dropping_sse_stream_drops_pending_byte_stream() {
        let dropped = Arc::new(AtomicBool::new(false));

        {
            let stream = sse_stream_from_bytes(
                PendingByteStream {
                    dropped: Arc::clone(&dropped),
                },
                false,
                "",
            );
            tokio::pin!(stream);
            assert!(futures::poll!(stream.next()).is_pending());
            tokio::task::yield_now().await;
            assert!(!dropped.load(Ordering::SeqCst));
        }

        tokio::time::timeout(Duration::from_millis(100), async {
            while !dropped.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("dropping the SSE stream must cancel its pending byte stream");
    }

    #[tokio::test(start_paused = true)]
    async fn done_sentinel_finishes_an_unwrapped_stream_with_an_open_body() {
        for wrapped in [false, true] {
            let body =
                futures::stream::iter([Ok(Bytes::from_static(b"data: reply\n\ndata: [DONE]\n\n"))])
                    .chain(futures::stream::pending());
            let stream = sse_stream_from_bytes(body, wrapped, "");
            tokio::pin!(stream);
            assert_eq!(stream.next().await.unwrap().unwrap().data, "reply");
            assert_eq!(stream.next().await.unwrap().unwrap().data, END_OF_EVENTS);
            let next = tokio::time::timeout(Duration::from_secs(1), stream.next()).await;
            if wrapped {
                assert!(next.is_err());
            } else {
                assert!(next.unwrap().is_none());
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_terminal_event_finishes_an_unwrapped_reply_with_an_open_body() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        tokio::time::timeout(
            Duration::from_secs(1),
            end_reply(
                &tx,
                futures::stream::pending(),
                None,
                StreamChunk::Done {
                    finish_reason: None,
                },
                None,
                false,
            ),
        )
        .await
        .expect("the terminal event settles the reply");
        assert!(matches!(rx.try_recv(), Ok(StreamChunk::Done { .. })));
    }

    #[tokio::test]
    async fn stream_keeps_utf8_split_inside_a_character() {
        let chunks = [
            Ok(Bytes::from_static(b"data: caf\xc3")),
            Ok(Bytes::from_static(b"\xa9\n\n")),
        ];
        let events: Vec<_> = sse_stream_from_bytes(futures::stream::iter(chunks), false, "")
            .collect()
            .await;
        assert_eq!(events.into_iter().next().unwrap().unwrap().data, "café");
    }

    #[tokio::test]
    async fn stream_dispatches_crlf_frames_even_when_the_delimiter_is_split() {
        let chunks = [
            Ok(Bytes::from_static(b"data: first\r\n\r")),
            Ok(Bytes::from_static(b"\ndata: second\r\n\r\n")),
        ];
        let events: Vec<_> = sse_stream_from_bytes(futures::stream::iter(chunks), false, "")
            .map(|event| event.unwrap().data)
            .collect()
            .await;
        assert_eq!(events, ["first", "second"]);
    }

    #[tokio::test]
    async fn silent_stream_returns_a_provider_error() {
        use std::io::{BufRead, BufReader, Write};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (release, hold) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut socket);
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
            }
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
            let _ = hold.recv();
        });
        let client = HttpClient::new(
            "test",
            format!("http://{address}"),
            HeaderMap::new(),
            true,
            None,
        )
        .unwrap();
        let body = serde_json::json!({});
        let (_, stream) = client
            .post_stream(
                ProviderCallPurpose::Round,
                "/",
                &body,
                HeaderMap::new(),
                |_| {},
            )
            .await
            .unwrap();
        tokio::time::pause();
        tokio::pin!(stream);
        let result = tokio::time::timeout(Duration::from_secs(310), stream.next()).await;
        release.send(()).unwrap();
        server.join().unwrap();
        assert!(
            matches!(result, Ok(Some(Err(ProviderError::StreamError(_))))),
            "{result:?}"
        );
    }

    fn done() -> StreamChunk {
        StreamChunk::Done {
            finish_reason: None,
        }
    }

    fn stop() -> ProviderError {
        ProviderError::CallStopped {
            provider: "hosted".into(),
            reason: "The reply was not sealed.".into(),
            sent: true,
            address_refused: false,
        }
    }

    async fn settled(
        events: Vec<Result<SseEvent, ProviderError>>,
        terminal: StreamChunk,
    ) -> StreamChunk {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        end_reply(
            &tx,
            futures::stream::iter(events),
            None,
            terminal,
            Some(&WrappedReply::default()),
            false,
        )
        .await;
        rx.try_recv().expect("settled")
    }

    /// A reply the endpoint finished is not undone by a failure to read
    /// what followed its last event, so nothing sends it again.
    #[tokio::test]
    async fn a_finished_reply_stays_finished_through_a_later_read_failure() {
        let terminal = settled(
            vec![Err(ProviderError::StreamError("connection reset".into()))],
            done(),
        )
        .await;
        assert!(matches!(terminal, StreamChunk::Done { .. }), "{terminal:?}");
    }

    /// A wrapper's stop at the reply's end is seen past an error read
    /// before it, after a finished reply and after a known failure alike.
    #[tokio::test]
    async fn a_stop_at_the_end_is_seen_through_an_earlier_read_error() {
        for terminal in [
            done(),
            StreamChunk::Error {
                message: "response.failed".into(),
            },
        ] {
            let settled = settled(
                vec![
                    Err(ProviderError::StreamError("invalid UTF-8 in stream".into())),
                    Err(stop()),
                ],
                terminal,
            )
            .await;
            assert!(
                matches!(settled, StreamChunk::ProviderCallStopped { sent: true, .. }),
                "{settled:?}"
            );
        }
    }

    /// A stop a wrapper was still deciding, and recording, on a part it read
    /// before the bound passed ends the call, though it reaches the reply
    /// after the bound; one still undecided once the reply has been closed
    /// for `CLOSING_LIMIT` leaves the provider's word.
    #[tokio::test(start_paused = true)]
    async fn a_stop_being_decided_as_the_bound_passes_ends_the_call() {
        for (deciding_for, stopped) in [
            (WRAPPED_END_LIMIT + CLOSING_LIMIT / 2, true),
            (WRAPPED_END_LIMIT + CLOSING_LIMIT * 2, false),
        ] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let deciding = Box::pin(futures::stream::once(async move {
                tokio::time::sleep(deciding_for).await;
                Err(stop())
            }));
            let wrapped = WrappedReply::default();
            end_reply(&tx, deciding, None, done(), Some(&wrapped), false).await;
            assert!(wrapped.is_closed());
            let settled = rx.try_recv().unwrap();
            assert_eq!(
                matches!(settled, StreamChunk::ProviderCallStopped { .. }),
                stopped,
                "{deciding_for:?}: {settled:?}"
            );
        }
    }

    /// A reply read on past its last word whose bound passes while a
    /// wrapper is still deciding on a part is closed, and the stop the
    /// wrapper decides within [`CLOSING_LIMIT`] ends the call.
    #[tokio::test(start_paused = true)]
    async fn a_stop_being_decided_as_the_read_on_bound_passes_ends_the_call() {
        for (deciding_for, stopped) in [
            (WRAPPED_END_LIMIT + CLOSING_LIMIT / 2, true),
            (WRAPPED_END_LIMIT + CLOSING_LIMIT * 2, false),
        ] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let mut deciding = Box::pin(futures::stream::once(async move {
                tokio::time::sleep(deciding_for).await;
                Err(stop())
            }));
            let mut read_on = ReadOn::default();
            read_on.heard();
            assert!(
                read_on.next(&mut deciding).await.is_none(),
                "the bound passed"
            );
            let wrapped = WrappedReply::default();
            read_on
                .end(&tx, deciding, None, done(), Some(&wrapped), false)
                .await;
            assert!(wrapped.is_closed());
            let settled = rx.try_recv().unwrap();
            assert_eq!(
                matches!(settled, StreamChunk::ProviderCallStopped { .. }),
                stopped,
                "{deciding_for:?}: {settled:?}"
            );
        }
    }

    /// The rest of a finished wrapped reply is read within a bound: a body
    /// left open settles the reply as finished when the bound runs out.
    #[tokio::test(start_paused = true)]
    async fn a_finished_wrapped_reply_is_read_on_within_a_bound() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let started = tokio::time::Instant::now();
        let wrapped = WrappedReply::default();
        end_reply(
            &tx,
            futures::stream::pending(),
            None,
            done(),
            Some(&wrapped),
            false,
        )
        .await;
        assert_eq!(started.elapsed(), WRAPPED_END_LIMIT + CLOSING_LIMIT);
        assert!(wrapped.is_closed());
        assert!(matches!(rx.try_recv(), Ok(StreamChunk::Done { .. })));
    }

    #[tokio::test(start_paused = true)]
    async fn settling_a_known_failure_does_not_wait_for_unending_events() {
        for wrapped in [false, true] {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let started = tokio::time::Instant::now();
            end_reply(
                &tx,
                futures::stream::pending(),
                None,
                StreamChunk::Error {
                    message: "already failed".into(),
                },
                wrapped.then(WrappedReply::default).as_ref(),
                false,
            )
            .await;
            assert_eq!(
                started.elapsed(),
                if wrapped {
                    FAILURE_DRAIN_LIMIT + CLOSING_LIMIT
                } else {
                    Duration::ZERO
                }
            );
            assert!(
                matches!(rx.try_recv(), Ok(StreamChunk::Error { message }) if message == "already failed")
            );
        }
    }

    #[tokio::test]
    async fn key_refusal_is_independent_of_the_error_envelope() {
        use crate::openai::OpenAiProvider;
        use crate::test_support::{empty_completion_request, serve_http_once};
        use crate::{LlmProvider, ProviderConfig};

        let invalid = r#"[{"error":{"code":400,"status":"INVALID_ARGUMENT","message":"Please pass a valid API key"}}]"#;
        let feature = r#"{"error":{"status":"INVALID_ARGUMENT","message":"This API key cannot use summaries"}}"#;
        for (status, body, refused) in [
            ("400 Bad Request", feature, false),
            ("200 OK", feature, false),
            ("400 Bad Request", invalid, true),
            ("200 OK", invalid, true),
            (
                "200 OK",
                r#"{"error":{"status":"INVALID_ARGUMENT","message":"API key not valid. Please pass a valid API key."}}"#,
                true,
            ),
            (
                "403 Forbidden",
                r#"{"error":{"code":"invalid_api_key"}}"#,
                true,
            ),
            (
                "500 Internal Server Error",
                r#"{"error":{"code":"invalid_api_key"}}"#,
                true,
            ),
        ] {
            for stream in [false, true] {
                let server = serve_http_once(status, "application/json", body.to_owned());
                let provider = OpenAiProvider::from_config(ProviderConfig::new(
                    "key",
                    "model",
                    server.base_url(),
                ));
                if stream {
                    let chunks: Vec<_> =
                        provider.stream(empty_completion_request()).collect().await;
                    let last = chunks.last().unwrap();
                    assert!(
                        matches!(
                            last,
                            StreamChunk::ProviderFailure(_) | StreamChunk::Error { .. }
                        ),
                        "{chunks:?}"
                    );
                    assert_eq!(
                        matches!(
                            last,
                            StreamChunk::ProviderFailure(ProviderError::Auth { .. })
                        ),
                        refused,
                        "{status} {body} {chunks:?}"
                    );
                } else {
                    let error = provider
                        .complete(empty_completion_request())
                        .await
                        .unwrap_err();
                    assert_eq!(
                        matches!(error, ProviderError::Auth { .. }),
                        refused,
                        "{status} {body} {error}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn key_refusal_in_google_error_frames_reaches_the_stream_caller() {
        use crate::google::GoogleProvider;
        use crate::test_support::{empty_completion_request, serve_sse_once};
        use crate::{LlmProvider, ProviderConfig};

        for frame in [
            r#"data: {"error":{"status":"INVALID_ARGUMENT","message":"Please pass a valid API key"}}"#,
            r#"data: [{"error":{"details":[{"reason":"API_KEY_INVALID"}]}}]"#,
            "event: error\ndata: {\"code\":401}",
            r#"data: {"status":"UNAUTHENTICATED"}"#,
        ] {
            let server = serve_sse_once(format!("{frame}\n\n"));
            let provider = GoogleProvider::from_config(ProviderConfig::new(
                "test-key",
                "model",
                server.base_url(),
            ));
            let chunks: Vec<_> = provider.stream(empty_completion_request()).collect().await;
            assert!(
                matches!(
                    chunks.last(),
                    Some(StreamChunk::ProviderFailure(ProviderError::Auth { .. }))
                ),
                "{frame} {chunks:?}"
            );
        }
    }

    /// The gateway knows whether this key has answered before. Give it
    /// the same unexplained denial as an HTTP 403 in either reply form.
    #[tokio::test]
    async fn a_bare_google_denial_reaches_the_caller_as_forbidden() {
        use crate::google::GoogleProvider;
        use crate::test_support::{empty_completion_request, serve_http_once, serve_sse_once};
        use crate::{LlmProvider, ProviderConfig};

        for denied in [
            r#"{"status":"PERMISSION_DENIED"}"#,
            r#"{"code":403}"#,
            r#"{"code":"403"}"#,
            r#"{"error":{"code":403,"message":"Forbidden"}}"#,
            r#"[{"error":{"code":"403"}}]"#,
        ] {
            let server = serve_sse_once(format!("data: {denied}\n\n"));
            let provider =
                |url| GoogleProvider::from_config(ProviderConfig::new("test-key", "model", url));
            let chunks: Vec<_> = provider(server.base_url())
                .stream(empty_completion_request())
                .collect()
                .await;
            assert!(
                matches!(
                    chunks.last(),
                    Some(StreamChunk::ProviderFailure(ProviderError::HttpError {
                        status: 403,
                        ..
                    }))
                ),
                "{chunks:?}"
            );
            let server = serve_http_once("200 OK", "application/json", denied.into());
            let failure = provider(server.base_url())
                .complete(empty_completion_request())
                .await
                .unwrap_err();
            assert!(
                matches!(failure, ProviderError::HttpError { status: 403, .. }),
                "{failure}"
            );
        }
    }

    // --- HTTP error mapping ---

    #[test]
    fn map_401_to_auth_error() {
        let err = map_http_error("test-provider", 401, "Unauthorized".into(), None);
        assert!(
            matches!(&err, ProviderError::Auth { provider, .. } if provider == "test-provider"),
            "the error names the configured provider, not the response body: {err}"
        );
    }

    #[test]
    fn map_429_to_rate_limited_with_retry_after() {
        let err = map_http_error("test-provider", 429, "Too Many Requests".into(), Some(30));
        assert!(matches!(
            err,
            ProviderError::RateLimited {
                provider,
                retry_after: Some(hint),
            } if provider == "test-provider" && hint == Duration::from_secs(30)
        ));
    }

    #[test]
    fn map_429_to_rate_limited_without_retry_after() {
        let err = map_http_error("test-provider", 429, "rate limited".into(), None);
        assert!(matches!(
            err,
            ProviderError::RateLimited {
                retry_after: None,
                ..
            }
        ));
    }

    #[test]
    fn map_529_to_overload() {
        // Exhausted overload must retain its category and explanation.
        let err = map_http_error("test-provider", 529, "overloaded".into(), None);
        assert!(
            matches!(&err, ProviderError::Overloaded { provider, message, .. }
                if provider == "test-provider" && message == "overloaded"),
            "overload must keep its own category: {err}"
        );
        assert!(err.is_retriable());
    }

    // --- 5xx → Network (transient, retriable) ---

    #[test]
    fn map_500_to_network_error() {
        let err = map_http_error("test-provider", 500, "Internal Server Error".into(), None);
        assert!(matches!(err, ProviderError::Network { .. }));
        assert!(err.is_retriable(), "500 must be retriable");
    }

    #[test]
    fn map_502_to_network_error() {
        let err = map_http_error("test-provider", 502, "Bad Gateway".into(), None);
        assert!(matches!(err, ProviderError::Network { .. }));
        assert!(err.is_retriable(), "502 must be retriable");
    }

    #[test]
    fn map_503_to_network_error() {
        let err = map_http_error("test-provider", 503, "Service Unavailable".into(), None);
        assert!(matches!(err, ProviderError::Network { .. }));
        assert!(err.is_retriable(), "503 must be retriable");
    }

    #[test]
    fn map_504_to_network_error() {
        let err = map_http_error("test-provider", 504, "Gateway Timeout".into(), None);
        assert!(matches!(err, ProviderError::Network { .. }));
        assert!(err.is_retriable(), "504 must be retriable");
    }

    // --- Non-5xx errors remain as HttpError ---

    #[test]
    fn map_422_to_http_error() {
        let err = map_http_error("test-provider", 422, "Unprocessable Entity".into(), None);
        assert!(matches!(err, ProviderError::HttpError { status: 422, .. }));
    }
}

#[cfg(test)]
mod redirect_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    async fn reply(listener: TcpListener, response: String) -> (bool, bool) {
        let (socket, _) = listener.accept().await.unwrap();
        let mut reader = BufReader::new(socket);
        let mut key = false;
        let mut address = false;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                break;
            }
            key |= line.to_ascii_lowercase().starts_with("x-api-key:");
            address |= line.to_ascii_lowercase().starts_with("referer:");
        }
        reader
            .get_mut()
            .write_all(response.as_bytes())
            .await
            .unwrap();
        (key, address)
    }

    #[tokio::test]
    async fn a_redirect_keeps_the_key_at_the_original_origin() {
        redirected(true).await;
    }

    #[tokio::test]
    async fn a_redirect_keeps_the_request_address_at_the_original_origin() {
        redirected(false).await;
    }

    async fn redirected(with_key: bool) {
        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let next = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/?key=fixture", first.local_addr().unwrap());
        let location = format!("http://{}/next", next.local_addr().unwrap());
        let start = tokio::spawn(reply(
            first,
            format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n"
            ),
        ));
        let end = tokio::spawn(reply(
            next,
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n".into(),
        ));
        let mut headers = HeaderMap::new();
        if with_key {
            headers.insert("x-api-key", "fixture".parse().unwrap());
        }
        let client = HttpClient::new("fixture", address.clone(), headers, false, None).unwrap();
        let result = client
            .client
            .post(address)
            .headers(client.default_headers)
            .send()
            .await
            .unwrap();
        assert_eq!(start.await.unwrap(), (with_key, false));
        if result.status().is_redirection() {
            end.abort();
        } else {
            assert_eq!(end.await.unwrap(), (false, false));
        }
    }
}
