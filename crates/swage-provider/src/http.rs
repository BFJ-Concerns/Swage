use bytes::Bytes;
use futures::{Stream, StreamExt};
use reqwest::header::HeaderMap;
use serde::{Serialize, de::DeserializeOwned};
use std::time::Duration;
use swage_core::{ProviderAttemptDestination, ProviderError};

use crate::provider::spawn_stream_forwarder;

// ---------------------------------------------------------------------------
// SseEvent
// ---------------------------------------------------------------------------

/// A parsed Server-Sent Event.
#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    pub event_type: Option<String>,
    pub data: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamResponseMetadata {
    pub status: u16,
    pub request_id: Option<String>,
}

/// Where a request to `path` under `base_url` goes, as a request record
/// shows it: the URL the client requests, which joins the base URL and the
/// path as written and reads the result as a URL, without any credentials
/// it carries or the fragment, which is never sent. A query is part of the
/// destination and stays; registered secret values in it are masked with
/// the rest of the request record. A URL that does not parse is left out
/// rather than recorded as written, since nothing says what it holds.
pub(crate) fn recorded_endpoint(base_url: &str, path: &str) -> String {
    let Ok(mut url) = url::Url::parse(&format!("{base_url}{path}")) else {
        return path.to_owned();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);
    url.into()
}

/// Where a request to `path` under `base_url` goes, as an adapter states it
/// for an attempt's record: the URL the client requests, which joins the base
/// URL and the path as written, without any credentials it carries or the
/// fragment, which is never sent. A query is part of the destination and
/// stays. An address that does not read as a URL has no destination to
/// state, since nothing says what it holds.
pub(crate) fn request_destination(
    base_url: &str,
    path: &str,
) -> Option<ProviderAttemptDestination> {
    let mut url = url::Url::parse(&format!("{base_url}{path}")).ok()?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_fragment(None);
    Some(ProviderAttemptDestination { url: url.into() })
}

// ---------------------------------------------------------------------------
// HttpClient
// ---------------------------------------------------------------------------

/// Thin wrapper around `reqwest::Client` for LLM API calls.
pub struct HttpClient {
    client: reqwest::Client,
    base_url: String,
    provider_id: String,
}

impl HttpClient {
    /// Build a client for the provider with its base URL and default headers.
    pub fn new(provider_id: &str, base_url: String, default_headers: HeaderMap) -> Self {
        let client = reqwest::Client::builder()
            .default_headers(default_headers)
            .build()
            .expect("failed to build reqwest client");

        Self {
            client,
            base_url,
            provider_id: provider_id.to_owned(),
        }
    }

    /// POST JSON body to `path` and deserialise the response.
    pub async fn post_json<T, R>(&self, path: &str, body: &T) -> Result<R, ProviderError>
    where
        T: Serialize,
        R: DeserializeOwned,
    {
        let url = format!("{}{}", self.base_url, path);

        let response = self
            .client
            .post(&url)
            .json(body)
            .send()
            .await
            .map_err(|e| ProviderError::StreamError(e.to_string()))?;

        let status = response.status().as_u16();

        if !response.status().is_success() {
            let body_text = response.text().await.unwrap_or_default();
            return Err(map_http_error(&self.provider_id, status, body_text, None));
        }

        response
            .json::<R>()
            .await
            .map_err(|e| ProviderError::InvalidResponse(e.to_string()))
    }

    /// POST JSON body to `path` and return a stream of parsed SSE events.
    ///
    /// `extra_headers` are merged with the client's defaults for this request.
    pub async fn post_stream(
        &self,
        path: &str,
        body: &impl Serialize,
        extra_headers: HeaderMap,
    ) -> Result<
        (
            StreamResponseMetadata,
            impl Stream<Item = Result<SseEvent, ProviderError>>,
        ),
        ProviderError,
    > {
        let url = format!("{}{}", self.base_url, path);

        let response = self
            .client
            .post(&url)
            .headers(extra_headers)
            .json(body)
            .send()
            .await
            .map_err(|e| ProviderError::StreamError(e.to_string()))?;

        let status = response.status().as_u16();

        if !response.status().is_success() {
            // Try to parse Retry-After before consuming the body.
            let retry_after = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            let body_text = response.text().await.unwrap_or_default();
            return Err(map_http_error(
                &self.provider_id,
                status,
                body_text,
                retry_after,
            ));
        }

        let request_id = response
            .headers()
            .get("request-id")
            .or_else(|| response.headers().get("x-request-id"))
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        Ok((
            StreamResponseMetadata { status, request_id },
            sse_stream_from_bytes(response.bytes_stream()),
        ))
    }
}

// ---------------------------------------------------------------------------
// SSE stream adapter
// ---------------------------------------------------------------------------

/// Convert a raw byte stream into a stream of parsed SSE events.
///
/// Runs a background task that buffers bytes, splits on `\n\n`, and sends
/// complete events to an unbounded channel. The channel receiver is returned
/// as the stream.
fn sse_stream_from_bytes(
    byte_stream: impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
) -> impl Stream<Item = Result<SseEvent, ProviderError>> + Send + 'static {
    spawn_stream_forwarder(move |tx| async move {
        let mut buffer = String::new();
        tokio::pin!(byte_stream);

        'outer: while let Some(chunk) = byte_stream.next().await {
            let bytes = match chunk {
                Err(e) => {
                    let _ = tx.send(Err(ProviderError::StreamError(e.to_string())));
                    break;
                }
                Ok(b) => b,
            };

            let text = match std::str::from_utf8(&bytes) {
                Ok(s) => s.to_owned(),
                Err(e) => {
                    let _ = tx.send(Err(ProviderError::StreamError(format!(
                        "invalid UTF-8 in stream: {e}"
                    ))));
                    break;
                }
            };

            buffer.push_str(&text);

            // Emit all complete events in the buffer (delimited by \n\n).
            while let Some(idx) = buffer.find("\n\n") {
                let block = buffer[..idx].to_string();
                buffer = buffer[idx + 2..].to_string();

                if let Some(event) = parse_sse_block(&block) {
                    // [DONE] is the standard LLM stream termination sentinel.
                    if event.data == "[DONE]" {
                        break 'outer;
                    }
                    if tx.send(Ok(event)).is_err() {
                        break 'outer; // Receiver dropped — stop processing.
                    }
                }
            }
        }
    })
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
        return None;
    }

    Some(SseEvent {
        event_type,
        data: data_lines.join("\n"),
    })
}

// ---------------------------------------------------------------------------
// HTTP error mapping
// ---------------------------------------------------------------------------

/// Map an HTTP error status code to the appropriate `ProviderError` variant.
///
/// Server errors (500, 502, 503, 504) are classified as `Network` — transient
/// and retriable. This is critical for the reliability stack: retry, circuit
/// breaker, and failover decorators all key off `is_retriable()`.
pub(crate) fn map_http_error(
    provider_id: &str,
    status: u16,
    body: String,
    retry_after: Option<u64>,
) -> ProviderError {
    match status {
        401 => ProviderError::Auth { provider: body },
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

    #[test]
    fn a_recorded_endpoint_is_the_url_requested_without_its_credentials() {
        // Joined as the client joins them, so the record names the URL the
        // provider is actually sent: a doubled slash, or a path that lands
        // inside a base URL's query, included.
        assert_eq!(
            recorded_endpoint("https://proxy.example/v1/", "/chat/completions"),
            "https://proxy.example/v1//chat/completions"
        );
        assert_eq!(
            recorded_endpoint("https://proxy.example", "/v1/messages?beta=true"),
            "https://proxy.example/v1/messages?beta=true"
        );
        assert_eq!(
            recorded_endpoint(
                "http://127.0.0.1:19341/v1?deployment=red",
                "/chat/completions"
            ),
            "http://127.0.0.1:19341/v1?deployment=red/chat/completions"
        );
        assert_eq!(
            recorded_endpoint("https://user:hunter2@proxy.example/v1", "/responses"),
            "https://proxy.example/v1/responses"
        );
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
            let stream = sse_stream_from_bytes(PendingByteStream {
                dropped: Arc::clone(&dropped),
            });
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

    // --- HTTP error mapping ---

    #[test]
    fn map_401_to_auth_error() {
        let err = map_http_error("test-provider", 401, "Unauthorized".into(), None);
        assert!(matches!(err, ProviderError::Auth { .. }));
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
